//! Signed application self-update UI state, background worker and production seam.
//!
//! Only build-time product keys, a supported current-image layout and a valid authenticated
//! candidate can offer the signed action. Confirmation is required before any layout or
//! staging directory is created. Downloads, authorization refresh and the helper handoff run
//! on a background thread and are polled without blocking the window event loop.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;

use eframe::egui;

use super::{
    BrowserHarborApp, SelfUpdateFlushError,
    localization::{LocalizedResponse as _, localized, localized_button},
};
use crate::{
    infra::windows::app_update::{
        HandoffController, OccupancyState, StartupOccupancy, UpdateLayout, WinUpdateError,
        begin_handoff,
    },
    services::app_update::{
        AppUpdateError, AppUpdater, PreparedUpdate, VerifiedHandoff, installed_version_from_path,
        product_keys, protocol::StableVersion, protocol::VerifiedCandidate,
    },
};

/// Parent-side accepted handoff operations exposed to the UI state machine.
pub(super) trait HandoffSession: Send {
    fn authorize_old_exit(&mut self) -> Result<(), WinUpdateError>;
    fn abort(&mut self) -> Result<(), WinUpdateError>;
}

impl HandoffSession for HandoffController {
    fn authorize_old_exit(&mut self) -> Result<(), WinUpdateError> {
        HandoffController::authorize_old_exit(self)
    }

    fn abort(&mut self) -> Result<(), WinUpdateError> {
        HandoffController::abort(self)
    }
}

/// Test-injectable seam around the signed update service and Windows handoff primitives.
/// Production uses [`SignedUpdateBackend`] only through [`ProductSignedUpdateBackend`], which
/// receives build-time keys and never reads trust roots from the environment or arguments.
pub(super) trait SignedUpdateBackend: Send + Sync {
    fn check(&self, installed: StableVersion) -> Result<Option<VerifiedCandidate>, AppUpdateError>;
    fn create_layout(&self) -> Result<UpdateLayout, WinUpdateError>;
    fn prepare(
        &self,
        candidate: VerifiedCandidate,
        layout: &UpdateLayout,
        cancel: &AtomicBool,
    ) -> Result<PreparedUpdate, AppUpdateError>;
    fn refresh_authorization(
        &self,
        prepared: &PreparedUpdate,
    ) -> Result<VerifiedHandoff, AppUpdateError>;
    fn begin_handoff(
        &self,
        occupancy: &mut StartupOccupancy,
        layout: &UpdateLayout,
        verified: VerifiedHandoff,
    ) -> Result<Box<dyn HandoffSession>, WinUpdateError>;
}

struct ProductSignedUpdateBackend {
    updater: AppUpdater,
}

fn block_on_update<T>(future: impl std::future::Future<Output = T>) -> Result<T, AppUpdateError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(AppUpdateError::Runtime)?;
    Ok(runtime.block_on(future))
}

impl SignedUpdateBackend for ProductSignedUpdateBackend {
    fn check(&self, installed: StableVersion) -> Result<Option<VerifiedCandidate>, AppUpdateError> {
        block_on_update(self.updater.check(installed))?
    }

    fn create_layout(&self) -> Result<UpdateLayout, WinUpdateError> {
        UpdateLayout::for_current_image()
    }

    fn prepare(
        &self,
        candidate: VerifiedCandidate,
        layout: &UpdateLayout,
        cancel: &AtomicBool,
    ) -> Result<PreparedUpdate, AppUpdateError> {
        block_on_update(self.updater.prepare(&candidate, layout.staging(), cancel))?
    }

    fn refresh_authorization(
        &self,
        prepared: &PreparedUpdate,
    ) -> Result<VerifiedHandoff, AppUpdateError> {
        block_on_update(self.updater.refresh_authorization(prepared))?
    }

    fn begin_handoff(
        &self,
        occupancy: &mut StartupOccupancy,
        layout: &UpdateLayout,
        verified: VerifiedHandoff,
    ) -> Result<Box<dyn HandoffSession>, WinUpdateError> {
        begin_handoff(occupancy, layout, verified)
            .map(|controller| Box::new(controller) as Box<dyn HandoffSession>)
    }
}

/// Availability predicate: signed updates require a retained startup occupancy, build-time
/// product keys, a supported pinned layout and a readable installed version.
pub(super) fn signed_update_allowed(
    has_occupancy: bool,
    has_product_keys: bool,
    location_supported: bool,
    installed_available: bool,
) -> bool {
    has_occupancy && has_product_keys && location_supported && installed_available
}

#[derive(Clone)]
pub(super) struct SignedUpdateCapability {
    backend: Arc<dyn SignedUpdateBackend>,
    installed: StableVersion,
}

impl SignedUpdateCapability {
    /// Build the production capability once at normal startup. Nothing here writes to disk
    /// before the user confirms an update; the layout probe is strictly read-only.
    pub(super) fn production(has_occupancy: bool) -> Option<Self> {
        if !has_occupancy {
            return None;
        }
        let keys = product_keys()?;
        let location_supported = UpdateLayout::probe_current_image().is_ok();
        let executable = std::env::current_exe().ok();
        let installed = executable.as_deref().and_then(installed_version_from_path);
        if !signed_update_allowed(has_occupancy, true, location_supported, installed.is_some()) {
            return None;
        }
        let installed = installed?;
        let updater = AppUpdater::new(keys).ok()?;
        Some(Self {
            backend: Arc::new(ProductSignedUpdateBackend { updater }),
            installed,
        })
    }

    fn installed_version(&self) -> String {
        self.installed.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SignedUpdatePhase {
    /// No signed-update capability (no build-time keys, unsupported location or no occupancy).
    Unavailable,
    /// Capability present; signed feed check not started yet.
    Idle,
    /// Background signed feed check is running.
    Checking,
    /// A freshly authenticated candidate is available; the action can be offered.
    Available,
    /// Capability present but no valid candidate (no update, invalid/expired authorization or
    /// check failure).
    NoCandidate,
    /// Confirmation dialog is open; nothing has been created or downloaded yet.
    Confirming,
    /// Layout/staging created and download/verification is running (cancellable).
    Preparing,
    /// Download finished; authorization refresh and helper handoff are running.
    Finalizing,
    /// Helper handoff accepted and old exit authorized; the window is closing.
    HandoffAccepted,
    /// A self-update attempt failed or was cancelled; old UI stays usable without an action.
    Failed,
}

type CheckResult = Result<Option<VerifiedCandidate>, AppUpdateError>;
type OccupancySlot = Arc<Mutex<Option<StartupOccupancy>>>;

struct UpdateJob {
    receiver: mpsc::Receiver<UpdateJobMessage>,
    cancel: Arc<AtomicBool>,
    occupancy: OccupancySlot,
}

enum UpdateJobMessage {
    Finalizing,
    Finished(Box<JobCompletion>),
}

enum JobCompletion {
    Handoff { controller: Box<dyn HandoffSession> },
    Failed { failure: JobFailure },
}

enum JobFailure {
    Layout,
    Prepare(AppUpdateError),
    Refresh(AppUpdateError),
    Handoff(WinUpdateError),
}

/// UI-owned signed self-update state. The startup occupancy itself stays in
/// `BrowserHarborApp::startup_occupancy`; on success the controller is retained here so the
/// exclusive gate and helper channels live until process exit.
pub(super) struct SelfUpdateState {
    capability: Option<SignedUpdateCapability>,
    phase: SignedUpdatePhase,
    candidate: Option<VerifiedCandidate>,
    check_receiver: Option<mpsc::Receiver<CheckResult>>,
    check_started: bool,
    confirmation: Option<VerifiedCandidate>,
    job: Option<UpdateJob>,
    handoff: Option<Box<dyn HandoffSession>>,
}

impl Default for SelfUpdateState {
    fn default() -> Self {
        Self {
            capability: None,
            phase: SignedUpdatePhase::Unavailable,
            candidate: None,
            check_receiver: None,
            check_started: false,
            confirmation: None,
            job: None,
            handoff: None,
        }
    }
}

impl SelfUpdateState {
    pub(super) fn set_capability(&mut self, capability: Option<SignedUpdateCapability>) {
        match capability {
            Some(capability) => {
                if self.capability.is_none() && self.phase == SignedUpdatePhase::Unavailable {
                    self.phase = SignedUpdatePhase::Idle;
                }
                self.capability = Some(capability);
            }
            None => {
                self.capability = None;
                if self.phase != SignedUpdatePhase::HandoffAccepted {
                    self.phase = SignedUpdatePhase::Unavailable;
                }
            }
        }
    }

    pub(super) fn phase(&self) -> SignedUpdatePhase {
        self.phase
    }

    pub(super) fn is_job_active(&self) -> bool {
        matches!(
            self.phase,
            SignedUpdatePhase::Preparing | SignedUpdatePhase::Finalizing
        )
    }

    pub(super) fn blocks_forms(&self) -> bool {
        matches!(
            self.phase,
            SignedUpdatePhase::Confirming
                | SignedUpdatePhase::Preparing
                | SignedUpdatePhase::Finalizing
                | SignedUpdatePhase::HandoffAccepted
        )
    }

    pub(super) fn confirmation_open(&self) -> bool {
        self.phase == SignedUpdatePhase::Confirming
    }

    pub(super) fn confirmation_candidate(&self) -> Option<VerifiedCandidate> {
        self.confirmation_open()
            .then(|| self.confirmation.clone())
            .flatten()
    }

    pub(super) fn available_candidate(&self) -> Option<&VerifiedCandidate> {
        (self.phase == SignedUpdatePhase::Available)
            .then_some(self.candidate.as_ref())
            .flatten()
    }

    pub(super) fn available_version(&self) -> Option<String> {
        self.available_candidate()
            .map(|candidate| candidate.version().to_string())
    }

    pub(super) fn installed_version(&self) -> Option<String> {
        self.capability
            .as_ref()
            .map(SignedUpdateCapability::installed_version)
    }

    pub(super) fn cancel_requested(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.cancel.load(Ordering::SeqCst))
    }

    pub(super) fn can_request_cancel(&self) -> bool {
        self.phase == SignedUpdatePhase::Preparing && !self.cancel_requested()
    }

    pub(super) fn progress_status(&self) -> Option<&'static str> {
        match self.phase {
            SignedUpdatePhase::Preparing if self.cancel_requested() => Some("正在取消更新…"),
            SignedUpdatePhase::Preparing => Some("正在下载并校验 Browser Harbor 更新…"),
            SignedUpdatePhase::Finalizing => Some("正在准备自动更新并重启…"),
            _ => None,
        }
    }

    pub(super) fn needs_polling(&self) -> bool {
        self.is_job_active() || self.check_receiver.is_some()
    }

    pub(super) fn handoff_retained(&self) -> bool {
        self.handoff.is_some()
    }

    #[cfg(test)]
    pub(super) fn set_test_capability(&mut self, capability: Option<SignedUpdateCapability>) {
        self.set_capability(capability);
    }
}

impl BrowserHarborApp {
    /// Install the normal-startup occupancy and construct the production signed-update
    /// capability only when the build carries product keys, the location is supported and the
    /// installed version is readable. Failure to construct simply keeps manual links.
    pub(super) fn install_startup_occupancy(&mut self, occupancy: Option<StartupOccupancy>) {
        let has_occupancy = occupancy.is_some();
        let capability = SignedUpdateCapability::production(has_occupancy);
        self.startup_occupancy = occupancy;
        self.self_update.set_capability(capability);
    }

    fn self_update_prerequisites_ok(&self) -> bool {
        !self.state.is_write_frozen()
            && self.self_update.capability.is_some()
            && self.self_update.job.is_none()
            && self.self_update.handoff.is_none()
            && matches!(
                self.startup_occupancy.as_ref().map(StartupOccupancy::state),
                Some(OccupancyState::Shared | OccupancyState::Exclusive)
            )
            && self.self_update_blocker().is_none()
    }

    pub(super) fn signed_update_can_start(&self) -> bool {
        self.self_update.phase == SignedUpdatePhase::Available
            && self.self_update.candidate.is_some()
            && self.self_update_prerequisites_ok()
    }

    pub(super) fn signed_update_needs_polling(&self) -> bool {
        self.self_update.needs_polling()
    }

    pub(super) fn maybe_check_signed_app_update(&mut self) {
        if !self.auto_check_enabled || self.state.is_write_frozen() {
            return;
        }
        self.start_signed_update_check();
    }

    /// Start one background signed feed check. No download or staging directory is created.
    pub(super) fn start_signed_update_check(&mut self) -> bool {
        if self.state.is_write_frozen()
            || self.self_update.phase != SignedUpdatePhase::Idle
            || self.self_update.check_started
        {
            return false;
        }
        let Some(capability) = self.self_update.capability.clone() else {
            return false;
        };
        let (sender, receiver) = mpsc::channel();
        let backend = capability.backend.clone();
        let installed = capability.installed;
        let spawn = thread::Builder::new()
            .name("app-update-check".to_owned())
            .spawn(move || {
                let _ = sender.send(backend.check(installed));
            });
        self.self_update.check_started = true;
        if spawn.is_err() {
            self.self_update.phase = SignedUpdatePhase::NoCandidate;
            return false;
        }
        self.self_update.phase = SignedUpdatePhase::Checking;
        self.self_update.check_receiver = Some(receiver);
        true
    }

    pub(super) fn poll_signed_update_check(&mut self) {
        if self.state.is_write_frozen() {
            self.self_update.check_receiver = None;
            return;
        }
        let Some(receiver) = self.self_update.check_receiver.take() else {
            return;
        };
        let received = receiver.try_recv();
        match received {
            Ok(Ok(Some(candidate))) => {
                if self.self_update.phase == SignedUpdatePhase::Checking {
                    self.self_update.candidate = Some(candidate);
                    self.self_update.phase = SignedUpdatePhase::Available;
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                if self.self_update.phase == SignedUpdatePhase::Checking {
                    self.self_update.phase = SignedUpdatePhase::NoCandidate;
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.self_update.check_receiver = Some(receiver);
            }
        }
    }

    pub(super) fn request_signed_app_update(&mut self) {
        if !self.signed_update_can_start() {
            if self.self_update.phase == SignedUpdatePhase::Available {
                self.status_message = Some(localized(
                    "当前有浏览器任务或配置操作正在进行，无法更新 Browser Harbor",
                ));
            }
            return;
        }
        let Some(candidate) = self.self_update.available_candidate().cloned() else {
            return;
        };
        self.self_update.confirmation = Some(candidate);
        self.self_update.phase = SignedUpdatePhase::Confirming;
        self.status_message = None;
    }

    pub(super) fn cancel_signed_update_confirmation(&mut self) {
        if self.self_update.phase != SignedUpdatePhase::Confirming {
            return;
        }
        self.self_update.confirmation = None;
        self.self_update.phase = if self.self_update.candidate.is_some() {
            SignedUpdatePhase::Available
        } else {
            SignedUpdatePhase::NoCandidate
        };
        self.status_message = Some(localized("已取消 Browser Harbor 更新"));
    }

    /// User-confirmed start. Rechecks that the confirmed candidate is still the current
    /// authenticated candidate and that no browser/configuration work is active, then moves
    /// ownership of the startup occupancy into a background worker.
    pub(super) fn confirm_signed_update(&mut self) {
        if self.self_update.phase != SignedUpdatePhase::Confirming {
            return;
        }
        let Some(confirmation) = self.self_update.confirmation.clone() else {
            return;
        };
        let still_current = self
            .self_update
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.same_authorized_release(&confirmation));
        if !still_current || !self.self_update_prerequisites_ok() {
            self.self_update.confirmation = None;
            self.self_update.phase = if self.self_update.candidate.is_some() {
                SignedUpdatePhase::Available
            } else {
                SignedUpdatePhase::NoCandidate
            };
            self.status_message = Some(localized(
                "当前有浏览器任务或配置操作正在进行，无法更新 Browser Harbor",
            ));
            return;
        }
        let Some(capability) = self.self_update.capability.clone() else {
            return;
        };
        let Some(occupancy) = self.startup_occupancy.take() else {
            self.self_update.confirmation = None;
            self.self_update.phase = SignedUpdatePhase::Failed;
            self.status_message = Some(localized(
                "无法启动更新程序，原程序保持不变；请重试或手动下载",
            ));
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        let occupancy_slot: OccupancySlot = Arc::new(Mutex::new(Some(occupancy)));
        let worker_slot = Arc::clone(&occupancy_slot);
        let backend = capability.backend;
        let spawn = thread::Builder::new()
            .name("app-update-handoff".to_owned())
            .spawn(move || {
                let completion = match worker_slot.lock() {
                    Ok(mut guard) => {
                        let Some(occupancy) = guard.as_mut() else {
                            return;
                        };
                        run_update_job(backend, confirmation, occupancy, &worker_cancel, &sender)
                    }
                    Err(poisoned) => {
                        let mut guard = poisoned.into_inner();
                        let Some(occupancy) = guard.as_mut() else {
                            return;
                        };
                        run_update_job(backend, confirmation, occupancy, &worker_cancel, &sender)
                    }
                };
                let _ = sender.send(UpdateJobMessage::Finished(Box::new(completion)));
            });
        if spawn.is_err() {
            let recovered = recover_occupancy(&occupancy_slot);
            self.restore_occupancy(recovered);
            self.self_update.confirmation = None;
            self.self_update.phase = SignedUpdatePhase::Failed;
            self.status_message = Some(localized(
                "无法启动更新程序，原程序保持不变；请重试或手动下载",
            ));
            return;
        }
        self.self_update.confirmation = None;
        self.self_update.candidate = None;
        self.self_update.phase = SignedUpdatePhase::Preparing;
        self.self_update.job = Some(UpdateJob {
            receiver,
            cancel,
            occupancy: occupancy_slot,
        });
        self.status_message = None;
    }

    pub(super) fn cancel_signed_update_download(&mut self) {
        let Some(job) = self.self_update.job.as_ref() else {
            return;
        };
        if self.self_update.phase != SignedUpdatePhase::Preparing {
            return;
        }
        if !job.cancel.swap(true, Ordering::SeqCst) {
            self.status_message = Some(localized("正在取消 Browser Harbor 更新…"));
        }
    }

    pub(super) fn poll_signed_update_job(&mut self, ctx: &egui::Context) {
        let mut messages = Vec::new();
        let mut disconnected = false;
        if let Some(job) = self.self_update.job.as_ref() {
            loop {
                match job.receiver.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let mut finished = None;
        for message in messages {
            match message {
                UpdateJobMessage::Finalizing => {
                    if self.self_update.phase == SignedUpdatePhase::Preparing {
                        self.self_update.phase = SignedUpdatePhase::Finalizing;
                        self.status_message = None;
                    }
                }
                UpdateJobMessage::Finished(completion) => {
                    finished = Some(completion);
                    break;
                }
            }
        }
        if let Some(completion) = finished {
            // A delivered completion always wins over a trailing sender disconnect.
            if let Some(job) = self.self_update.job.take() {
                let recovered = recover_occupancy(&job.occupancy);
                self.restore_occupancy(recovered);
            }
            self.handle_update_job_completion(*completion, ctx);
        } else if disconnected && self.self_update.job.is_some() {
            let recovered = self
                .self_update
                .job
                .take()
                .and_then(|job| recover_occupancy(&job.occupancy));
            // A released occupancy means the handoff may have been accepted before its
            // controller was lost (for example a worker panic). Only a still-held shared or
            // exclusive reservation allows the old window to stay open.
            let has_live_occupancy = recovered.as_ref().is_some_and(|occupancy| {
                matches!(
                    occupancy.state(),
                    OccupancyState::Shared | OccupancyState::Exclusive
                )
            });
            self.restore_occupancy(recovered);
            self.self_update.candidate = None;
            self.self_update.confirmation = None;
            self.self_update.phase = SignedUpdatePhase::Failed;
            self.status_message = Some(localized("更新失败，请稍后重试或手动下载"));
            if !has_live_occupancy && !self.self_update.handoff_retained() {
                // Failing closed is safer than running the old window without its gate.
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if self.close_after_self_update && !self.self_update.is_job_active() {
            self.close_after_self_update = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn handle_update_job_completion(&mut self, completion: JobCompletion, ctx: &egui::Context) {
        match completion {
            JobCompletion::Handoff { controller } => {
                if self.startup_occupancy.is_none() {
                    // The slot is the only owner of the startup occupancy during a job; if
                    // it is unexpectedly empty, keep the controller's gate and fail closed.
                    self.self_update.handoff = Some(controller);
                    if let Some(session) = self.self_update.handoff.as_mut() {
                        let _ = session.abort();
                    }
                    self.self_update.phase = SignedUpdatePhase::Failed;
                    self.status_message = Some(localized("无法确认更新助手仍在运行，更新未完成"));
                    return;
                }
                self.self_update.phase = SignedUpdatePhase::HandoffAccepted;
                self.self_update.handoff = Some(controller);
                self.status_message = None;
                match self.flush_for_self_update() {
                    Ok(()) => {
                        let authorized = self
                            .self_update
                            .handoff
                            .as_mut()
                            .is_some_and(|session| session.authorize_old_exit().is_ok());
                        if authorized {
                            self.stop_background_checks();
                            self.self_update.phase = SignedUpdatePhase::HandoffAccepted;
                            self.close_after_self_update = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        } else {
                            if let Some(session) = self.self_update.handoff.as_mut() {
                                let _ = session.abort();
                            }
                            self.self_update.phase = SignedUpdatePhase::Failed;
                            self.status_message =
                                Some(localized("无法确认更新助手仍在运行，更新未完成"));
                        }
                    }
                    Err(error) => {
                        if let Some(session) = self.self_update.handoff.as_mut() {
                            let _ = session.abort();
                        }
                        self.self_update.phase = SignedUpdatePhase::Failed;
                        self.status_message = Some(localized(flush_error_message(&error)));
                    }
                }
            }
            JobCompletion::Failed { failure } => {
                self.self_update.candidate = None;
                self.self_update.confirmation = None;
                self.self_update.phase = SignedUpdatePhase::Failed;
                self.status_message = Some(localized(job_failure_message(&failure)));
                if self.startup_occupancy.is_none() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn restore_occupancy(&mut self, occupancy: Option<StartupOccupancy>) {
        if let Some(occupancy) = occupancy
            && self.startup_occupancy.is_none()
        {
            self.startup_occupancy = Some(occupancy);
        }
    }

    fn stop_background_checks(&mut self) {
        self.app_update_receiver = None;
        self.self_update.check_receiver = None;
    }
}

fn recover_occupancy(slot: &OccupancySlot) -> Option<StartupOccupancy> {
    match slot.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

fn run_update_job(
    backend: Arc<dyn SignedUpdateBackend>,
    candidate: VerifiedCandidate,
    occupancy: &mut StartupOccupancy,
    cancel: &AtomicBool,
    sender: &mpsc::Sender<UpdateJobMessage>,
) -> JobCompletion {
    let layout = match backend.create_layout() {
        Ok(layout) => layout,
        Err(_) => {
            return JobCompletion::Failed {
                failure: JobFailure::Layout,
            };
        }
    };
    let prepared = match backend.prepare(candidate, &layout, cancel) {
        Ok(prepared) => prepared,
        Err(error) => {
            return JobCompletion::Failed {
                failure: JobFailure::Prepare(error),
            };
        }
    };
    let _ = sender.send(UpdateJobMessage::Finalizing);
    let verified = match backend.refresh_authorization(&prepared) {
        Ok(verified) => verified,
        Err(error) => {
            return JobCompletion::Failed {
                failure: JobFailure::Refresh(error),
            };
        }
    };
    match backend.begin_handoff(occupancy, &layout, verified) {
        Ok(controller) => JobCompletion::Handoff { controller },
        Err(error) => JobCompletion::Failed {
            failure: JobFailure::Handoff(error),
        },
    }
}

fn prepare_failure_message(error: &AppUpdateError) -> &'static str {
    match error {
        AppUpdateError::Cancelled => "已取消 Browser Harbor 更新",
        AppUpdateError::AuthorizationUnavailable
        | AppUpdateError::AuthorizationChanged
        | AppUpdateError::Protocol(_)
        | AppUpdateError::Size { .. }
        | AppUpdateError::Digest
        | AppUpdateError::ResponseFormat
        | AppUpdateError::FeedTooLarge => "更新失败：授权或校验未通过，请稍后重试或手动下载",
        _ => "更新下载失败，请检查网络后重试或手动下载",
    }
}

fn refresh_failure_message(error: &AppUpdateError) -> &'static str {
    match error {
        AppUpdateError::AuthorizationUnavailable
        | AppUpdateError::AuthorizationChanged
        | AppUpdateError::Protocol(_) => "更新失败：授权已变化或不可用，请重新检查更新",
        _ => "更新失败：无法刷新更新授权，请稍后重试",
    }
}

fn handoff_failure_message(error: &WinUpdateError) -> &'static str {
    match error {
        WinUpdateError::GateBusy { .. } => {
            "无法启动更新程序：另一实例正在使用 Browser Harbor，请稍后重试"
        }
        WinUpdateError::HandoffTimeout
        | WinUpdateError::HelperExited { .. }
        | WinUpdateError::HandoffRejected { .. }
        | WinUpdateError::HandshakeInvalid => "无法启动更新程序：更新助手未响应，已取消更新",
        _ => "无法启动更新程序，原程序保持不变；请重试或手动下载",
    }
}

fn job_failure_message(failure: &JobFailure) -> &'static str {
    match failure {
        JobFailure::Layout => "无法准备更新：程序所在位置不支持自动更新，请使用手动下载",
        JobFailure::Prepare(error) => prepare_failure_message(error),
        JobFailure::Refresh(error) => refresh_failure_message(error),
        JobFailure::Handoff(error) => handoff_failure_message(error),
    }
}

fn flush_error_message(error: &SelfUpdateFlushError) -> &'static str {
    match error {
        SelfUpdateFlushError::ActiveOperation => {
            "当前有浏览器任务正在进行，无法更新 Browser Harbor"
        }
        SelfUpdateFlushError::ChannelObservation => {
            "当前正在检查浏览器渠道，无法更新 Browser Harbor"
        }
        SelfUpdateFlushError::RebuildingConfig => "正在重建管理器配置，无法更新 Browser Harbor",
        SelfUpdateFlushError::StartupError => "配置加载失败，无法更新 Browser Harbor",
        SelfUpdateFlushError::PendingConfigurationRepair => {
            "有待确认的配置修复或重新定位，无法更新 Browser Harbor"
        }
        SelfUpdateFlushError::Config(_) => "无法保存当前配置，更新已取消",
    }
}

/// Menu entry for the footer version popup. Returns `true` when the user requested the
/// confirmation dialog.
pub(super) fn show_signed_update_menu_item(
    ui: &mut egui::Ui,
    version: &str,
    enabled: bool,
) -> bool {
    let response = ui
        .add_enabled_ui(enabled, |ui| {
            ui.add_sized([132.0, 24.0], localized_button("自动更新并重启"))
        })
        .inner;
    let clicked = response.clicked();
    let hint = if enabled {
        format!(
            "{} {version}；{}",
            localized("已验签的新版本"),
            localized("点击查看并确认更新")
        )
    } else {
        localized("当前有浏览器任务或配置操作正在进行，完成后再更新 Browser Harbor")
    };
    response.localized_hover(hint);
    if clicked {
        ui.close();
    }
    clicked
}

#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only fake exposes configurable failure modes for UI tests"
)]
pub(crate) mod test_support {
    use super::*;
    use std::{
        path::{Path, PathBuf},
        sync::atomic::AtomicUsize,
    };

    #[derive(Default)]
    pub(crate) struct FakeCounts {
        pub(crate) check: AtomicUsize,
        pub(crate) create_layout: AtomicUsize,
        pub(crate) prepare: AtomicUsize,
        pub(crate) refresh: AtomicUsize,
        pub(crate) handoff: AtomicUsize,
        pub(crate) authorize: AtomicUsize,
        pub(crate) abort: AtomicUsize,
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum FakeFailure {
        AuthorizationChanged,
        AuthorizationUnavailable,
        TimedOut,
        GateBusy,
        HandoffTimeout,
        HelperExited,
    }

    #[derive(Clone)]
    enum CheckMode {
        Candidate(String),
        None,
    }

    #[derive(Clone, Copy)]
    enum PrepareMode {
        Success,
        Fail(FakeFailure),
        WaitCancel,
        Panic,
    }

    #[derive(Clone, Copy)]
    enum RefreshMode {
        Success,
        Fail(FakeFailure),
    }

    #[derive(Clone, Copy)]
    enum HandoffMode {
        Success,
        Fail(FakeFailure),
        SuccessThenPanic,
    }

    struct FakeInner {
        root: PathBuf,
        installed: StableVersion,
        installed_text: String,
        check_mode: Mutex<CheckMode>,
        prepare_mode: Mutex<PrepareMode>,
        refresh_mode: Mutex<RefreshMode>,
        handoff_mode: Mutex<HandoffMode>,
        layout_fail: AtomicBool,
        counts: Arc<FakeCounts>,
    }

    #[derive(Clone)]
    pub(crate) struct FakeBackend {
        inner: Arc<FakeInner>,
    }

    impl FakeBackend {
        pub(crate) fn new(root: &Path, installed: &str) -> Self {
            Self {
                inner: Arc::new(FakeInner {
                    root: root.to_path_buf(),
                    installed: installed
                        .parse()
                        .expect("fake installed version must be stable"),
                    installed_text: installed.to_owned(),
                    check_mode: Mutex::new(CheckMode::None),
                    prepare_mode: Mutex::new(PrepareMode::Success),
                    refresh_mode: Mutex::new(RefreshMode::Success),
                    handoff_mode: Mutex::new(HandoffMode::Success),
                    layout_fail: AtomicBool::new(false),
                    counts: Arc::new(FakeCounts::default()),
                }),
            }
        }

        pub(crate) fn with_candidate(self, version: &str) -> Self {
            *self.inner.check_mode.lock().expect("fake check mode lock") =
                CheckMode::Candidate(version.to_owned());
            self
        }

        pub(crate) fn check_none(self) -> Self {
            *self.inner.check_mode.lock().expect("fake check mode lock") = CheckMode::None;
            self
        }

        pub(crate) fn prepare_fail(self, failure: FakeFailure) -> Self {
            *self
                .inner
                .prepare_mode
                .lock()
                .expect("fake prepare mode lock") = PrepareMode::Fail(failure);
            self
        }

        pub(crate) fn prepare_wait_cancel(self) -> Self {
            *self
                .inner
                .prepare_mode
                .lock()
                .expect("fake prepare mode lock") = PrepareMode::WaitCancel;
            self
        }

        pub(crate) fn panic_in_prepare(self) -> Self {
            *self
                .inner
                .prepare_mode
                .lock()
                .expect("fake prepare mode lock") = PrepareMode::Panic;
            self
        }

        pub(crate) fn refresh_fail(self, failure: FakeFailure) -> Self {
            *self
                .inner
                .refresh_mode
                .lock()
                .expect("fake refresh mode lock") = RefreshMode::Fail(failure);
            self
        }

        pub(crate) fn handoff_fail(self, failure: FakeFailure) -> Self {
            *self
                .inner
                .handoff_mode
                .lock()
                .expect("fake handoff mode lock") = HandoffMode::Fail(failure);
            self
        }

        pub(crate) fn panic_after_gate_release(self) -> Self {
            *self
                .inner
                .handoff_mode
                .lock()
                .expect("fake handoff mode lock") = HandoffMode::SuccessThenPanic;
            self
        }

        pub(crate) fn layout_fail(self) -> Self {
            self.inner.layout_fail.store(true, Ordering::SeqCst);
            self
        }

        pub(crate) fn counts(&self) -> Arc<FakeCounts> {
            Arc::clone(&self.inner.counts)
        }

        pub(crate) fn capability(&self) -> SignedUpdateCapability {
            SignedUpdateCapability {
                backend: Arc::new(self.clone()),
                installed: self.inner.installed,
            }
        }
    }

    fn app_error(failure: FakeFailure) -> AppUpdateError {
        match failure {
            FakeFailure::AuthorizationChanged => AppUpdateError::AuthorizationChanged,
            FakeFailure::AuthorizationUnavailable => AppUpdateError::AuthorizationUnavailable,
            FakeFailure::TimedOut
            | FakeFailure::GateBusy
            | FakeFailure::HandoffTimeout
            | FakeFailure::HelperExited => AppUpdateError::TimedOut,
        }
    }

    fn win_error(failure: FakeFailure, root: &Path) -> WinUpdateError {
        match failure {
            FakeFailure::GateBusy => WinUpdateError::GateBusy {
                state: OccupancyState::Shared,
            },
            FakeFailure::HandoffTimeout => WinUpdateError::HandoffTimeout,
            FakeFailure::HelperExited => WinUpdateError::HelperExited { code: 7 },
            FakeFailure::AuthorizationChanged
            | FakeFailure::AuthorizationUnavailable
            | FakeFailure::TimedOut => WinUpdateError::UnsafePath {
                path: root.to_path_buf(),
            },
        }
    }

    impl SignedUpdateBackend for FakeBackend {
        fn check(
            &self,
            _installed: StableVersion,
        ) -> Result<Option<VerifiedCandidate>, AppUpdateError> {
            self.inner.counts.check.fetch_add(1, Ordering::SeqCst);
            let mode = self
                .inner
                .check_mode
                .lock()
                .expect("fake check mode lock")
                .clone();
            match mode {
                CheckMode::Candidate(version) => {
                    Ok(Some(crate::services::app_update::fixture_candidate(
                        &version,
                        &self.inner.installed_text,
                    )))
                }
                CheckMode::None => Ok(None),
            }
        }

        fn create_layout(&self) -> Result<UpdateLayout, WinUpdateError> {
            self.inner
                .counts
                .create_layout
                .fetch_add(1, Ordering::SeqCst);
            if self.inner.layout_fail.load(Ordering::SeqCst) {
                return Err(WinUpdateError::UnsafePath {
                    path: self.inner.root.clone(),
                });
            }
            crate::infra::windows::app_update::fixture_layout(&self.inner.root)
        }

        fn prepare(
            &self,
            candidate: VerifiedCandidate,
            _layout: &UpdateLayout,
            cancel: &AtomicBool,
        ) -> Result<PreparedUpdate, AppUpdateError> {
            self.inner.counts.prepare.fetch_add(1, Ordering::SeqCst);
            let mode = *self
                .inner
                .prepare_mode
                .lock()
                .expect("fake prepare mode lock");
            match mode {
                PrepareMode::Success => Ok(crate::services::app_update::fixture_prepared(
                    &candidate,
                    &self.inner.root.join(candidate.asset_name()),
                )),
                PrepareMode::Fail(failure) => Err(app_error(failure)),
                PrepareMode::WaitCancel => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while !cancel.load(Ordering::SeqCst) {
                        if std::time::Instant::now() >= deadline {
                            return Err(AppUpdateError::TimedOut);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(AppUpdateError::Cancelled)
                }
                PrepareMode::Panic => panic!("fake signed update worker panic"),
            }
        }

        fn refresh_authorization(
            &self,
            prepared: &PreparedUpdate,
        ) -> Result<VerifiedHandoff, AppUpdateError> {
            self.inner.counts.refresh.fetch_add(1, Ordering::SeqCst);
            let mode = *self
                .inner
                .refresh_mode
                .lock()
                .expect("fake refresh mode lock");
            match mode {
                RefreshMode::Success => Ok(crate::services::app_update::fixture_handoff(prepared)),
                RefreshMode::Fail(failure) => Err(app_error(failure)),
            }
        }

        fn begin_handoff(
            &self,
            occupancy: &mut StartupOccupancy,
            _layout: &UpdateLayout,
            _verified: VerifiedHandoff,
        ) -> Result<Box<dyn HandoffSession>, WinUpdateError> {
            self.inner.counts.handoff.fetch_add(1, Ordering::SeqCst);
            let mode = *self
                .inner
                .handoff_mode
                .lock()
                .expect("fake handoff mode lock");
            match mode {
                HandoffMode::Success => {
                    occupancy.fixture_release_gate();
                    Ok(Box::new(FakeHandoffSession {
                        counts: Arc::clone(&self.inner.counts),
                    }))
                }
                HandoffMode::SuccessThenPanic => {
                    occupancy.fixture_release_gate();
                    panic!("fake signed update worker panic after gate release")
                }
                HandoffMode::Fail(failure) => Err(win_error(failure, &self.inner.root)),
            }
        }
    }

    struct FakeHandoffSession {
        counts: Arc<FakeCounts>,
    }

    impl HandoffSession for FakeHandoffSession {
        fn authorize_old_exit(&mut self) -> Result<(), WinUpdateError> {
            self.counts.authorize.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn abort(&mut self) -> Result<(), WinUpdateError> {
            self.counts.abort.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn signed_update_availability_requires_every_condition() {
        assert!(signed_update_allowed(true, true, true, true));
        assert!(!signed_update_allowed(false, true, true, true));
        assert!(!signed_update_allowed(true, false, true, true));
        assert!(!signed_update_allowed(true, true, false, true));
        assert!(!signed_update_allowed(true, true, true, false));
    }
}
