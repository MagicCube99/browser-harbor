//! Read-only trial window for the application self-update.
//!
//! The trial process is the newly replaced executable launched by the update helper. Before
//! the helper's durable commit receipt is verified, this window never writes configuration or
//! window position, never starts background metadata/channel/app-update work, and never
//! launches browsers. It reports `TrialReady` once only after real eframe frames satisfy the
//! presentation health criterion, then waits non-blockingly for the verified commit proof.

use std::{
    ffi::OsString,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use eframe::egui;

use super::{
    APP_TITLE, BrowserHarborApp, app_native_options, configure_context,
    localization::{localized, set_language},
};
use crate::{
    app::{
        AppState,
        presentation_health::{HealthFailure, HealthState, PresentationHealth},
    },
    config::{self, ConfigStore},
    graphics::TrialHealthRecorder,
    infra::{
        storage::{self, AppStorage},
        windows::{
            app_update::{
                TrialCommitOutcome, TrialCommitVerified, TrialControl, TrialUnconfirmedReason,
            },
            single_instance::{SingleInstance, show_error},
            window_position::{centered_window_position, visible_window_position},
        },
    },
};

/// Trial-local presentation deadline, earlier than the helper's 60-second hard limit.
const TRIAL_WINDOW_TIMEOUT: Duration = Duration::from_secs(55);
/// Repaint cadence used to drive the bounded readiness check (~60 Hz).
const TRIAL_REPAINT_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnconfirmedReason {
    HelperExited(u32),
    Deadline,
    InvalidRecord,
    StatusFailed,
    HealthFailed(HealthFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrialPhase {
    Checking,
    WaitingCommit,
    Verified,
    Failed(HealthFailure),
    Unconfirmed(UnconfirmedReason),
}

/// Trial-mode application wrapper. It draws only the read-only status panel until a verified
/// commit proof unlocks the trial-locked [`AppState`]; after that it owns the normal
/// [`BrowserHarborApp`] and delegates every frame to it. The commit proof is retained for the
/// process lifetime so the inherited exclusive gate stays held until exit.
pub struct TrialApp {
    state: Option<AppState>,
    storage: AppStorage,
    control: TrialControl,
    recorder: TrialHealthRecorder,
    started_at: Instant,
    deadline: Instant,
    health: PresentationHealth,
    content_ready: bool,
    seen_surface_events: u64,
    seen_device_lost: bool,
    seen_uncaptured_error: bool,
    phase: TrialPhase,
    normal: Option<BrowserHarborApp>,
    _proof: Option<Box<TrialCommitVerified>>,
}

impl TrialApp {
    fn new(
        state: AppState,
        storage: AppStorage,
        control: TrialControl,
        recorder: TrialHealthRecorder,
        started_at: Instant,
    ) -> Self {
        let deadline = started_at
            .checked_add(TRIAL_WINDOW_TIMEOUT)
            .unwrap_or(started_at);
        Self {
            state: Some(state),
            storage,
            control,
            recorder,
            started_at,
            deadline,
            health: PresentationHealth::new(TRIAL_WINDOW_TIMEOUT),
            content_ready: false,
            seen_surface_events: 0,
            seen_device_lost: false,
            seen_uncaptured_error: false,
            phase: TrialPhase::Checking,
            normal: None,
            _proof: None,
        }
    }

    fn apply_gpu_events(&mut self, now: Duration) {
        let events = self.recorder.surface_event_count();
        if events != self.seen_surface_events {
            self.seen_surface_events = events;
            self.health
                .observe_surface_status(now, self.recorder.last_surface_status());
        }
        if !self.seen_device_lost && self.recorder.device_lost() {
            self.seen_device_lost = true;
            self.health.device_lost(now);
        }
        if !self.seen_uncaptured_error && self.recorder.uncaptured_error() {
            self.seen_uncaptured_error = true;
            self.health.uncaptured_error(now);
        }
    }

    fn fail_health(&mut self, failure: HealthFailure) {
        match self.phase {
            TrialPhase::Checking => {
                match failure {
                    HealthFailure::Deadline => self.control.fail_deadline(),
                    HealthFailure::DeviceLost => self.control.fail_device_lost(),
                    HealthFailure::UncapturedError => self.control.fail_uncaptured_error(),
                }
                self.phase = TrialPhase::Failed(failure);
            }
            TrialPhase::WaitingCommit => {
                self.phase = TrialPhase::Unconfirmed(UnconfirmedReason::HealthFailed(failure));
            }
            TrialPhase::Verified | TrialPhase::Failed(_) | TrialPhase::Unconfirmed(_) => {}
        }
    }

    fn advance(&mut self, now: Duration, window_visible: bool, minimized: bool) -> bool {
        self.apply_gpu_events(now);
        match self.phase {
            TrialPhase::Checking => {
                let mut state = self.health.poll(now);
                if !matches!(state, HealthState::Failed(_)) {
                    if now >= TRIAL_WINDOW_TIMEOUT {
                        self.fail_health(HealthFailure::Deadline);
                        return false;
                    }
                    if self.content_ready {
                        state = self.health.observe_frame(now, window_visible, minimized);
                    }
                }
                match state {
                    HealthState::Ready => {
                        if self.control.report_ready() {
                            self.phase = TrialPhase::WaitingCommit;
                        } else {
                            self.phase = TrialPhase::Unconfirmed(UnconfirmedReason::StatusFailed);
                            return false;
                        }
                    }
                    HealthState::Failed(failure) => {
                        self.fail_health(failure);
                        return false;
                    }
                    HealthState::Waiting | HealthState::Observing { .. } => return false,
                }
            }
            TrialPhase::WaitingCommit => {
                if let HealthState::Failed(failure) = self.health.poll(now) {
                    self.phase = TrialPhase::Unconfirmed(UnconfirmedReason::HealthFailed(failure));
                    return false;
                }
                if now >= TRIAL_WINDOW_TIMEOUT {
                    self.phase = TrialPhase::Unconfirmed(UnconfirmedReason::Deadline);
                    return false;
                }
            }
            TrialPhase::Verified | TrialPhase::Failed(_) | TrialPhase::Unconfirmed(_) => {
                return false;
            }
        }
        if matches!(self.phase, TrialPhase::WaitingCommit) {
            match self.control.try_poll_commit(self.deadline) {
                TrialCommitOutcome::Pending => false,
                TrialCommitOutcome::Verified(proof) => self.verify_and_transition(proof),
                TrialCommitOutcome::Unconfirmed(TrialUnconfirmedReason::HelperExited(code)) => {
                    self.phase = TrialPhase::Unconfirmed(UnconfirmedReason::HelperExited(code));
                    false
                }
                TrialCommitOutcome::Unconfirmed(TrialUnconfirmedReason::Deadline) => {
                    self.phase = TrialPhase::Unconfirmed(UnconfirmedReason::Deadline);
                    false
                }
                TrialCommitOutcome::Invalid => {
                    self.phase = TrialPhase::Unconfirmed(UnconfirmedReason::InvalidRecord);
                    false
                }
            }
        } else {
            false
        }
    }

    fn verify_and_transition(&mut self, proof: Box<TrialCommitVerified>) -> bool {
        let Some(mut state) = self.state.take() else {
            return false;
        };
        state.unlock_for_verified_update(&proof);
        // Retain the proof, and therefore the inherited exclusive gate, until process exit.
        self._proof = Some(proof);
        let migration_error = storage::migrate_legacy(&self.storage)
            .err()
            .map(|error| format!("迁移旧配置失败：{error}"));
        let compact_error = ConfigStore::new(self.storage.config_path.clone())
            .compact_if_needed(state.saved())
            .err()
            .map(|error| format!("整理旧配置失败：{error}"));
        let startup_error = migration_error.or(compact_error);
        let normal = match startup_error {
            Some(error) => BrowserHarborApp::with_startup_error(state, error),
            None => BrowserHarborApp::new(state),
        };
        self.normal = Some(normal);
        self.phase = TrialPhase::Verified;
        true
    }

    fn draw_trial_panel(&self, ui: &mut egui::Ui) {
        let palette = super::palette(ui);
        let (message, message_color) = match self.phase {
            TrialPhase::Checking => (localized("正在检查新版本窗口…"), palette.accent_text),
            TrialPhase::WaitingCommit => (localized("正在等待更新确认…"), palette.accent_text),
            TrialPhase::Verified => (
                localized("更新已验证，正在恢复写入并打开主界面…"),
                palette.success,
            ),
            TrialPhase::Failed(_) => (
                localized("更新失败：新版本窗口未通过显示检查，配置未写入；请关闭此窗口"),
                palette.error,
            ),
            TrialPhase::Unconfirmed(UnconfirmedReason::HealthFailed(_)) => (
                localized("更新未确认：新版本窗口在确认前失败，配置未写入；请关闭此窗口"),
                palette.warning,
            ),
            TrialPhase::Unconfirmed(UnconfirmedReason::InvalidRecord) => (
                localized("更新未确认：未收到有效的提交记录，配置未写入；请关闭此窗口"),
                palette.warning,
            ),
            TrialPhase::Unconfirmed(_) => (
                localized("更新未确认，配置未写入；请关闭此窗口"),
                palette.warning,
            ),
        };
        let active = matches!(self.phase, TrialPhase::Checking | TrialPhase::WaitingCommit);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette.canvas)
                    .inner_margin(egui::Margin::symmetric(18, 14)),
            )
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(localized("正在验证新版本"))
                            .size(17.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.add_space(10.0);
                });
                let info = |ui: &mut egui::Ui, label: &str, value: &str| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(label).strong().color(palette.muted));
                        ui.label(egui::RichText::new(value).color(palette.text));
                    });
                };
                if let Some(state) = self.state.as_ref() {
                    let settings = state.draft();
                    info(ui, &localized("当前版本"), env!("CARGO_PKG_VERSION"));
                    info(ui, &localized("目标版本"), &localized("待确认的新版本"));
                    info(
                        ui,
                        &localized("所选浏览器"),
                        settings.selected_browser.display_name(),
                    );
                }
                ui.add_space(14.0);
                ui.label(egui::RichText::new(message).size(14.0).color(message_color));
                ui.add_space(8.0);
                if active {
                    ui.label(
                        egui::RichText::new(localized("请勿关闭此窗口，等待更新确认。"))
                            .color(palette.muted),
                    );
                }
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(localized(
                        "此窗口处于只读保护状态，不会写入配置或启动浏览器。",
                    ))
                    .size(11.0)
                    .color(palette.muted),
                );
            });
    }
}

impl eframe::App for TrialApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(normal) = self.normal.as_mut() {
            normal.ui(ui, frame);
            return;
        }
        if let Some(state) = self.state.as_ref() {
            set_language(state.draft().language);
        }
        let now = self.started_at.elapsed();
        let (window_visible, minimized) = match frame.winit_window() {
            Some(window) => (
                window.is_visible().unwrap_or(false),
                !matches!(window.is_minimized(), Some(false)),
            ),
            None => (false, true),
        };
        self.advance(now, window_visible, minimized);
        if let Some(normal) = self.normal.as_mut() {
            normal.ui(ui, frame);
            return;
        }
        self.draw_trial_panel(ui);
        if !self.content_ready {
            self.content_ready = true;
            self.health.content_ready(now);
        }
        if matches!(self.phase, TrialPhase::Checking | TrialPhase::WaitingCommit) {
            ui.ctx().request_repaint_after(TRIAL_REPAINT_INTERVAL);
        }
    }

    fn on_exit(&mut self) {
        if let Some(normal) = self.normal.as_mut() {
            eframe::App::on_exit(normal);
        }
    }
}

/// Production trial entry point. Admits the inherited bootstrap handles, acquires the
/// single-instance guard before reading configuration or creating the window, loads
/// configuration strictly read-only, prepares DX12 graphics, and runs the trial window.
/// Returns the process exit code (0 only for normal window exit; all failures are nonzero).
pub fn run_trial_mode<I>(args: I) -> u8
where
    I: IntoIterator<Item = OsString>,
{
    let started_at = Instant::now();
    let control = match TrialControl::admit(args) {
        Ok(control) => control,
        Err(_) => return 1,
    };
    let _single_instance = match SingleInstance::acquire(super::SINGLE_INSTANCE_NAME) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            control.reject_instance_occupied();
            return 1;
        }
        Err(_) => {
            control.reject_config_rejected();
            return 1;
        }
    };
    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            control.reject_config_rejected();
            show_error(
                APP_TITLE,
                &format!(
                    "无法确定程序位置，更新已取消；未写入任何配置。\n\nCould not determine the application path; the update was cancelled without writing configuration.\n\n{error}"
                ),
            );
            return 1;
        }
    };
    let app_storage = storage::resolve(&executable, std::env::var_os("LOCALAPPDATA").as_deref());
    let settings = match config::load_for_update_trial(&app_storage) {
        Ok(settings) => settings,
        Err(error) => {
            control.reject_config_rejected();
            show_error(
                APP_TITLE,
                &format!(
                    "无法读取配置，更新已取消；未写入任何配置。\n\nCould not read the configuration; the update was cancelled without writing configuration.\n\n{error}"
                ),
            );
            return 1;
        }
    };
    let graphics = match crate::graphics::prepare(false) {
        Ok(graphics) => graphics,
        Err(error) => {
            control.reject_graphics_unavailable();
            show_error(
                APP_TITLE,
                &format!(
                    "无法初始化图形设备，更新已取消；未写入任何配置。\n\nCould not initialize graphics; the update was cancelled without writing configuration.\n\n{error}"
                ),
            );
            return 1;
        }
    };
    let initial_theme = settings.theme;
    let initial_position = settings
        .window_position
        .map(|position| visible_window_position(position, [560, 420]))
        .unwrap_or_else(|| centered_window_position([560.0, 420.0]));
    let tool_root = executable
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let state = AppState::for_update_trial(
        settings,
        ConfigStore::new(app_storage.config_path.clone()),
        tool_root,
        app_storage.user_config_path.clone(),
        app_storage.portable_config_path.clone(),
    );
    let recorder = TrialHealthRecorder::new();
    let error_control = control.clone();
    let app = TrialApp::new(state, app_storage, control, recorder.clone(), started_at);
    let mut options = app_native_options(initial_position);
    options.wgpu_options.wgpu_setup = graphics.into();
    let surface_recorder = recorder.clone();
    options.wgpu_options.on_surface_status =
        Arc::new(move |status| surface_recorder.on_surface_status(status));
    let device_recorder = recorder;
    let result = eframe::run_native(
        APP_TITLE,
        options,
        Box::new(move |cc| {
            configure_context(&cc.egui_ctx, initial_theme);
            if let Some(render_state) = &cc.wgpu_render_state {
                device_recorder.register_device_callbacks(&render_state.device);
            }
            Ok(Box::new(app))
        }),
    );
    match result {
        Ok(()) => 0,
        Err(error) => {
            error_control.reject_graphics_unavailable();
            show_error(
                APP_TITLE,
                &format!(
                    "无法初始化窗口或图形设备，更新已取消；未写入任何配置。\n\nCould not initialize the window or graphics device; the update was cancelled without writing configuration.\n\n{error}"
                ),
            );
            1
        }
    }
}
