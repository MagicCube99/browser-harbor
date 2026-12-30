//! Dormant trial-side admission, status reporting and commit confirmation for the application
//! self-update.
//!
//! The trial process is the replaced original executable launched by the helper. It receives
//! only inherited handle locators on argv and admits its own identity, images, helper parent
//! and exclusive gate from kernel objects. It reports one canonical status frame and, after
//! `TrialReady`, waits for the helper's commit receipt bounded by the caller's absolute
//! deadline and verifies the durable committed record read-only before producing a
//! `TrialCommitVerified` proof. Nothing here trusts argv, environment, status frames or events
//! alone. No configuration, watermark, journal or commit record is written and no process is
//! terminated or modified.

use std::{
    ffi::OsString,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use thiserror::Error;
use windows_sys::Win32::{
    Foundation::{
        ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::FILE_SHARE_READ,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            GetCurrentProcessId, GetExitCodeProcess, QueryFullProcessImageNameW,
            WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

use super::{
    HELPER_NAME, WinUpdateError,
    access::User,
    bootstrap::{
        self, BootstrapError, Control, Kind, ProcessHandle, Role, Section, SignalEvent,
        StatusFrame, TrialChild, WaitEvent,
    },
    gate::{Exclusive, Gate},
    image::{self, Directory, Image},
    transaction::{self, CommitRecordError},
};

/// Monotonic upper bound from helper launch to the commit receipt wait. The helper never
/// commits after its own 60-second deadline; callers derive an absolute deadline from the
/// launch instant bounded by this constant.
pub(super) const TRIAL_COMMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Deterministic nonzero `TrialRejected` codes. They identify only the failing class and
/// never carry paths, feed, key or configuration content.
pub(super) const TRIAL_REJECT_INSTANCE_OCCUPIED: u8 = 1;
pub(super) const TRIAL_REJECT_CONFIG_REJECTED: u8 = 2;
pub(super) const TRIAL_REJECT_GRAPHICS_UNAVAILABLE: u8 = 3;

/// Deterministic nonzero `TrialFailed` codes for post-ready presentation health failures.
pub(super) const TRIAL_FAIL_DEVICE_LOST: u8 = 1;
pub(super) const TRIAL_FAIL_UNCAPTURED_ERROR: u8 = 2;
pub(super) const TRIAL_FAIL_DEADLINE: u8 = 3;

#[derive(Debug, Error)]
pub(super) enum TrialError {
    #[error(transparent)]
    Bootstrap(#[from] BootstrapError),
    #[error(transparent)]
    Windows(#[from] WinUpdateError),
    #[error("trial control role is not Trial")]
    ControlRole,
    #[error("trial control transaction identifier is all zero")]
    ZeroTransaction,
    #[error("trial control nonce is all zero")]
    ZeroNonce,
    #[error("trial control feed length is not zero: {len}")]
    FeedLength { len: usize },
    #[error("trial target path is not a canonical absolute executable path")]
    TargetPath,
    #[error("trial control old and new images are invalid for the target directory")]
    ControlImages,
    #[error("trial current executable path does not match the control target")]
    CurrentExe,
    #[error("trial target image does not match the control new image")]
    TargetImage,
    #[error("trial helper image length {observed} does not match the old image length {expected}")]
    HelperImageLength { observed: u64, expected: u64 },
    #[error("trial helper image digest does not match the old image")]
    HelperImageDigest,
    #[error("trial helper image file identity is not a distinct file on the old image volume")]
    HelperImageId,
    #[error("trial helper process id {observed} does not match the process handle id {handle}")]
    HelperPid { observed: u32, handle: u32 },
    #[error("trial parent process id {parent} does not match the helper process id {helper}")]
    ParentPid { parent: u32, helper: u32 },
    #[error("trial helper process is not running")]
    HelperProcessExited,
    #[error("trial helper image path does not match the derived helper executable")]
    HelperImagePath,
    #[error("trial parent process id could not be determined")]
    ParentProcess,
    #[error("trial process wait returned unexpected result {result}")]
    WaitResult { result: u32 },
}

/// Validated target/staging layout derived solely from the trial control target path.
#[derive(Debug)]
struct LayoutPaths {
    target: PathBuf,
    target_name: String,
    parent: PathBuf,
    staging: PathBuf,
    helper: PathBuf,
}

/// OS observations about the inherited helper-process handle and the current trial process.
/// Production fills this from the real handle and Toolhelp snapshot; the admission split also
/// accepts explicit values so mismatches can be tested without launching a real helper image.
#[derive(Debug)]
struct ProcessObservation {
    helper_pid: u32,
    parent_pid: u32,
    helper_alive: bool,
    helper_image_path: PathBuf,
}

/// Outcome of a post-receipt commit verification.
#[derive(Debug)]
#[must_use]
pub(super) enum TrialCommitPoll {
    Verified(Box<TrialCommitVerified>),
    Unconfirmed(TrialUnconfirmed),
    Invalid(TrialCommitInvalid),
}

/// Deterministic non-success reason for an unconfirmed commit wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrialUnconfirmed {
    HelperExited(u32),
    Deadline,
}

/// Deterministic failure class for an unusable commit receipt or committed record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrialCommitInvalid {
    RecordMissing,
    RecordMalformed,
    RecordMismatch,
    RecoveryMismatch,
    TargetChanged,
    GateLost,
    DirectoryChanged,
    WaitFailed,
    AlreadyVerified,
}

/// Proof that a timely commit receipt was observed and the durable committed record, current
/// target image and exclusive gate were reverified read-only. Constructible only inside this
/// module. Retains the inherited exclusive gate reservation for the lifetime of the value and
/// exposes no raw paths outside the derived staging directory.
#[derive(Debug)]
#[must_use]
pub(crate) struct TrialCommitVerified {
    transaction: [u8; 16],
    old: Image,
    new: Image,
    _gate: Option<Exclusive>,
}

impl TrialCommitVerified {
    pub(super) fn transaction(&self) -> [u8; 16] {
        self.transaction
    }

    pub(super) fn old_image(&self) -> Image {
        self.old
    }

    pub(super) fn new_image(&self) -> Image {
        self.new
    }
}

#[cfg(test)]
impl TrialCommitVerified {
    /// Test-only inert proof for unit tests outside the trial module. Never constructed in
    /// production builds and holds no gate reservation.
    pub(crate) fn fixture_for_app_state() -> Self {
        Self {
            transaction: [0x31; 16],
            old: Image {
                id: image::Id {
                    volume: 1,
                    file: [1; 16],
                },
                len: 1,
                digest: [2; 32],
            },
            new: Image {
                id: image::Id {
                    volume: 1,
                    file: [3; 16],
                },
                len: 2,
                digest: [4; 32],
            },
            _gate: None,
        }
    }
}

/// One-shot trial status frame sender. The frame is fully written before `trial_status` is
/// signaled, and consuming `self` guarantees the signal happens at most once.
pub(super) struct TrialReporter {
    status: Section,
    trial_status: SignalEvent,
    transaction: [u8; 16],
    nonce: [u8; 16],
}

impl TrialReporter {
    fn new(
        status: Section,
        trial_status: SignalEvent,
        transaction: [u8; 16],
        nonce: [u8; 16],
    ) -> Self {
        Self {
            status,
            trial_status,
            transaction,
            nonce,
        }
    }

    /// Publish the canonical `TrialReady` frame (code 0) and signal `trial_status`.
    pub(super) fn ready(self) -> Result<(), TrialError> {
        self.publish(Kind::TrialReady, 0)
    }

    /// Publish a canonical `TrialRejected` frame with a nonzero code and signal once.
    pub(super) fn rejected(self, code: u8) -> Result<(), TrialError> {
        self.publish(Kind::TrialRejected, code)
    }

    /// Publish a canonical `TrialFailed` frame with a nonzero code and signal once.
    pub(super) fn failed(self, code: u8) -> Result<(), TrialError> {
        self.publish(Kind::TrialFailed, code)
    }

    fn publish(self, kind: Kind, code: u8) -> Result<(), TrialError> {
        let frame = StatusFrame {
            role: Role::Trial,
            kind,
            code,
            transaction: self.transaction,
            nonce: self.nonce,
            sequence: 1,
        };
        // Encode validates kind/code consistency (reject/failed require nonzero, ready zero)
        // before any bytes are written or the event is signaled.
        let bytes = frame.encode()?;
        // Write the complete canonical frame before making the status observable.
        self.status.write(&bytes)?;
        self.trial_status.signal()?;
        Ok(())
    }
}

/// Fully admitted trial context. Splitting yields the one-shot status reporter and the
/// commit-receipt waiter that owns the adopted exclusive gate and pinned directories.
pub(super) struct AdmittedTrial {
    reporter: TrialReporter,
    waiter: TrialCommitWaiter,
}

impl AdmittedTrial {
    pub(super) fn into_parts(self) -> (TrialReporter, TrialCommitWaiter) {
        (self.reporter, self.waiter)
    }

    pub(super) fn transaction(&self) -> [u8; 16] {
        self.waiter.control.transaction
    }

    pub(super) fn nonce(&self) -> [u8; 16] {
        self.waiter.control.nonce
    }

    pub(super) fn control(&self) -> &Control {
        &self.waiter.control
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrialTerminal {
    Unconfirmed(TrialUnconfirmed),
    Invalid(TrialCommitInvalid),
}

/// Owns the admitted trial's exclusive gate, pinned directories, helper process handle and
/// commit receipt wait event after `TrialReady`. Holding this value keeps the inherited
/// gate reservation for the process lifetime; the gate is moved into `TrialCommitVerified`
/// only after a timely receipt and full read-only verification. Terminal failures keep the
/// waiter usable only to replay the same read-only outcome and never promote.
pub(super) struct TrialCommitWaiter {
    control: Control,
    layout: LayoutPaths,
    target_directory: Directory,
    staging_directory: Directory,
    gate: Option<Exclusive>,
    helper_process: ProcessHandle,
    commit_receipt: WaitEvent,
    user: User,
    terminal: Option<TrialTerminal>,
}

impl TrialCommitWaiter {
    /// Blocking wait for the helper's commit receipt or helper exit, bounded by the caller's absolute
    /// monotonic deadline (derived from the helper's 60-second launch budget), then verify the
    /// durable committed record, the current target image and the held gate read-only.
    #[allow(
        dead_code,
        reason = "the trial window polls non-blockingly; the blocking form remains for callers/tests"
    )]
    pub(super) fn poll_commit(&mut self, deadline: Instant) -> TrialCommitPoll {
        match std::env::current_exe() {
            Ok(current) => self.poll_commit_observed(deadline, &current),
            Err(_) => self.finish_invalid(TrialCommitInvalid::TargetChanged),
        }
    }

    /// Internal entry accepting the observed current executable path so tests can exercise the
    /// verification against synthetic target files without replacing the test runner binary.
    fn poll_commit_observed(&mut self, deadline: Instant, current_exe: &Path) -> TrialCommitPoll {
        if let Some(terminal) = self.terminal {
            return Self::from_terminal(terminal);
        }
        if self.gate.is_none() {
            return TrialCommitPoll::Invalid(TrialCommitInvalid::AlreadyVerified);
        }
        let progress = wait_receipt_or_exit(&self.commit_receipt, &self.helper_process, deadline);
        match progress {
            ReceiptWait::Failed => self.finish_invalid(TrialCommitInvalid::WaitFailed),
            // Blocking waits never return `Pending`; treat any unexpected value as a deadline.
            ReceiptWait::Pending | ReceiptWait::Deadline => {
                self.finish_unconfirmed(TrialUnconfirmed::Deadline)
            }
            ReceiptWait::Exited(code) => {
                self.finish_unconfirmed(TrialUnconfirmed::HelperExited(code))
            }
            ReceiptWait::Receipt => {
                if Instant::now() >= deadline {
                    return self.finish_unconfirmed(TrialUnconfirmed::Deadline);
                }
                let verified = self.verify_commit(current_exe);
                if let Err(reason) = verified {
                    return self.finish_invalid(reason);
                }
                let Some(gate) = self.gate.take() else {
                    return self.finish_invalid(TrialCommitInvalid::GateLost);
                };
                TrialCommitPoll::Verified(Box::new(TrialCommitVerified {
                    transaction: self.control.transaction,
                    old: self.control.old,
                    new: self.control.new,
                    _gate: Some(gate),
                }))
            }
        }
    }

    /// Non-blocking check for the helper's commit receipt or exit, bounded by the same
    /// absolute deadline as [`Self::poll_commit`]. Returns `None` while still waiting; once
    /// the deadline is reached, the helper exited, or a receipt was verified, the terminal
    /// state is recorded and returned exactly like [`Self::poll_commit`].
    pub(super) fn try_poll_commit(&mut self, deadline: Instant) -> Option<TrialCommitPoll> {
        match std::env::current_exe() {
            Ok(current) => self.try_poll_commit_observed(deadline, &current),
            Err(_) => Some(self.finish_invalid(TrialCommitInvalid::TargetChanged)),
        }
    }

    fn try_poll_commit_observed(
        &mut self,
        deadline: Instant,
        current_exe: &Path,
    ) -> Option<TrialCommitPoll> {
        if let Some(terminal) = self.terminal {
            return Some(Self::from_terminal(terminal));
        }
        if self.gate.is_none() {
            return Some(TrialCommitPoll::Invalid(
                TrialCommitInvalid::AlreadyVerified,
            ));
        }
        let progress = poll_receipt_or_exit(&self.commit_receipt, &self.helper_process, deadline);
        match progress {
            ReceiptWait::Failed => Some(self.finish_invalid(TrialCommitInvalid::WaitFailed)),
            ReceiptWait::Pending => None,
            ReceiptWait::Deadline => Some(self.finish_unconfirmed(TrialUnconfirmed::Deadline)),
            ReceiptWait::Exited(code) => {
                Some(self.finish_unconfirmed(TrialUnconfirmed::HelperExited(code)))
            }
            ReceiptWait::Receipt => {
                if Instant::now() >= deadline {
                    return Some(self.finish_unconfirmed(TrialUnconfirmed::Deadline));
                }
                if let Err(reason) = self.verify_commit(current_exe) {
                    return Some(self.finish_invalid(reason));
                }
                let Some(gate) = self.gate.take() else {
                    return Some(self.finish_invalid(TrialCommitInvalid::GateLost));
                };
                Some(TrialCommitPoll::Verified(Box::new(TrialCommitVerified {
                    transaction: self.control.transaction,
                    old: self.control.old,
                    new: self.control.new,
                    _gate: Some(gate),
                })))
            }
        }
    }

    fn verify_commit(&self, current_exe: &Path) -> Result<(), TrialCommitInvalid> {
        transaction::verify_committed_record(
            &self.target_directory,
            &self.staging_directory,
            &self.layout.target_name,
            self.control.transaction,
            self.control.old,
            self.control.new,
        )
        .map_err(|error| match error {
            CommitRecordError::Missing => TrialCommitInvalid::RecordMissing,
            CommitRecordError::Malformed => TrialCommitInvalid::RecordMalformed,
            CommitRecordError::Mismatch => TrialCommitInvalid::RecordMismatch,
            CommitRecordError::Recovery => TrialCommitInvalid::RecoveryMismatch,
            CommitRecordError::Directory => TrialCommitInvalid::DirectoryChanged,
        })?;
        let observed =
            image::disk_path(current_exe).map_err(|_| TrialCommitInvalid::TargetChanged)?;
        if observed != self.layout.target {
            return Err(TrialCommitInvalid::TargetChanged);
        }
        self.target_directory
            .recheck()
            .map_err(|_| TrialCommitInvalid::TargetChanged)?;
        self.staging_directory
            .recheck()
            .map_err(|_| TrialCommitInvalid::DirectoryChanged)?;
        let mut file = image::open(&self.layout.target, FILE_SHARE_READ, false)
            .map_err(|_| TrialCommitInvalid::TargetChanged)?;
        self.user
            .check_file(&file, &self.layout.target)
            .map_err(|_| TrialCommitInvalid::TargetChanged)?;
        let current = image::identify(&mut file, &self.layout.target)
            .map_err(|_| TrialCommitInvalid::TargetChanged)?;
        if current != self.control.new {
            return Err(TrialCommitInvalid::TargetChanged);
        }
        self.target_directory
            .recheck()
            .map_err(|_| TrialCommitInvalid::TargetChanged)?;
        let gate = self.gate.as_ref().ok_or(TrialCommitInvalid::GateLost)?;
        gate.recheck(&self.target_directory, &self.layout.target_name)
            .map_err(|_| TrialCommitInvalid::GateLost)?;
        Ok(())
    }

    fn finish_invalid(&mut self, reason: TrialCommitInvalid) -> TrialCommitPoll {
        self.terminal = Some(TrialTerminal::Invalid(reason));
        TrialCommitPoll::Invalid(reason)
    }

    fn finish_unconfirmed(&mut self, reason: TrialUnconfirmed) -> TrialCommitPoll {
        self.terminal = Some(TrialTerminal::Unconfirmed(reason));
        TrialCommitPoll::Unconfirmed(reason)
    }

    fn from_terminal(terminal: TrialTerminal) -> TrialCommitPoll {
        match terminal {
            TrialTerminal::Unconfirmed(reason) => TrialCommitPoll::Unconfirmed(reason),
            TrialTerminal::Invalid(reason) => TrialCommitPoll::Invalid(reason),
        }
    }
}

enum ReceiptWait {
    Receipt,
    Exited(u32),
    Pending,
    Deadline,
    Failed,
}

/// Non-blocking check for the inherited commit receipt (index 0, priority) or helper process
/// exit (index 1). Receipt wins over a simultaneous helper exit. A receipt first observed at
/// or after the deadline is refused as `Deadline` without consuming the terminal state.
fn poll_receipt_or_exit(
    receipt: &WaitEvent,
    helper: &ProcessHandle,
    deadline: Instant,
) -> ReceiptWait {
    if Instant::now() >= deadline {
        return ReceiptWait::Deadline;
    }
    let handles = [receipt.raw_handle(), helper.raw_handle()];
    // SAFETY: both handles are live and owned for the duration of the call. The receipt event
    // is manual-reset and the helper process handle was narrowed with SYNCHRONIZE. Receipt is
    // index 0 so it wins over a simultaneous helper exit; a zero timeout never blocks the UI.
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 0) } {
        WAIT_OBJECT_0 => {
            if Instant::now() < deadline {
                ReceiptWait::Receipt
            } else {
                ReceiptWait::Deadline
            }
        }
        result if result == WAIT_OBJECT_0 + 1 => match process_exit_code(helper) {
            Ok(code) => ReceiptWait::Exited(code),
            Err(_) => ReceiptWait::Failed,
        },
        WAIT_TIMEOUT => ReceiptWait::Pending,
        _ => ReceiptWait::Failed,
    }
}

/// Wait for the inherited commit receipt (index 0, priority) or helper process exit (index 1)
/// up to a finite absolute deadline. Receipt wins even when the helper exited after signaling
/// it. A receipt first observed at or after the deadline is refused as `Deadline`.
fn wait_receipt_or_exit(
    receipt: &WaitEvent,
    helper: &ProcessHandle,
    deadline: Instant,
) -> ReceiptWait {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return ReceiptWait::Deadline;
    }
    let ms = remaining
        .as_micros()
        .div_ceil(1_000)
        .clamp(1, u128::from(u32::MAX - 1)) as u32;
    let handles = [receipt.raw_handle(), helper.raw_handle()];
    // SAFETY: both handles are live and owned for the duration of the wait. The receipt event
    // is manual-reset and the helper process handle was narrowed with SYNCHRONIZE. Receipt is
    // index 0 so it wins over a simultaneous helper exit.
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) } {
        WAIT_OBJECT_0 => {
            if Instant::now() < deadline {
                ReceiptWait::Receipt
            } else {
                ReceiptWait::Deadline
            }
        }
        result if result == WAIT_OBJECT_0 + 1 => match process_exit_code(helper) {
            Ok(code) => ReceiptWait::Exited(code),
            Err(_) => ReceiptWait::Failed,
        },
        WAIT_TIMEOUT => ReceiptWait::Deadline,
        _ => ReceiptWait::Failed,
    }
}

/// Production trial entry point: admit the exact bootstrap locator list, observe the real
/// current executable path, helper parent pid and helper-process handle properties, then run
/// the validation split. Only argv locators are accepted; environment and extra arguments are
/// never consulted and nothing in argv beyond the inherited handle slots is trusted.
pub(super) fn admit_trial_bootstrap<I>(args: I) -> Result<AdmittedTrial, TrialError>
where
    I: IntoIterator<Item = OsString>,
{
    let child = bootstrap::admit_trial(args)?;
    let user = User::unelevated()?;
    let current_exe = std::env::current_exe().map_err(|source| {
        WinUpdateError::win32_source("current_exe for trial admission", source)
    })?;
    let observation = observe_process(&child.helper_process)?;
    admit_observed(child, user, &current_exe, &observation)
}

/// Validation split with explicit process observations and current executable path for tests.
fn admit_observed(
    child: TrialChild,
    user: User,
    current_exe: &Path,
    observation: &ProcessObservation,
) -> Result<AdmittedTrial, TrialError> {
    let TrialChild {
        control,
        status,
        trial_status,
        commit_receipt,
        helper_process,
        gate,
    } = child;
    let layout = derive_layout(&control)?;
    validate_current_exe(&layout, current_exe)?;

    let target_directory = Directory::open(&layout.parent)?;
    if target_directory.path() != layout.parent.as_path() {
        return Err(WinUpdateError::unsafe_path(&layout.parent).into());
    }
    target_directory.recheck()?;
    user.check_directory(&target_directory, false)?;

    let staging_directory = Directory::open(&layout.staging)?;
    if staging_directory.path() != layout.staging.as_path()
        || staging_directory.id().volume != target_directory.id().volume
        || staging_directory.id() == target_directory.id()
    {
        return Err(WinUpdateError::unsafe_path(&layout.staging).into());
    }
    staging_directory.recheck()?;
    user.check_directory(&staging_directory, true)?;

    let target_image = identify_user_file(&user, &layout.target)?;
    if target_directory.id().volume != target_image.id.volume {
        return Err(WinUpdateError::unsafe_path(&layout.target).into());
    }
    validate_target_image(&control, &target_directory, target_image)?;
    let helper_image = identify_user_file(&user, &layout.helper)?;
    validate_helper_image(&control, helper_image, &staging_directory)?;

    let handle_pid = helper_process.pid()?;
    validate_process_identity(&layout, handle_pid, observation)?;
    let gate = Gate::admit_child(gate, &target_directory, &layout.target_name)?;

    let transaction = control.transaction;
    let nonce = control.nonce;
    let reporter = TrialReporter::new(status, trial_status, transaction, nonce);
    let waiter = TrialCommitWaiter {
        control,
        layout,
        target_directory,
        staging_directory,
        gate: Some(gate),
        helper_process,
        commit_receipt,
        user,
        terminal: None,
    };
    Ok(AdmittedTrial { reporter, waiter })
}

fn identify_user_file(user: &User, path: &Path) -> Result<Image, TrialError> {
    let mut file = image::open(path, FILE_SHARE_READ, false)?;
    user.check_file(&file, path)?;
    Ok(image::identify(&mut file, path)?)
}

/// Validate and derive the target name, parent directory, fixed transaction staging directory
/// and fixed `helper.exe` path from the trial control document alone.
fn derive_layout(control: &Control) -> Result<LayoutPaths, TrialError> {
    if control.role != Role::Trial {
        return Err(TrialError::ControlRole);
    }
    if control.transaction == [0u8; 16] {
        return Err(TrialError::ZeroTransaction);
    }
    if control.nonce.iter().all(|&byte| byte == 0) {
        return Err(TrialError::ZeroNonce);
    }
    let len = usize::try_from(control.feed_len)
        .map_err(|_| TrialError::FeedLength { len: usize::MAX })?;
    if len != 0 {
        return Err(TrialError::FeedLength { len });
    }
    let raw = Path::new(&control.target);
    let target = image::disk_path(raw).map_err(|_| TrialError::TargetPath)?;
    if target.as_os_str() != raw.as_os_str() {
        return Err(TrialError::TargetPath);
    }
    let Some(parent) = target.parent().map(Path::to_path_buf) else {
        return Err(TrialError::TargetPath);
    };
    let Some(name) = target
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
    else {
        return Err(TrialError::TargetPath);
    };
    if !image::valid_name(&name) || !name.to_ascii_lowercase().ends_with(".exe") {
        return Err(TrialError::TargetPath);
    }
    let staging = parent.join(format!(".browser-harbor-update-{}", Gate::key(&name)));
    let helper = staging.join(HELPER_NAME);
    Ok(LayoutPaths {
        target,
        target_name: name,
        parent,
        staging,
        helper,
    })
}

fn validate_current_exe(layout: &LayoutPaths, current_exe: &Path) -> Result<(), TrialError> {
    let observed = image::disk_path(current_exe).map_err(|_| TrialError::CurrentExe)?;
    if observed != layout.target {
        return Err(TrialError::CurrentExe);
    }
    Ok(())
}

fn validate_target_image(
    control: &Control,
    directory: &Directory,
    target_image: Image,
) -> Result<(), TrialError> {
    if target_image != control.new {
        return Err(TrialError::TargetImage);
    }
    if control.old.id == control.new.id
        || control.old.id.volume != directory.id().volume
        || control.new.id.volume != directory.id().volume
    {
        return Err(TrialError::ControlImages);
    }
    Ok(())
}

fn validate_helper_image(
    control: &Control,
    helper_image: Image,
    staging: &Directory,
) -> Result<(), TrialError> {
    if helper_image.len != control.old.len {
        return Err(TrialError::HelperImageLength {
            observed: helper_image.len,
            expected: control.old.len,
        });
    }
    if helper_image.digest != control.old.digest {
        return Err(TrialError::HelperImageDigest);
    }
    if helper_image.id.volume != control.old.id.volume
        || helper_image.id.volume != staging.id().volume
        || helper_image.id == control.old.id
        || helper_image.id == control.new.id
    {
        return Err(TrialError::HelperImageId);
    }
    Ok(())
}

fn validate_process_identity(
    layout: &LayoutPaths,
    handle_pid: u32,
    observation: &ProcessObservation,
) -> Result<(), TrialError> {
    if observation.helper_pid != handle_pid {
        return Err(TrialError::HelperPid {
            observed: observation.helper_pid,
            handle: handle_pid,
        });
    }
    if observation.parent_pid == 0 || observation.parent_pid != handle_pid {
        return Err(TrialError::ParentPid {
            parent: observation.parent_pid,
            helper: handle_pid,
        });
    }
    if !observation.helper_alive {
        return Err(TrialError::HelperProcessExited);
    }
    if observation.helper_image_path != layout.helper {
        return Err(TrialError::HelperImagePath);
    }
    Ok(())
}

/// Observe the real helper-process handle and the current trial process's parent. Only
/// ordinary user rights are required: the inherited helper handle carries wait and limited
/// query.
fn observe_process(helper: &ProcessHandle) -> Result<ProcessObservation, TrialError> {
    Ok(ProcessObservation {
        helper_pid: helper.pid()?,
        parent_pid: parent_process_id()?,
        helper_alive: process_alive(helper)?,
        helper_image_path: process_image_path(helper)?,
    })
}

/// Parent process id of the current trial process via a Toolhelp snapshot, requiring no
/// privileges beyond the ordinary account.
fn parent_process_id() -> Result<u32, TrialError> {
    // SAFETY: always-safe Win32 query for the current process id.
    let current = unsafe { GetCurrentProcessId() };
    parent_process_id_of(current)
}

fn parent_process_id_of(process_id: u32) -> Result<u32, TrialError> {
    // SAFETY: kernel32 snapshot API; no handle names or target process needed.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(WinUpdateError::win32("CreateToolhelp32Snapshot for trial parent").into());
    }
    // SAFETY: CreateToolhelp32Snapshot returned a new owned handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: PROCESSENTRY32W is a plain C struct that is valid when zero-filled.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: live snapshot handle and a valid PROCESSENTRY32W with dwSize initialized.
    if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
        return Err(WinUpdateError::win32("Process32FirstW for trial parent").into());
    }
    loop {
        if entry.th32ProcessID == process_id {
            let parent = entry.th32ParentProcessID;
            if parent == 0 || parent == process_id {
                return Err(TrialError::ParentProcess);
            }
            return Ok(parent);
        }
        // SAFETY: live snapshot handle and valid entry buffer.
        if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return if io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_FILES as i32)
            {
                Err(TrialError::ParentProcess)
            } else {
                Err(WinUpdateError::win32("Process32NextW for trial parent").into())
            };
        }
    }
}

fn process_alive(process: &ProcessHandle) -> Result<bool, TrialError> {
    // SAFETY: live admitted process handle; zero timeout never blocks.
    match unsafe { WaitForSingleObject(process.raw_handle(), 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        WAIT_FAILED => {
            Err(WinUpdateError::win32("WaitForSingleObject for trial helper state").into())
        }
        result => Err(TrialError::WaitResult { result }),
    }
}

fn process_image_path(process: &ProcessHandle) -> Result<PathBuf, TrialError> {
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    // SAFETY: live admitted process handle with limited query rights and a writable UTF-16
    // buffer whose capacity is supplied in `len`.
    if unsafe { QueryFullProcessImageNameW(process.raw_handle(), 0, buffer.as_mut_ptr(), &mut len) }
        == 0
    {
        return Err(WinUpdateError::win32("QueryFullProcessImageNameW for trial helper").into());
    }
    let Some(observed) = buffer.get(..len as usize) else {
        return Err(TrialError::HelperImagePath);
    };
    let raw = PathBuf::from(OsString::from_wide(observed));
    image::disk_path(&raw).map_err(|_| TrialError::HelperImagePath)
}

fn process_exit_code(process: &ProcessHandle) -> Result<u32, WinUpdateError> {
    let mut code = 0u32;
    // SAFETY: live admitted process handle with limited query rights and a valid output pointer.
    if unsafe { GetExitCodeProcess(process.raw_handle(), &mut code) } == 0 {
        return Err(WinUpdateError::win32("GetExitCodeProcess for trial helper"));
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::super::bootstrap::{
        BOOTSTRAP_MARKER, CONTROL_SCHEMA, STATUS_LEN, SectionKind, TrialChannels, admit_trial,
    };
    use super::super::gate::ChildHandle;
    use super::super::image::Id;
    use super::super::peer::inherit;
    use super::*;
    use serde::Serialize;
    use std::{
        fs,
        process::{Child as StdChild, Command, Stdio},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{DuplicateHandle, HANDLE},
        System::Threading::{
            GetCurrentProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        },
    };

    const TARGET_NAME: &str = "Browser Harbor 空格.exe";
    const OLD_BYTES: &[u8] = b"MZ synthetic old trial admission image";
    const NEW_BYTES: &[u8] = b"MZ synthetic new trial admission image";

    fn user_tmpdir(prefix: &str) -> tempfile::TempDir {
        let base = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let canonical = std::fs::canonicalize(&base).unwrap_or(base);
        let text = canonical.to_string_lossy();
        let base = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text));
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(base)
            .unwrap()
    }

    fn identify_at(path: &Path) -> Image {
        let mut file = image::open(path, FILE_SHARE_READ, false).unwrap();
        image::identify(&mut file, path).unwrap()
    }

    fn args_from_raw(raw: &[usize]) -> Vec<OsString> {
        std::iter::once(OsString::from(BOOTSTRAP_MARKER))
            .chain(raw.iter().map(|slot| OsString::from(slot.to_string())))
            .collect()
    }

    fn rejection(result: Result<AdmittedTrial, TrialError>) -> TrialError {
        match result {
            Ok(_) => panic!("trial admission unexpectedly succeeded"),
            Err(error) => error,
        }
    }

    fn reporter_error(result: Result<(), TrialError>) -> TrialError {
        match result {
            Ok(()) => panic!("trial status report unexpectedly succeeded"),
            Err(error) => error,
        }
    }

    struct TrialFixture {
        directory_path: PathBuf,
        parent_id: Id,
        staging_path: PathBuf,
        staging_id: Id,
        target_name: String,
        target_path: PathBuf,
        helper_path: PathBuf,
        old: Image,
        new: Image,
        recovery: Image,
        control: Control,
        exclusive: Option<Exclusive>,
        channels: TrialChannels,
        waiter: Option<TrialCommitWaiter>,
        _root: tempfile::TempDir,
        _old_root: tempfile::TempDir,
    }

    impl TrialFixture {
        fn new() -> Self {
            let user = User::fixture_current().unwrap();
            let root = user_tmpdir("harbor trial fixture ");
            let old_root = user_tmpdir("harbor trial old ");
            let directory = Directory::open(root.path()).unwrap();
            let directory_path = directory.path().to_path_buf();
            let parent_id = directory.id();
            let target_name = TARGET_NAME.to_owned();
            let target_path = directory_path.join(&target_name);

            let old_source = old_root.path().join("old-source.exe");
            fs::write(&old_source, OLD_BYTES).unwrap();
            let old = identify_at(&old_source);

            let staging_path = directory_path.join(format!(
                ".browser-harbor-update-{}",
                Gate::key(&target_name)
            ));
            user.create_private_directory(&staging_path).unwrap();
            let staging_directory = Directory::open(&staging_path).unwrap();
            let staging_id = staging_directory.id();
            drop(staging_directory);

            let helper_path = staging_path.join(HELPER_NAME);
            fs::write(&helper_path, OLD_BYTES).unwrap();
            let recovery_path = staging_path.join("recovery.exe");
            fs::write(&recovery_path, OLD_BYTES).unwrap();
            let recovery = identify_at(&recovery_path);
            fs::write(&target_path, NEW_BYTES).unwrap();
            let new = identify_at(&target_path);

            let control = Control {
                schema: CONTROL_SCHEMA,
                role: Role::Trial,
                transaction: [0x61; 16],
                nonce: image::random_bytes::<16>().unwrap(),
                target: target_path.to_str().unwrap().to_owned(),
                old,
                new,
                feed_len: 0,
            };
            let gate = Gate::new(&directory, &target_name);
            let exclusive = gate
                .upgrade(gate.shared().unwrap().unwrap())
                .unwrap()
                .unwrap();
            let channels = TrialChannels::create().unwrap();
            channels.publish(&control).unwrap();
            Self {
                directory_path,
                parent_id,
                staging_path,
                staging_id,
                target_name,
                target_path,
                helper_path,
                old,
                new,
                recovery,
                control,
                exclusive: Some(exclusive),
                channels,
                waiter: None,
                _root: root,
                _old_root: old_root,
            }
        }

        fn observation(&self) -> ProcessObservation {
            let pid = std::process::id();
            ProcessObservation {
                helper_pid: pid,
                parent_pid: pid,
                helper_alive: true,
                helper_image_path: self.helper_path.clone(),
            }
        }

        fn child(&self) -> TrialChild {
            let raw = self
                .channels
                .export(self.exclusive.as_ref().expect("fixture exclusive gate"))
                .unwrap()
                .into_raw_slots();
            admit_trial(args_from_raw(&raw)).unwrap()
        }

        fn admit_ready(&mut self) {
            let child = self.child();
            let observation = self.observation();
            let admitted = admit_observed(
                child,
                User::fixture_current().unwrap(),
                &self.target_path,
                &observation,
            )
            .unwrap();
            // Drop the fixture's original helper-side handle; the trial's adopted duplicate
            // keeps the same exclusive file object reservation for the process lifetime.
            self.exclusive = None;
            let (reporter, waiter) = admitted.into_parts();
            reporter.ready().unwrap();
            self.waiter = Some(waiter);
        }

        fn waiter_mut(&mut self) -> &mut TrialCommitWaiter {
            self.waiter.as_mut().expect("admitted trial waiter")
        }

        fn signal_receipt(&self) {
            self.channels.commit_receipt().signal().unwrap();
        }

        fn valid_record(&self) -> TestRecord {
            TestRecord {
                schema: 1,
                transaction: self.control.transaction,
                parent: self.parent_id,
                directory: self.staging_id,
                old: self.old,
                new: self.new,
                recovery: self.recovery,
            }
        }

        fn write_record(&self, record: &TestRecord) {
            let bytes = serde_json::to_vec(record).unwrap();
            fs::write(self.staging_path.join("committed.json"), bytes).unwrap();
        }
    }

    #[derive(Debug, Clone, Serialize)]
    struct TestRecord {
        schema: u32,
        transaction: [u8; 16],
        parent: Id,
        directory: Id,
        old: Image,
        new: Image,
        recovery: Image,
    }

    fn snapshot(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let entry = entry.unwrap();
                let path = entry.path();
                // The exclusive gate lock file is held with share=0 and is never touched by
                // trial verification; skip it when checking read-only behavior.
                if path.extension().and_then(|ext| ext.to_str()) == Some("lock") {
                    continue;
                }
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                let metadata = fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    out.push((rel, None));
                    walk(base, &path, out);
                } else {
                    out.push((rel, Some(fs::read(&path).unwrap())));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    fn gate_is_exclusive(directory_path: &Path, target_name: &str) -> bool {
        let directory = Directory::open(directory_path).unwrap();
        Gate::new(&directory, target_name)
            .shared()
            .unwrap()
            .is_none()
    }

    fn wait_gate_shared(directory_path: &Path, target_name: &str) {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            if !gate_is_exclusive(directory_path, target_name) {
                return;
            }
            assert!(Instant::now() < until, "gate did not release");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn compile_peer_fixture(path: &Path) {
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/infra/windows/app_update/peer_fixture.rs");
        let output = Command::new(compiler)
            .arg(source)
            .args(["--edition=2024", "-D", "warnings", "-o"])
            .arg(path)
            .output()
            .expect("run rustc for peer fixture");
        assert!(
            output.status.success(),
            "peer fixture compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn narrow_handle(raw: HANDLE, access: u32) -> OwnedHandle {
        assert!(!raw.is_null());
        let mut duplicated = ptr::null_mut();
        // SAFETY: raw is a live handle owned by the caller for the duration of this call.
        let ok = unsafe {
            let current = GetCurrentProcess();
            DuplicateHandle(current, raw, current, &mut duplicated, access, 0, 0)
        };
        assert_ne!(
            ok,
            0,
            "DuplicateHandle failed: {}",
            io::Error::last_os_error()
        );
        assert!(!duplicated.is_null());
        // SAFETY: DuplicateHandle returned a new handle owned by this test.
        unsafe { OwnedHandle::from_raw_handle(duplicated) }
    }

    fn narrow_process(raw: HANDLE) -> ProcessHandle {
        ProcessHandle::fixture(narrow_handle(
            raw,
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
        ))
    }

    fn spawn_wait_child(root: &Path, code: u8, delay_ms: u64) -> (StdChild, ProcessHandle) {
        let exe = root.join("wait-fixture.exe");
        if !exe.is_file() {
            compile_peer_fixture(&exe);
        }
        let child = Command::new(&exe)
            .args(["--wait-fixture", &code.to_string(), &delay_ms.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let process = narrow_process(child.as_raw_handle());
        (child, process)
    }

    struct ReporterFixture {
        _root: tempfile::TempDir,
        channels: TrialChannels,
        control: Control,
        child: TrialChild,
    }

    fn reporter_fixture() -> ReporterFixture {
        let root = user_tmpdir("harbor trial reporter ");
        let directory = Directory::open(root.path()).unwrap();
        let target_name = "Browser Harbor reporter.exe".to_owned();
        let gate = Gate::new(&directory, &target_name);
        let exclusive = gate
            .upgrade(gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap();
        let control = Control {
            schema: CONTROL_SCHEMA,
            role: Role::Trial,
            transaction: [0x15; 16],
            nonce: image::random_bytes::<16>().unwrap(),
            target: directory
                .path()
                .join(&target_name)
                .to_str()
                .unwrap()
                .to_owned(),
            old: Image {
                id: Id {
                    volume: 1,
                    file: [1; 16],
                },
                len: 1,
                digest: [2; 32],
            },
            new: Image {
                id: Id {
                    volume: 1,
                    file: [3; 16],
                },
                len: 2,
                digest: [4; 32],
            },
            feed_len: 0,
        };
        let channels = TrialChannels::create().unwrap();
        channels.publish(&control).unwrap();
        let raw = channels.export(&exclusive).unwrap().into_raw_slots();
        let child = admit_trial(args_from_raw(&raw)).unwrap();
        ReporterFixture {
            _root: root,
            channels,
            control,
            child,
        }
    }

    fn poll_receipt(fixture: &mut TrialFixture) -> TrialCommitPoll {
        fixture.signal_receipt();
        let target = fixture.target_path.clone();
        let deadline = Instant::now() + Duration::from_secs(4);
        fixture.waiter_mut().poll_commit_observed(deadline, &target)
    }

    fn invalid_record_case(mutate: impl FnOnce(&mut TestRecord)) -> TrialCommitInvalid {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        let mut record = fixture.valid_record();
        mutate(&mut record);
        fixture.write_record(&record);
        let before = snapshot(fixture._root.path());
        let outcome = poll_receipt(&mut fixture);
        assert_eq!(
            snapshot(fixture._root.path()),
            before,
            "invalid poll must not modify files"
        );
        match outcome {
            TrialCommitPoll::Invalid(reason) => reason,
            other => panic!("expected invalid outcome, got {other:?}"),
        }
    }

    #[test]
    fn valid_admission_populates_context_and_holds_adopted_gate() {
        let mut fixture = TrialFixture::new();
        let child = fixture.child();
        let observation = fixture.observation();
        let admitted = admit_observed(
            child,
            User::fixture_current().unwrap(),
            &fixture.target_path,
            &observation,
        )
        .unwrap();
        fixture.exclusive = None;
        assert_eq!(admitted.transaction(), fixture.control.transaction);
        assert_eq!(admitted.nonce(), fixture.control.nonce);
        assert_eq!(admitted.control(), &fixture.control);
        let (reporter, waiter) = admitted.into_parts();
        assert_eq!(waiter.control, fixture.control);
        assert_eq!(waiter.layout.target, fixture.target_path);
        assert_eq!(waiter.layout.target_name, fixture.target_name);
        assert_eq!(waiter.layout.parent, fixture.directory_path);
        assert_eq!(waiter.layout.staging, fixture.staging_path);
        assert_eq!(waiter.layout.helper, fixture.helper_path);
        assert_eq!(
            waiter.target_directory.path(),
            fixture.directory_path.as_path()
        );
        assert_eq!(
            waiter.staging_directory.path(),
            fixture.staging_path.as_path()
        );
        assert_eq!(waiter.staging_directory.id(), fixture.staging_id);
        assert!(waiter.target_directory.id() != waiter.staging_directory.id());
        assert_eq!(
            waiter.target_directory.id().volume,
            waiter.staging_directory.id().volume
        );
        assert_eq!(waiter.helper_process.pid().unwrap(), std::process::id());
        assert!(!waiter.commit_receipt.signaled().unwrap());
        assert!(
            Gate::new(&waiter.target_directory, &waiter.layout.target_name)
                .shared()
                .unwrap()
                .is_none(),
            "adopted gate must keep the share=0 reservation"
        );
        waiter
            .gate
            .as_ref()
            .unwrap()
            .recheck(&waiter.target_directory, &waiter.layout.target_name)
            .unwrap();

        reporter.ready().unwrap();
        fixture
            .channels
            .trial_status()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        let frame =
            StatusFrame::decode(&fixture.channels.status().read::<STATUS_LEN>().unwrap()).unwrap();
        assert_eq!(
            frame,
            StatusFrame {
                role: Role::Trial,
                kind: Kind::TrialReady,
                code: 0,
                transaction: fixture.control.transaction,
                nonce: fixture.control.nonce,
                sequence: 1,
            }
        );
        drop(waiter);
        wait_gate_shared(&fixture.directory_path, &fixture.target_name);
    }

    #[test]
    fn admission_normalizes_verbatim_current_exe_path() {
        let fixture = TrialFixture::new();
        let child = fixture.child();
        let observation = fixture.observation();
        let verbatim = PathBuf::from(format!(r"\\?\{}", fixture.target_path.display()));
        let admitted = admit_observed(
            child,
            User::fixture_current().unwrap(),
            &verbatim,
            &observation,
        )
        .unwrap();
        let (_reporter, waiter) = admitted.into_parts();
        assert_eq!(waiter.layout.target, fixture.target_path);
    }

    #[test]
    fn admission_rejects_wrong_role_zero_identifiers_and_feed_length() {
        let fixture = TrialFixture::new();
        let observation = fixture.observation();

        let mut child = fixture.child();
        child.control.role = Role::Helper;
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &observation
            )),
            TrialError::ControlRole
        ));

        let mut child = fixture.child();
        child.control.transaction = [0u8; 16];
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &observation
            )),
            TrialError::ZeroTransaction
        ));

        let mut child = fixture.child();
        child.control.nonce = [0u8; 16];
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &observation
            )),
            TrialError::ZeroNonce
        ));

        let mut child = fixture.child();
        child.control.feed_len = 1;
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &observation
            )),
            TrialError::FeedLength { len: 1 }
        ));
    }

    #[test]
    fn admission_rejects_target_path_and_current_exe_mismatches() {
        let fixture = TrialFixture::new();
        let observation = fixture.observation();
        assert!(derive_layout(&fixture.control).is_ok());
        for bad in [
            r"relative\BrowserHarbor.exe",
            r"C:relative.exe",
            r"\\?\C:\Users\test\BrowserHarbor.exe",
            r"C:\Users\test\BrowserHarbor",
            r"C:\Users\test\bad<name>.exe",
            r"C:\Users\test\CON.exe",
            r"C:\Users\test\..\BrowserHarbor.exe",
            r"C:\Users\test\\BrowserHarbor.exe",
            r"C:\Users\test\BrowserHarbor.exe.",
            r"C:\",
            "",
        ] {
            let mut control = fixture.control.clone();
            control.target = bad.to_owned();
            assert!(
                matches!(derive_layout(&control), Err(TrialError::TargetPath)),
                "unexpected result for {bad:?}"
            );
        }
        let layout = derive_layout(&fixture.control).unwrap();
        assert_eq!(layout.target, fixture.target_path);
        assert_eq!(layout.target_name, fixture.target_name);
        assert_eq!(layout.parent, fixture.directory_path);
        assert_eq!(layout.staging, fixture.staging_path);
        assert_eq!(layout.helper, fixture.helper_path);

        for bad in [
            fixture.directory_path.join("other.exe"),
            PathBuf::from(r"relative\BrowserHarbor.exe"),
        ] {
            let child = fixture.child();
            let error = rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &bad,
                &observation,
            ));
            assert!(
                matches!(error, TrialError::CurrentExe),
                "unexpected error for {}: {error:?}",
                bad.display()
            );
        }
    }

    #[test]
    fn admission_rejects_target_image_identity_digest_and_alias_mismatches() {
        let fixture = TrialFixture::new();
        let observation = fixture.observation();

        fs::write(&fixture.target_path, b"MZ changed target bytes").unwrap();
        let child = fixture.child();
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &observation
            )),
            TrialError::TargetImage
        ));

        // Same bytes under a new file identity must fail the image comparison.
        let fixture = TrialFixture::new();
        let replacement = fixture.directory_path.join("replacement.tmp");
        fs::write(&replacement, NEW_BYTES).unwrap();
        fs::remove_file(&fixture.target_path).unwrap();
        fs::rename(&replacement, &fixture.target_path).unwrap();
        assert_ne!(identify_at(&fixture.target_path).id, fixture.new.id);
        let child = fixture.child();
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &fixture.observation()
            )),
            TrialError::TargetImage
        ));

        // A hard-linked alias is rejected by the image checks.
        let fixture = TrialFixture::new();
        let alias = fixture.directory_path.join("alias.exe");
        fs::write(&alias, NEW_BYTES).unwrap();
        fs::remove_file(&fixture.target_path).unwrap();
        fs::hard_link(&alias, &fixture.target_path).unwrap();
        let child = fixture.child();
        let error = rejection(admit_observed(
            child,
            User::fixture_current().unwrap(),
            &fixture.target_path,
            &fixture.observation(),
        ));
        assert!(
            matches!(
                error,
                TrialError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );

        // Pure identity rules: old/new must be distinct and on the target volume.
        let fixture = TrialFixture::new();
        let directory = Directory::open(&fixture.directory_path).unwrap();
        let mut control = fixture.control.clone();
        control.old = control.new;
        assert!(matches!(
            validate_target_image(&control, &directory, fixture.new),
            Err(TrialError::ControlImages)
        ));
        let mut control = fixture.control.clone();
        control.old.id.volume = control.new.id.volume.wrapping_add(1);
        assert!(matches!(
            validate_target_image(&control, &directory, fixture.new),
            Err(TrialError::ControlImages)
        ));
    }

    #[test]
    fn admission_rejects_helper_file_image_mismatches_and_missing_helper() {
        // Digest mismatch with unchanged length.
        let fixture = TrialFixture::new();
        let mut changed = OLD_BYTES.to_vec();
        *changed.last_mut().unwrap() ^= 0xFF;
        fs::write(&fixture.helper_path, &changed).unwrap();
        let child = fixture.child();
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &fixture.observation()
            )),
            TrialError::HelperImageDigest
        ));

        // Length mismatch.
        let fixture = TrialFixture::new();
        let mut longer = OLD_BYTES.to_vec();
        longer.push(0);
        fs::write(&fixture.helper_path, &longer).unwrap();
        let child = fixture.child();
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &fixture.observation()
            )),
            TrialError::HelperImageLength { observed, expected }
                if observed == fixture.old.len + 1 && expected == fixture.old.len
        ));

        // Missing helper copy is rejected.
        let fixture = TrialFixture::new();
        fs::remove_file(&fixture.helper_path).unwrap();
        let child = fixture.child();
        let error = rejection(admit_observed(
            child,
            User::fixture_current().unwrap(),
            &fixture.target_path,
            &fixture.observation(),
        ));
        assert!(matches!(error, TrialError::Windows(_)), "{error:?}");

        // Pure identity rules: helper copy must be a distinct file on the old volume.
        let fixture = TrialFixture::new();
        let staging = Directory::open(&fixture.staging_path).unwrap();
        let helper = identify_at(&fixture.helper_path);
        validate_helper_image(&fixture.control, helper, &staging).unwrap();
        for bad in [
            Image {
                id: fixture.old.id,
                ..helper
            },
            Image {
                id: fixture.new.id,
                ..helper
            },
            Image {
                id: Id {
                    volume: fixture.old.id.volume.wrapping_add(1),
                    file: helper.id.file,
                },
                ..helper
            },
        ] {
            assert!(matches!(
                validate_helper_image(&fixture.control, bad, &staging),
                Err(TrialError::HelperImageId)
            ));
        }
    }

    #[test]
    fn admission_rejects_process_observation_mismatches() {
        let fixture = TrialFixture::new();
        let valid = fixture.observation();
        let pid = std::process::id();

        let mismatched = ProcessObservation {
            helper_pid: valid.helper_pid.wrapping_add(1).max(1),
            ..fixture.observation()
        };
        let child = fixture.child();
        let error = rejection(admit_observed(
            child,
            User::fixture_current().unwrap(),
            &fixture.target_path,
            &mismatched,
        ));
        assert!(
            matches!(error, TrialError::HelperPid { observed, handle } if observed == mismatched.helper_pid && handle == pid),
            "{error:?}"
        );

        let mismatched = ProcessObservation {
            parent_pid: valid.parent_pid.wrapping_add(1).max(1),
            ..fixture.observation()
        };
        let child = fixture.child();
        let error = rejection(admit_observed(
            child,
            User::fixture_current().unwrap(),
            &fixture.target_path,
            &mismatched,
        ));
        assert!(
            matches!(error, TrialError::ParentPid { parent, helper } if parent == mismatched.parent_pid && helper == pid),
            "{error:?}"
        );

        let zero_parent = ProcessObservation {
            parent_pid: 0,
            ..fixture.observation()
        };
        let child = fixture.child();
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &zero_parent
            )),
            TrialError::ParentPid { parent: 0, helper } if helper == pid
        ));

        let exited = ProcessObservation {
            helper_alive: false,
            ..fixture.observation()
        };
        let child = fixture.child();
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &exited
            )),
            TrialError::HelperProcessExited
        ));

        let wrong_path = ProcessObservation {
            helper_image_path: fixture.directory_path.join("other-helper.exe"),
            ..fixture.observation()
        };
        let child = fixture.child();
        assert!(matches!(
            rejection(admit_observed(
                child,
                User::fixture_current().unwrap(),
                &fixture.target_path,
                &wrong_path
            )),
            TrialError::HelperImagePath
        ));
    }

    #[test]
    fn admission_rejects_foreign_gate_and_bad_arguments() {
        let fixture = TrialFixture::new();
        let observation = fixture.observation();
        let foreign_root = user_tmpdir("harbor trial foreign gate ");
        let foreign_directory = Directory::open(foreign_root.path()).unwrap();
        let foreign_gate = Gate::new(&foreign_directory, &fixture.target_name);
        let foreign = foreign_gate
            .upgrade(foreign_gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap();
        let mut child = fixture.child();
        child.gate = ChildHandle::fixture(foreign.child_handle(false).unwrap());
        let error = rejection(admit_observed(
            child,
            User::fixture_current().unwrap(),
            &fixture.target_path,
            &observation,
        ));
        assert!(
            matches!(
                error,
                TrialError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );
        foreign
            .recheck(&foreign_directory, &fixture.target_name)
            .unwrap();

        let marker = OsString::from(BOOTSTRAP_MARKER);
        let args = |slots: &[&str]| {
            std::iter::once(marker.clone())
                .chain(slots.iter().map(OsString::from))
                .collect::<Vec<_>>()
        };
        // 8 locator slots select the Helper role.
        assert!(matches!(
            admit_trial_bootstrap(args(&["4", "8", "12", "16", "20", "24", "28", "32"])),
            Err(TrialError::Bootstrap(BootstrapError::WrongRole))
        ));
        assert!(matches!(
            admit_trial_bootstrap(args(&["4", "8", "12", "16", "20", "24", "28"])),
            Err(TrialError::Bootstrap(BootstrapError::ArgumentCount))
        ));
        assert!(matches!(
            admit_trial_bootstrap(vec![OsString::from("--not-bootstrap")]),
            Err(TrialError::Bootstrap(BootstrapError::InvalidMarker))
        ));

        // The production entry rejects the test runner's current_exe as not the target.
        let raw = fixture
            .channels
            .export(fixture.exclusive.as_ref().unwrap())
            .unwrap()
            .into_raw_slots();
        let error = rejection(admit_trial_bootstrap(args_from_raw(&raw)));
        assert!(matches!(error, TrialError::CurrentExe), "{error:?}");
    }

    #[test]
    fn real_process_and_parent_observations_match_os() {
        let current = std::env::current_exe().unwrap();
        let current_normalized = image::disk_path(&current).unwrap();
        // SAFETY: GetCurrentProcess returns a pseudo handle valid for duplication.
        let raw = narrow_handle(
            unsafe { GetCurrentProcess() },
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
        );
        let process = ProcessHandle::fixture(raw);
        let observation = observe_process(&process).unwrap();
        assert_eq!(observation.helper_pid, std::process::id());
        assert_eq!(observation.parent_pid, parent_process_id().unwrap());
        assert_ne!(observation.parent_pid, 0);
        assert_ne!(observation.parent_pid, std::process::id());
        assert!(observation.helper_alive);
        assert_eq!(observation.helper_image_path, current_normalized);
        assert!(process_alive(&process).unwrap());

        let root = user_tmpdir("harbor trial observe ");
        let exe = root.path().join("observe-fixture.exe");
        compile_peer_fixture(&exe);
        let exe_normalized = image::disk_path(&exe).unwrap();
        let mut child = Command::new(&exe)
            .args(["--wait-fixture", "0", "400"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let observed = narrow_process(child.as_raw_handle());
        assert_eq!(observed.pid().unwrap(), child.id());
        assert!(process_alive(&observed).unwrap());
        assert_eq!(process_image_path(&observed).unwrap(), exe_normalized);
        assert_eq!(
            parent_process_id_of(child.id()).unwrap(),
            std::process::id()
        );
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(0));
        assert!(!process_alive(&observed).unwrap());
        assert_eq!(process_exit_code(&observed).unwrap(), 0);
    }

    #[test]
    fn trial_reporter_writes_exact_ready_rejected_and_failed_frames() {
        let fixture = reporter_fixture();
        let ReporterFixture {
            _root,
            channels,
            control,
            child,
        } = fixture;
        let TrialChild {
            status,
            trial_status,
            ..
        } = child;
        let reporter = TrialReporter::new(status, trial_status, control.transaction, control.nonce);
        assert!(
            channels
                .trial_status()
                .wait(Instant::now() + Duration::from_millis(20))
                .is_err(),
            "trial_status must start unsignaled"
        );
        reporter.ready().unwrap();
        channels
            .trial_status()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        let bytes = channels.status().read::<STATUS_LEN>().unwrap();
        let expected = StatusFrame {
            role: Role::Trial,
            kind: Kind::TrialReady,
            code: 0,
            transaction: control.transaction,
            nonce: control.nonce,
            sequence: 1,
        };
        assert_eq!(StatusFrame::decode(&bytes).unwrap(), expected);
        assert_eq!(bytes, expected.encode().unwrap());

        for (kind, code) in [
            (Kind::TrialRejected, TRIAL_REJECT_INSTANCE_OCCUPIED),
            (Kind::TrialRejected, TRIAL_REJECT_CONFIG_REJECTED),
            (Kind::TrialRejected, TRIAL_REJECT_GRAPHICS_UNAVAILABLE),
            (Kind::TrialFailed, TRIAL_FAIL_DEVICE_LOST),
            (Kind::TrialFailed, TRIAL_FAIL_UNCAPTURED_ERROR),
            (Kind::TrialFailed, TRIAL_FAIL_DEADLINE),
        ] {
            let fixture = reporter_fixture();
            let ReporterFixture {
                _root,
                channels,
                control,
                child,
            } = fixture;
            let TrialChild {
                status,
                trial_status,
                ..
            } = child;
            let reporter =
                TrialReporter::new(status, trial_status, control.transaction, control.nonce);
            match kind {
                Kind::TrialRejected => reporter.rejected(code).unwrap(),
                Kind::TrialFailed => reporter.failed(code).unwrap(),
                _ => unreachable!("test only uses trial non-success kinds"),
            }
            channels
                .trial_status()
                .wait(Instant::now() + Duration::from_secs(1))
                .unwrap();
            let bytes = channels.status().read::<STATUS_LEN>().unwrap();
            let expected = StatusFrame {
                role: Role::Trial,
                kind,
                code,
                transaction: control.transaction,
                nonce: control.nonce,
                sequence: 1,
            };
            assert_eq!(StatusFrame::decode(&bytes).unwrap(), expected);
            assert_eq!(bytes, expected.encode().unwrap());
            assert_ne!(code, 0);
        }
    }

    #[test]
    fn trial_reporter_rejects_zero_non_success_codes_without_write_or_signal() {
        for rejected in [true, false] {
            let fixture = reporter_fixture();
            let ReporterFixture {
                _root,
                channels,
                control,
                child,
            } = fixture;
            let TrialChild {
                status,
                trial_status,
                ..
            } = child;
            let reporter =
                TrialReporter::new(status, trial_status, control.transaction, control.nonce);
            let result = if rejected {
                reporter.rejected(0)
            } else {
                reporter.failed(0)
            };
            assert!(matches!(
                reporter_error(result),
                TrialError::Bootstrap(BootstrapError::FrameCode)
            ));
            assert!(
                channels
                    .trial_status()
                    .wait(Instant::now() + Duration::from_millis(30))
                    .is_err(),
                "invalid code must not signal trial_status"
            );
            assert_eq!(
                channels.status().read::<STATUS_LEN>().unwrap(),
                [0u8; STATUS_LEN],
                "invalid code must not write a frame"
            );
        }
    }

    #[test]
    fn trial_reporter_write_failure_does_not_signal() {
        let fixture = reporter_fixture();
        let ReporterFixture {
            _root,
            channels,
            control,
            child,
        } = fixture;
        let TrialChild {
            status: _write_only,
            trial_status,
            ..
        } = child;
        let read_only = Section::from_owned(
            inherit(
                channels.status().handle().as_raw_handle(),
                Some(windows_sys::Win32::System::Memory::FILE_MAP_READ),
            )
            .unwrap(),
            SectionKind::Status,
        );
        let reporter =
            TrialReporter::new(read_only, trial_status, control.transaction, control.nonce);
        assert!(matches!(
            reporter_error(reporter.ready()),
            TrialError::Bootstrap(_)
        ));
        assert!(
            channels
                .trial_status()
                .wait(Instant::now() + Duration::from_millis(30))
                .is_err(),
            "failed frame write must not signal trial_status"
        );
        assert_eq!(
            channels.status().read::<STATUS_LEN>().unwrap(),
            [0u8; STATUS_LEN]
        );
    }

    #[test]
    fn commit_verified_after_receipt_and_valid_record_retains_gate() {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        let before = snapshot(fixture._root.path());
        fixture.signal_receipt();
        let target = fixture.target_path.clone();
        let deadline = Instant::now() + Duration::from_secs(4);
        let outcome = fixture.waiter_mut().poll_commit_observed(deadline, &target);
        let TrialCommitPoll::Verified(proof) = outcome else {
            panic!("expected verified commit proof, got {outcome:?}");
        };
        assert_eq!(proof.transaction(), fixture.control.transaction);
        assert_eq!(proof.old_image(), fixture.old);
        assert_eq!(proof.new_image(), fixture.new);
        assert!(
            gate_is_exclusive(&fixture.directory_path, &fixture.target_name),
            "proof must retain the exclusive gate reservation"
        );
        assert_eq!(snapshot(fixture._root.path()), before);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), NEW_BYTES);
        let again = fixture.waiter_mut().poll_commit_observed(deadline, &target);
        assert!(matches!(
            again,
            TrialCommitPoll::Invalid(TrialCommitInvalid::AlreadyVerified)
        ));
        drop(proof);
        wait_gate_shared(&fixture.directory_path, &fixture.target_name);
    }

    #[test]
    fn commit_receipt_priority_wins_over_simultaneous_helper_exit() {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        let (mut child, process) = spawn_wait_child(fixture._root.path(), 0, 0);
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(0));
        fixture.waiter_mut().helper_process = process;
        fixture.signal_receipt();
        let target = fixture.target_path.clone();
        let outcome = fixture
            .waiter_mut()
            .poll_commit_observed(Instant::now() + Duration::from_secs(2), &target);
        assert!(
            matches!(outcome, TrialCommitPoll::Verified(_)),
            "receipt at index 0 must win over simultaneous helper exit: {outcome:?}"
        );
    }

    #[test]
    fn commit_helper_exit_before_receipt_is_unconfirmed() {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        let (mut child, process) = spawn_wait_child(fixture._root.path(), 7, 120);
        fixture.waiter_mut().helper_process = process;
        let target = fixture.target_path.clone();
        let started = Instant::now();
        let outcome = fixture
            .waiter_mut()
            .poll_commit_observed(Instant::now() + Duration::from_secs(3), &target);
        assert!(
            matches!(
                outcome,
                TrialCommitPoll::Unconfirmed(TrialUnconfirmed::HelperExited(7))
            ),
            "{outcome:?}"
        );
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert_eq!(child.wait().unwrap().code(), Some(7));
        // A later receipt must not promote a terminal unconfirmed session.
        fixture.signal_receipt();
        let late = fixture
            .waiter_mut()
            .poll_commit_observed(Instant::now() + Duration::from_secs(1), &target);
        assert!(matches!(
            late,
            TrialCommitPoll::Unconfirmed(TrialUnconfirmed::HelperExited(7))
        ));
    }

    #[test]
    fn commit_deadline_and_late_receipt_are_refused() {
        // Waits until the deadline with a live helper and no receipt.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        let target = fixture.target_path.clone();
        let started = Instant::now();
        let outcome = fixture
            .waiter_mut()
            .poll_commit_observed(Instant::now() + Duration::from_millis(60), &target);
        assert!(
            matches!(
                outcome,
                TrialCommitPoll::Unconfirmed(TrialUnconfirmed::Deadline)
            ),
            "{outcome:?}"
        );
        assert!(started.elapsed() >= Duration::from_millis(40));
        fixture.signal_receipt();
        let late = fixture
            .waiter_mut()
            .poll_commit_observed(Instant::now() + Duration::from_secs(1), &target);
        assert!(matches!(
            late,
            TrialCommitPoll::Unconfirmed(TrialUnconfirmed::Deadline)
        ));

        // A receipt already signaled at/after the deadline is still refused.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        fixture.signal_receipt();
        let target = fixture.target_path.clone();
        let deadline = Instant::now();
        let outcome = fixture.waiter_mut().poll_commit_observed(deadline, &target);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Unconfirmed(TrialUnconfirmed::Deadline)
        ));
    }

    #[test]
    fn commit_invalid_record_missing_or_malformed() {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        let before = snapshot(fixture._root.path());
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::RecordMissing)
        ));
        assert_eq!(snapshot(fixture._root.path()), before);

        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fs::write(fixture.staging_path.join("committed.json"), b"{not json").unwrap();
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::RecordMalformed)
        ));

        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        let mut value = serde_json::to_value(fixture.valid_record()).unwrap();
        value["extra"] = 1.into();
        fs::write(
            fixture.staging_path.join("committed.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::RecordMalformed)
        ));

        // A torn commit intent alongside a committed record is ambiguous.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        fs::write(fixture.staging_path.join("commit.part"), b"torn").unwrap();
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::RecordMismatch)
        ));
    }

    #[test]
    fn commit_invalid_record_field_mismatches() {
        assert_eq!(
            invalid_record_case(|record| record.schema = 2),
            TrialCommitInvalid::RecordMismatch
        );
        assert_eq!(
            invalid_record_case(|record| record.transaction = [0x99; 16]),
            TrialCommitInvalid::RecordMismatch
        );
        assert_eq!(
            invalid_record_case(|record| record.old.digest[0] ^= 1),
            TrialCommitInvalid::RecordMismatch
        );
        assert_eq!(
            invalid_record_case(|record| record.new.digest[0] ^= 1),
            TrialCommitInvalid::RecordMismatch
        );
        assert_eq!(
            invalid_record_case(|record| record.parent.file[0] ^= 1),
            TrialCommitInvalid::RecordMismatch
        );
        assert_eq!(
            invalid_record_case(|record| record.directory.file[0] ^= 1),
            TrialCommitInvalid::RecordMismatch
        );
    }

    #[test]
    fn commit_invalid_recovery_identity_or_file() {
        assert_eq!(
            invalid_record_case(|record| record.recovery.digest[0] ^= 1),
            TrialCommitInvalid::RecoveryMismatch
        );
        assert_eq!(
            invalid_record_case(|record| record.recovery.id.file[0] ^= 1),
            TrialCommitInvalid::RecoveryMismatch
        );
        let fixture = TrialFixture::new();
        let old_id = fixture.old.id;
        let new_id = fixture.new.id;
        assert_eq!(
            invalid_record_case(move |record| record.recovery.id = old_id),
            TrialCommitInvalid::RecoveryMismatch
        );
        assert_eq!(
            invalid_record_case(move |record| record.recovery.id = new_id),
            TrialCommitInvalid::RecoveryMismatch
        );

        // Recovery bytes replaced after the record was written.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        fs::write(fixture.staging_path.join("recovery.exe"), b"MZ corrupt").unwrap();
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::RecoveryMismatch)
        ));

        // Recovery copy missing after the record was written.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        fs::remove_file(fixture.staging_path.join("recovery.exe")).unwrap();
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::RecoveryMismatch)
        ));
    }

    #[test]
    fn commit_invalid_when_target_or_self_image_changed_or_gate_lost() {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        fs::write(&fixture.target_path, b"MZ changed target").unwrap();
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::TargetChanged)
        ));

        // Same bytes under a new file identity also fails.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        let replacement = fixture.directory_path.join("replacement.tmp");
        fs::write(&replacement, NEW_BYTES).unwrap();
        fs::remove_file(&fixture.target_path).unwrap();
        fs::rename(&replacement, &fixture.target_path).unwrap();
        let outcome = poll_receipt(&mut fixture);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::TargetChanged)
        ));

        // The observed current executable path must still equal the control target.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        fixture.signal_receipt();
        let wrong_current = fixture.directory_path.join("other.exe");
        let outcome = fixture
            .waiter_mut()
            .poll_commit_observed(Instant::now() + Duration::from_secs(2), &wrong_current);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::TargetChanged)
        ));

        // A gate that no longer matches the target directory fails closed.
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        let foreign_root = user_tmpdir("harbor trial foreign commit gate ");
        let foreign_directory = Directory::open(foreign_root.path()).unwrap();
        let foreign_gate = Gate::new(&foreign_directory, &fixture.target_name);
        let foreign = foreign_gate
            .upgrade(foreign_gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap();
        let target = fixture.target_path.clone();
        fixture.signal_receipt();
        let waiter = fixture.waiter_mut();
        waiter.gate = Some(foreign);
        let outcome = waiter.poll_commit_observed(Instant::now() + Duration::from_secs(2), &target);
        assert!(matches!(
            outcome,
            TrialCommitPoll::Invalid(TrialCommitInvalid::GateLost)
        ));
    }

    #[test]
    fn trial_commit_timeout_constant_is_sixty_seconds() {
        assert_eq!(TRIAL_COMMIT_TIMEOUT, Duration::from_secs(60));
        for code in [
            TRIAL_REJECT_INSTANCE_OCCUPIED,
            TRIAL_REJECT_CONFIG_REJECTED,
            TRIAL_REJECT_GRAPHICS_UNAVAILABLE,
            TRIAL_FAIL_DEVICE_LOST,
            TRIAL_FAIL_UNCAPTURED_ERROR,
            TRIAL_FAIL_DEADLINE,
        ] {
            assert_ne!(code, 0);
        }
    }

    #[test]
    fn trial_control_reports_ready_once_and_suppresses_later_status() {
        let fixture = reporter_fixture();
        let ReporterFixture {
            _root,
            channels,
            control,
            child,
        } = fixture;
        let TrialChild {
            status,
            trial_status,
            ..
        } = child;
        let reporter = TrialReporter::new(status, trial_status, control.transaction, control.nonce);
        let facade = super::super::TrialControl::fixture_reporter(reporter);

        assert!(facade.report_ready());
        assert!(!facade.report_ready());
        facade.fail_device_lost();
        facade.fail_uncaptured_error();
        facade.fail_deadline();
        facade.reject_config_rejected();
        facade.reject_instance_occupied();
        facade.reject_graphics_unavailable();

        channels
            .trial_status()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        let bytes = channels.status().read::<STATUS_LEN>().unwrap();
        let expected = StatusFrame {
            role: Role::Trial,
            kind: Kind::TrialReady,
            code: 0,
            transaction: control.transaction,
            nonce: control.nonce,
            sequence: 1,
        };
        assert_eq!(StatusFrame::decode(&bytes).unwrap(), expected);
        assert_eq!(bytes, expected.encode().unwrap());
    }

    #[test]
    fn trial_control_rejects_once_and_suppresses_ready_and_failure() {
        let fixture = reporter_fixture();
        let ReporterFixture {
            _root,
            channels,
            control,
            child,
        } = fixture;
        let TrialChild {
            status,
            trial_status,
            ..
        } = child;
        let reporter = TrialReporter::new(status, trial_status, control.transaction, control.nonce);
        let facade = super::super::TrialControl::fixture_reporter(reporter);

        facade.reject_instance_occupied();
        facade.reject_instance_occupied();
        facade.reject_graphics_unavailable();
        assert!(!facade.report_ready());
        facade.fail_deadline();

        varwait(&channels);
        let bytes = channels.status().read::<STATUS_LEN>().unwrap();
        let expected = StatusFrame {
            role: Role::Trial,
            kind: Kind::TrialRejected,
            code: TRIAL_REJECT_INSTANCE_OCCUPIED,
            transaction: control.transaction,
            nonce: control.nonce,
            sequence: 1,
        };
        assert_eq!(StatusFrame::decode(&bytes).unwrap(), expected);
        assert_eq!(bytes, expected.encode().unwrap());
    }

    fn varwait(channels: &TrialChannels) {
        channels
            .trial_status()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
    }

    #[test]
    fn try_poll_commit_is_pending_until_receipt_then_verified() {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        fixture.write_record(&fixture.valid_record());
        let target = fixture.target_path.clone();
        let deadline = Instant::now() + Duration::from_secs(4);

        assert!(
            fixture
                .waiter_mut()
                .try_poll_commit_observed(deadline, &target)
                .is_none()
        );
        fixture.signal_receipt();
        let outcome = fixture
            .waiter_mut()
            .try_poll_commit_observed(deadline, &target);
        assert!(matches!(outcome, Some(TrialCommitPoll::Verified(_))));
    }

    #[test]
    fn try_poll_commit_reports_deadline_without_blocking() {
        let mut fixture = TrialFixture::new();
        fixture.admit_ready();
        let target = fixture.target_path.clone();
        let outcome = fixture
            .waiter_mut()
            .try_poll_commit_observed(Instant::now(), &target);
        assert!(matches!(
            outcome,
            Some(TrialCommitPoll::Unconfirmed(TrialUnconfirmed::Deadline))
        ));
    }
}
