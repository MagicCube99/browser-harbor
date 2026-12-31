//! Dormant helper-side admission, retained authorization and old-process exit wait for the
//! application self-update.
//!
//! Production callers supply only argv handle locators to `bootstrap::admit_helper` and an
//! `AppUpdater` carrying caller-injected verification keys and the already initialized
//! current-user state store. Every authority-bearing value (role, transaction, nonce, target
//! image identities, feed bytes) comes from the inherited sections/events. This slice validates
//! the helper's own copy and staging path, the target directory/file, the process identity and
//! the inherited exclusive gate, reauthenticates and evaluates the retained signed feed without
//! advancing the watermark, binds the candidate to the staged file identity, publishes the
//! canonical boot reply, then performs the bounded wait for the old process to freeze writes
//! and exit cleanly. It deliberately does not prepare a transaction, replace files, launch a
//! trial or commit anything.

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
        ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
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
        self, BootstrapError, Control, FEED_LEN, HelperChild, Kind, ProcessHandle, Role, Section,
        SignalEvent, StatusFrame, WaitEvent,
    },
    gate::{ChildHandle, Exclusive, Gate},
    image::{self, Directory, Image},
    peer::Child,
    transaction::{CommitBoundary, Controlled, Outcome, Transaction, TrialLife, TrialReport},
};
use crate::{
    infra::windows::version_info::executable_product_version,
    services::app_update::{
        AppUpdateError, AppUpdater, protocol::StableVersion, protocol::VerifiedCandidate,
    },
};

/// Upper bound for waiting on the old process to freeze writes and exit. Finite for every
/// wait call; never the `INFINITE` sentinel and never extended by retries.
const OLD_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound for the trial boot/ready wait. Finite for every wait call; never extended by
/// retries and never past this monotonic deadline.
const TRIAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Upper bound for waiting on the committed trial to close after the commit receipt. Finite;
/// the helper never terminates the trial and never waits past this deadline.
const NORMAL_LAUNCH_WAIT: Duration = Duration::from_secs(10);

/// Poll interval while waiting for the committed trial to exit.
const NORMAL_LAUNCH_POLL: Duration = Duration::from_millis(25);

/// Upper bound for observing that the update gate is actually free after the committed trial
/// exited and the helper dropped its exclusive reservation. The OS may signal process exit
/// slightly before the exited process's shared handle reservation is released.
const GATE_RELEASE_WAIT: Duration = Duration::from_secs(1);

/// Small deterministic nonzero BootRejected codes. They identify only the failing class and
/// never carry feed, signature, key or state contents.
const REJECT_ADMISSION: u8 = 1;
const REJECT_INSTALLED_VERSION: u8 = 2;
const REJECT_AUTHORIZATION: u8 = 3;
const REJECT_CANDIDATE: u8 = 4;
const REJECT_STAGED: u8 = 5;

#[derive(Debug, Error)]
pub(super) enum HelperError {
    #[error(transparent)]
    Bootstrap(#[from] BootstrapError),
    #[error(transparent)]
    Windows(#[from] WinUpdateError),
    #[error("helper control role is not Helper")]
    ControlRole,
    #[error("helper control transaction identifier is all zero")]
    ZeroTransaction,
    #[error("helper control nonce is all zero")]
    ZeroNonce,
    #[error("helper target path is not a normalized absolute executable path: {path}")]
    TargetPath { path: PathBuf },
    #[error("helper feed length is out of range: {len}")]
    FeedLength { len: usize },
    #[error("helper feed section has nonzero padding after byte {len}")]
    FeedPadding { len: usize },
    #[error("helper executable path does not match the derived staging copy: {path}")]
    HelperPath { path: PathBuf },
    #[error("helper image length {observed} does not match the old image length {expected}")]
    HelperImageLength { observed: u64, expected: u64 },
    #[error("helper image digest does not match the old image")]
    HelperImageDigest,
    #[error("helper image file identity is not a distinct file on the old image volume")]
    HelperImageId,
    #[error("target image does not match the old image")]
    TargetImage,
    #[error("helper parent process id {parent} does not match the old process id {old}")]
    ParentPid { parent: u32, old: u32 },
    #[error("observed old process id {observed} does not match the process handle id {handle}")]
    OldPid { observed: u32, handle: u32 },
    #[error("old process is not running")]
    OldProcessExited,
    #[error("old process image path does not match the target: {path}")]
    OldImagePath { path: PathBuf },
    #[error("helper parent process id could not be determined")]
    ParentProcess,
    #[error("old process exit wait timed out")]
    OldExitTimeout,
    #[error("old process exited with nonzero code {code}")]
    OldExit { code: u32 },
    #[error("old process exited without signaling that writes were frozen")]
    OldNotFrozen,
    #[error("old process aborted the update or left abort signaled")]
    OldAborted,
    #[error("old process wait returned unexpected result {result}")]
    WaitResult { result: u32 },
    #[error("helper installed version is unverifiable at {path}")]
    InstalledVersion {
        path: PathBuf,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("helper retained signed feed or update state was rejected")]
    Authorization(#[from] AppUpdateError),
    #[error("helper candidate asset name is not canonical or safe")]
    CandidateName,
    #[error("helper candidate identity does not match the control new image")]
    CandidateControl,
    #[error("helper staged candidate path is invalid")]
    StagedPath,
    #[error("helper staged candidate file could not be verified")]
    StagedFile(#[source] WinUpdateError),
    #[error("helper staged candidate file identity does not match the control new image")]
    StagedImage,
    #[error("helper old-exit confirmation does not match the control transaction or old image")]
    OldExitMismatch,
}

/// Small deterministic nonzero reject code for a failure after bootstrap admission.
fn boot_reject_code(error: &HelperError) -> u8 {
    match error {
        HelperError::InstalledVersion { .. } => REJECT_INSTALLED_VERSION,
        HelperError::Authorization(_) => REJECT_AUTHORIZATION,
        HelperError::CandidateName | HelperError::CandidateControl => REJECT_CANDIDATE,
        HelperError::StagedPath | HelperError::StagedFile(_) | HelperError::StagedImage => {
            REJECT_STAGED
        }
        _ => REJECT_ADMISSION,
    }
}

/// Validated target/staging layout derived solely from the control target path.
#[derive(Debug)]
struct LayoutPaths {
    target: PathBuf,
    target_name: String,
    parent: PathBuf,
    staging: PathBuf,
    helper: PathBuf,
}

/// OS observations about the inherited old-process handle and the current helper process.
/// Production fills this from the real handle and Toolhelp snapshot; the admission split also
/// accepts explicit values so mismatches can be tested without spawning a real helper image.
#[derive(Debug)]
struct ProcessObservation {
    old_pid: u32,
    parent_pid: u32,
    old_alive: bool,
    old_image_path: PathBuf,
}

/// Admitted helper context, retaining all pinned directories, the adopted exclusive gate and
/// the inherited process/event handles needed by the next prepare phase.
pub(super) struct AdmittedHelper {
    control: Control,
    feed: Vec<u8>,
    layout: LayoutPaths,
    target_directory: Directory,
    staging_directory: Directory,
    gate: Exclusive,
    old_process: ProcessHandle,
    old_frozen: WaitEvent,
    old_abort: WaitEvent,
    helper_image: Image,
    target_image: Image,
    reply: Section,
    helper_ready: SignalEvent,
    feed_section: Section,
}

/// Local admission result before the boot reply channel is reattached.
struct LocalHelper {
    control: Control,
    feed: Vec<u8>,
    layout: LayoutPaths,
    target_directory: Directory,
    staging_directory: Directory,
    gate: Exclusive,
    old_process: ProcessHandle,
    old_frozen: WaitEvent,
    old_abort: WaitEvent,
    helper_image: Image,
    target_image: Image,
    feed_section: Section,
}

impl LocalHelper {
    fn into_admitted(self, reply: Section, helper_ready: SignalEvent) -> AdmittedHelper {
        AdmittedHelper {
            control: self.control,
            feed: self.feed,
            layout: self.layout,
            target_directory: self.target_directory,
            staging_directory: self.staging_directory,
            gate: self.gate,
            old_process: self.old_process,
            old_frozen: self.old_frozen,
            old_abort: self.old_abort,
            helper_image: self.helper_image,
            target_image: self.target_image,
            reply,
            helper_ready,
            feed_section: self.feed_section,
        }
    }
}

/// Inherited reply/status frame sender. Both `accept` and `reject` consume the sender, so the
/// frame is always fully written before `helper_ready` is signaled and that event can be
/// signaled at most once.
struct BootReply {
    reply: Section,
    helper_ready: SignalEvent,
    transaction: [u8; 16],
    nonce: [u8; 16],
}

impl BootReply {
    fn new(
        reply: Section,
        helper_ready: SignalEvent,
        transaction: [u8; 16],
        nonce: [u8; 16],
    ) -> Self {
        Self {
            reply,
            helper_ready,
            transaction,
            nonce,
        }
    }

    fn publish(&mut self, kind: Kind, code: u8) -> Result<(), HelperError> {
        let frame = StatusFrame {
            role: Role::Helper,
            kind,
            code,
            transaction: self.transaction,
            nonce: self.nonce,
            sequence: 1,
        };
        let bytes = frame.encode()?;
        // Complete the frame write before making readiness observable to the old process.
        self.reply.write(&bytes)?;
        self.helper_ready.signal()?;
        Ok(())
    }

    fn accept(mut self) -> Result<(Section, SignalEvent), HelperError> {
        self.publish(Kind::BootAccepted, 0)?;
        Ok((self.reply, self.helper_ready))
    }

    fn reject(mut self, code: u8) -> Result<(), HelperError> {
        self.publish(Kind::BootRejected, code)
    }
}

/// Owned inputs handed from an authorized helper into the transaction run. Taking ownership
/// avoids a self-referential transaction and leaves exactly one owner of the exclusive gate.
struct HelperTransactionInputs {
    control: Control,
    feed: Vec<u8>,
    target_directory: Directory,
    staging_directory: Directory,
    gate: Exclusive,
    target_name: String,
    candidate: VerifiedCandidate,
    installed: StableVersion,
    old_exit: OldExitConfirmed,
}

/// Safe local classification of why a helper run stopped before commit. Small fixed values
/// only; never feed bytes, signatures, keys or raw paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HelperStopReason {
    Authorization,
    OldExitNotAuthorized,
    ReplacementOldIntact,
    ReplacementMissing,
    ReplacementPartial,
    ReplacementUncertain,
    ReplacementFailed,
    TrialLaunchFailed,
    TrialStatusFailed,
    TrialRejected(u8),
    TrialFailed(u8),
    TrialExitedEarly(u32),
    TrialInvalidStatus,
    TrialTimeout,
    TrialExitedBeforeCommit(u32),
    CommitAuthorization,
    CommitRefused,
    CommitAmbiguous,
    CommitRecordUnverified,
    RollbackFailed(i32),
    RollbackUncertain,
}

/// Best-effort normal-startup result after a durable commit. It never changes commit state and
/// never justifies terminating or rolling back anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NormalLaunch {
    /// The trial exited cleanly, the update gate was released and the verified target was
    /// launched once as a normal application.
    Launched,
    /// The trial did not exit within the bounded wait after commit; nothing was launched.
    TrialStillRunning,
    /// The trial exited with a nonzero code after commit; nothing was launched.
    TrialExited(u32),
    /// The trial exited cleanly but the update gate was still busy; nothing was launched.
    GateBusy,
    /// The trial exited cleanly but the normal launch failed (or no trial was tracked).
    Failed,
}

/// Result of the helper prepare -> replace -> trial -> commit/rollback run.
#[derive(Debug)]
pub(super) enum HelperRunOutcome {
    /// `committed.json` is durable and verified. Normal startup was attempted best-effort only
    /// after the trial exited cleanly and the exclusive gate was released.
    Committed {
        receipt: bool,
        normal_launch: NormalLaunch,
    },
    /// No commit record; the original old image is in place (unchanged or safely restored).
    Restored {
        reason: HelperStopReason,
        changed: bool,
    },
    /// No commit record; the known new image and pending journal/recovery were left for
    /// next-start recovery because a launched trial may still be running.
    RetainedPending {
        reason: HelperStopReason,
        trial: Option<Child>,
    },
    /// State could not be safely rolled back or classified; all known files were preserved.
    Uncertain {
        reason: HelperStopReason,
        trial: Option<Child>,
    },
}

/// Retained context after BootAccepted and a confirmed clean old-process exit. It carries the
/// verified candidate and the staged-file binding for the future prepare/replace phase; it
/// performs no replacement and grants no commit authority.
pub(super) struct AuthorizedHelper {
    admitted: AdmittedHelper,
    candidate: VerifiedCandidate,
    installed: StableVersion,
    old_exit: OldExitConfirmed,
}

impl AuthorizedHelper {
    pub(super) fn admitted(&self) -> &AdmittedHelper {
        &self.admitted
    }

    pub(super) fn candidate(&self) -> &VerifiedCandidate {
        &self.candidate
    }

    pub(super) fn installed(&self) -> StableVersion {
        self.installed
    }

    pub(super) fn old_exit(&self) -> OldExitConfirmed {
        self.old_exit
    }

    fn into_transaction_inputs(self) -> Result<HelperTransactionInputs, HelperError> {
        let AuthorizedHelper {
            admitted,
            candidate,
            installed,
            old_exit,
        } = self;
        let AdmittedHelper {
            control,
            feed,
            layout,
            target_directory,
            staging_directory,
            gate,
            helper_image: _,
            target_image: _,
            old_process: _,
            old_frozen: _,
            old_abort: _,
            reply: _,
            helper_ready: _,
            feed_section: _,
        } = admitted;
        if layout.parent.as_path() != target_directory.path()
            || layout.staging.as_path() != staging_directory.path()
            || layout.target.as_path() != target_directory.path().join(&layout.target_name)
        {
            return Err(HelperError::TargetPath {
                path: layout.target,
            });
        }
        Ok(HelperTransactionInputs {
            control,
            feed,
            target_directory,
            staging_directory,
            gate,
            target_name: layout.target_name,
            candidate,
            installed,
            old_exit,
        })
    }
}

/// Production helper transaction run. The old process has already exited cleanly and frozen
/// writes, the exclusive gate is held, and authorization/staging were verified at admission.
/// This prepares the recovery copy and journal, reauthenticates the retained feed under the
/// state lock through replacement, launches the new image as a read-only trial from the
/// original path, waits for its bounded status, commits only while the trial is ready and
/// alive inside the deadline, and otherwise either safely restores the known new image after
/// the trial exited or retains pending state. It never kills a process or bypasses a commit
/// boundary. After a durable commit the helper may launch the normal target once the trial
/// has exited and the update gate is released. The trial itself never transitions to the
/// normal application.
pub(super) fn run_authorized_helper(
    authorized: AuthorizedHelper,
    updater: &AppUpdater,
) -> Result<HelperRunOutcome, HelperError> {
    run_authorized_helper_with(authorized, updater, TRIAL_TIMEOUT, || {})
}

/// Internal entry with an explicit finite trial budget and a post-ready hook used by tests to
/// mutate external state between trial readiness and the commit recheck. Production calls the
/// wrapper above with the 60-second constant and a no-op hook.
fn run_authorized_helper_with<F: FnOnce()>(
    authorized: AuthorizedHelper,
    updater: &AppUpdater,
    trial_timeout: Duration,
    after_ready: F,
) -> Result<HelperRunOutcome, HelperError> {
    run_authorized_helper_full(
        authorized,
        updater,
        trial_timeout,
        after_ready,
        NORMAL_LAUNCH_WAIT,
        super::peer::spawn_normal_target,
    )
}

/// Full helper run with an explicit normal-launch wait budget and launcher, so tests can
/// observe the post-commit launch without replacing a real product executable. Production
/// supplies [`NORMAL_LAUNCH_WAIT`] and the direct no-handle Win32 launcher.
fn run_authorized_helper_full<F, L>(
    authorized: AuthorizedHelper,
    updater: &AppUpdater,
    trial_timeout: Duration,
    after_ready: F,
    normal_wait: Duration,
    launch_normal: L,
) -> Result<HelperRunOutcome, HelperError>
where
    F: FnOnce(),
    L: FnOnce(&Path, &Path) -> Result<(), WinUpdateError>,
{
    let HelperTransactionInputs {
        control,
        feed,
        target_directory,
        staging_directory,
        gate,
        target_name,
        candidate,
        installed,
        old_exit,
    } = authorized.into_transaction_inputs()?;
    let normal_target = target_directory.path().join(&target_name);
    let normal_directory = target_directory.path().to_path_buf();
    if old_exit.transaction() != control.transaction || old_exit.old() != control.old {
        return Err(HelperError::OldExitMismatch);
    }
    let canonical = canonical_asset_name(candidate.version())?;
    if candidate.asset_name() != canonical {
        return Err(HelperError::CandidateName);
    }
    gate.recheck(&target_directory, &target_name)?;
    let tx = Transaction::prepare(
        &target_directory,
        &staging_directory,
        &target_name,
        &canonical,
        control.transaction,
        control.old,
        control.new,
    )?;
    let mut controlled = tx.control(gate)?;
    let staged = staging_directory.path().join(&canonical);
    let replacement =
        controlled.replace_confirmed::<HelperError>(control.transaction, control.old, |tx| {
            if staged.as_os_str() != tx.candidate_path().as_os_str() {
                return Err(HelperError::Windows(WinUpdateError::unsafe_path(
                    tx.candidate_path(),
                )));
            }
            // Re-open the original and verify it is still the old image before using the
            // installed version admitted by the helper. No second PE version read is needed
            // while identity still equals old; a changed target fails closed here.
            let mut pinned = image::open(tx.target_path(), FILE_SHARE_READ, false)
                .map_err(HelperError::Windows)?;
            if image::identify(&mut pinned, tx.target_path()).map_err(HelperError::Windows)?
                != tx.old_image()
            {
                return Err(HelperError::Windows(WinUpdateError::unsafe_path(
                    tx.target_path(),
                )));
            }
            updater
                .with_post_exit_authorization(&feed, installed, |fresh| {
                    if !candidate.same_authorized_release(fresh)
                        || fresh.asset_name() != candidate.asset_name()
                        || fresh.size() != control.new.len
                        || *fresh.sha256() != control.new.digest
                    {
                        return Err(HelperError::Authorization(
                            AppUpdateError::AuthorizationChanged,
                        ));
                    }
                    drop(pinned);
                    tx.replace_authorized(fresh.asset_name(), fresh.size(), *fresh.sha256())
                        .map_err(HelperError::Windows)
                })
                .map_err(HelperError::Authorization)?
        })?;
    let replacement = match replacement {
        Ok(outcome) => outcome,
        Err(HelperError::Authorization(_)) => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::Authorization,
            ));
        }
        Err(_) => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::ReplacementFailed,
            ));
        }
    };
    match replacement {
        Outcome::NewInPlace(None) => {}
        Outcome::OldIntact(_) => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::ReplacementOldIntact,
            ));
        }
        Outcome::Missing(_) => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::ReplacementMissing,
            ));
        }
        Outcome::NewInPlace(Some(_)) => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::ReplacementPartial,
            ));
        }
        Outcome::NotAuthorized => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::OldExitNotAuthorized,
            ));
        }
        _ => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::ReplacementUncertain,
            ));
        }
    }
    if controlled.launch_trial(trial_timeout).is_err() {
        return Ok(rollback_outcome(
            &mut controlled,
            HelperStopReason::TrialLaunchFailed,
        ));
    }
    let report = match controlled.wait_trial() {
        Ok(report) => report,
        Err(_) => {
            return Ok(fail_launched(
                &mut controlled,
                HelperStopReason::TrialStatusFailed,
            ));
        }
    };
    match report {
        TrialReport::Ready => {}
        TrialReport::Exited(code) => {
            return Ok(rollback_outcome(
                &mut controlled,
                HelperStopReason::TrialExitedEarly(code),
            ));
        }
        TrialReport::Timeout => {
            return Ok(match controlled.trial_life() {
                Ok(TrialLife::Exited(_)) => {
                    rollback_outcome(&mut controlled, HelperStopReason::TrialTimeout)
                }
                Ok(TrialLife::Alive) => HelperRunOutcome::RetainedPending {
                    reason: HelperStopReason::TrialTimeout,
                    trial: controlled.take_trial_process(),
                },
                Ok(TrialLife::NotLaunched) => {
                    rollback_outcome(&mut controlled, HelperStopReason::TrialTimeout)
                }
                Err(_) => HelperRunOutcome::Uncertain {
                    reason: HelperStopReason::TrialTimeout,
                    trial: controlled.take_trial_process(),
                },
            });
        }
        TrialReport::Rejected(code) => {
            return Ok(finish_non_ready_trial(
                &mut controlled,
                HelperStopReason::TrialRejected(code),
            ));
        }
        TrialReport::Failed(code) => {
            return Ok(finish_non_ready_trial(
                &mut controlled,
                HelperStopReason::TrialFailed(code),
            ));
        }
        TrialReport::Invalid => {
            return Ok(finish_non_ready_trial(
                &mut controlled,
                HelperStopReason::TrialInvalidStatus,
            ));
        }
    }
    after_ready();
    if let Ok(TrialLife::Exited(code)) = controlled.trial_life() {
        return Ok(rollback_outcome(
            &mut controlled,
            HelperStopReason::TrialExitedBeforeCommit(code),
        ));
    }
    let commit_result: Result<(), HelperError> =
        match updater.with_post_exit_authorization(&feed, installed, |fresh| {
            if !candidate.same_authorized_release(fresh)
                || fresh.asset_name() != candidate.asset_name()
                || fresh.size() != control.new.len
                || *fresh.sha256() != control.new.digest
            {
                return Err(HelperError::Authorization(
                    AppUpdateError::AuthorizationChanged,
                ));
            }
            controlled.record_commit().map_err(HelperError::Windows)
        }) {
            Ok(result) => result,
            Err(error) => Err(HelperError::Authorization(error)),
        };
    match commit_result {
        Ok(()) => {
            let receipt = controlled.acknowledge_trial().is_ok();
            let trial = controlled.take_trial_process();
            let had_trial = trial.is_some();
            // Without a receipt the trial cannot proceed to exit until this helper exits, so
            // do not hold it open for the bounded wait; it will observe the durable record or
            // time out on its own.
            let exit = if receipt {
                match trial.as_ref() {
                    Some(trial) => wait_committed_trial_exit(trial, normal_wait),
                    None => Ok(None),
                }
            } else {
                Ok(None)
            };
            drop(trial);
            // Release the helper's exclusive update gate before any normal startup attempt so
            // the launched application never observes a busy gate. The trial's own inherited
            // gate copy is released only when the trial process exits.
            drop(controlled);
            let normal_launch = match exit {
                Ok(Some(0)) => {
                    if wait_gate_released(&target_directory, &target_name, GATE_RELEASE_WAIT) {
                        match launch_normal(&normal_target, &normal_directory) {
                            Ok(()) => NormalLaunch::Launched,
                            Err(_) => NormalLaunch::Failed,
                        }
                    } else {
                        NormalLaunch::GateBusy
                    }
                }
                Ok(Some(code)) => NormalLaunch::TrialExited(code),
                Ok(None) if had_trial => NormalLaunch::TrialStillRunning,
                Ok(None) | Err(()) => NormalLaunch::Failed,
            };
            Ok(HelperRunOutcome::Committed {
                receipt,
                normal_launch,
            })
        }
        Err(error) => {
            let reason = match error {
                HelperError::Authorization(_) => HelperStopReason::CommitAuthorization,
                _ => HelperStopReason::CommitRefused,
            };
            match controlled.commit_boundary() {
                Ok(CommitBoundary::Committed) => {
                    let trial = controlled.take_trial_process();
                    Ok(HelperRunOutcome::Uncertain {
                        reason: HelperStopReason::CommitRecordUnverified,
                        trial,
                    })
                }
                Ok(CommitBoundary::Intent) => {
                    let trial = controlled.take_trial_process();
                    Ok(HelperRunOutcome::Uncertain {
                        reason: HelperStopReason::CommitAmbiguous,
                        trial,
                    })
                }
                Ok(CommitBoundary::None) => Ok(fail_launched(&mut controlled, reason)),
                Err(_) => {
                    let trial = controlled.take_trial_process();
                    Ok(HelperRunOutcome::Uncertain { reason, trial })
                }
            }
        }
    }
}

/// Poll a committed trial process for up to `limit` for a clean exit. Returns `Ok(Some(code))`
/// once the narrowed wait handle signals, `Ok(None)` when the trial is still running at the
/// deadline, or `Err(())` when the process wait itself fails. The trial is never signaled,
/// terminated or modified.
fn wait_committed_trial_exit(trial: &Child, limit: Duration) -> Result<Option<u32>, ()> {
    let deadline = Instant::now().checked_add(limit).ok_or(())?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match trial
            .wait(remaining.min(NORMAL_LAUNCH_POLL))
            .map_err(|_| ())?
        {
            Some(code) => return Ok(Some(code)),
            None if Instant::now() >= deadline => return Ok(None),
            None => {}
        }
    }
}

/// Bounded check that the update gate can be acquired shared, proving the helper's exclusive
/// reservation and the exited trial's inherited reservation are gone. The probe reservation is
/// released immediately; the helper never retains a gate handle across the normal launch.
fn wait_gate_released(directory: &Directory, target_name: &str, limit: Duration) -> bool {
    let Some(deadline) = Instant::now().checked_add(limit) else {
        return false;
    };
    let gate = Gate::new(directory, target_name);
    loop {
        match gate.shared() {
            Ok(Some(shared)) => {
                drop(shared);
                return true;
            }
            Ok(None) => {}
            Err(_) => return false,
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(NORMAL_LAUNCH_POLL);
    }
}

fn finish_non_ready_trial(
    controlled: &mut Controlled<'_, '_>,
    reason: HelperStopReason,
) -> HelperRunOutcome {
    match controlled.wait_trial_exit() {
        Ok(Some(_)) => rollback_outcome(controlled, reason),
        Ok(None) => HelperRunOutcome::RetainedPending {
            reason,
            trial: controlled.take_trial_process(),
        },
        Err(_) => fail_launched(controlled, reason),
    }
}

fn fail_launched(
    controlled: &mut Controlled<'_, '_>,
    reason: HelperStopReason,
) -> HelperRunOutcome {
    match controlled.trial_life() {
        Ok(TrialLife::Exited(code)) => {
            let reason = match reason {
                HelperStopReason::CommitRefused
                | HelperStopReason::CommitAuthorization
                | HelperStopReason::TrialStatusFailed => {
                    HelperStopReason::TrialExitedBeforeCommit(code)
                }
                other => other,
            };
            rollback_outcome(controlled, reason)
        }
        Ok(TrialLife::Alive) => HelperRunOutcome::RetainedPending {
            reason,
            trial: controlled.take_trial_process(),
        },
        Ok(TrialLife::NotLaunched) => rollback_outcome(controlled, reason),
        Err(_) => HelperRunOutcome::Uncertain {
            reason,
            trial: controlled.take_trial_process(),
        },
    }
}

fn rollback_outcome(
    controlled: &mut Controlled<'_, '_>,
    reason: HelperStopReason,
) -> HelperRunOutcome {
    match controlled.restore_uncommitted() {
        Ok(Outcome::Restored) => HelperRunOutcome::Restored {
            reason,
            changed: true,
        },
        Ok(Outcome::OldIntact(_)) => HelperRunOutcome::Restored {
            reason,
            changed: false,
        },
        Ok(Outcome::RestoreFailed(code)) => HelperRunOutcome::Uncertain {
            reason: HelperStopReason::RollbackFailed(code),
            trial: controlled.take_trial_process(),
        },
        Ok(Outcome::TrialExitUnproven) => HelperRunOutcome::RetainedPending {
            reason,
            trial: controlled.take_trial_process(),
        },
        Ok(_) => HelperRunOutcome::Uncertain {
            reason: HelperStopReason::RollbackUncertain,
            trial: controlled.take_trial_process(),
        },
        Err(_) => HelperRunOutcome::Uncertain {
            reason: HelperStopReason::RollbackUncertain,
            trial: controlled.take_trial_process(),
        },
    }
}

/// Small proof returned after the old process exited cleanly, froze writes and left the target
/// and gate unchanged. It authorizes only the next prepare phase; it performs no replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(super) struct OldExitConfirmed {
    transaction: [u8; 16],
    old: Image,
}

impl OldExitConfirmed {
    pub(super) fn transaction(&self) -> [u8; 16] {
        self.transaction
    }

    pub(super) fn old(&self) -> Image {
        self.old
    }
}

impl AdmittedHelper {
    pub(super) fn control(&self) -> &Control {
        &self.control
    }

    pub(super) fn feed(&self) -> &[u8] {
        &self.feed
    }

    pub(super) fn transaction(&self) -> [u8; 16] {
        self.control.transaction
    }

    pub(super) fn nonce(&self) -> [u8; 16] {
        self.control.nonce
    }

    pub(super) fn helper_image(&self) -> Image {
        self.helper_image
    }

    pub(super) fn target_image(&self) -> Image {
        self.target_image
    }

    pub(super) fn target_directory(&self) -> &Directory {
        &self.target_directory
    }

    pub(super) fn staging_directory(&self) -> &Directory {
        &self.staging_directory
    }

    pub(super) fn target_path(&self) -> &Path {
        &self.layout.target
    }

    pub(super) fn target_name(&self) -> &str {
        &self.layout.target_name
    }

    pub(super) fn gate(&self) -> &Exclusive {
        &self.gate
    }

    pub(super) fn old_process(&self) -> &ProcessHandle {
        &self.old_process
    }

    pub(super) fn old_frozen(&self) -> &WaitEvent {
        &self.old_frozen
    }

    pub(super) fn old_abort(&self) -> &WaitEvent {
        &self.old_abort
    }

    pub(super) fn reply(&self) -> &Section {
        &self.reply
    }

    pub(super) fn helper_ready(&self) -> &SignalEvent {
        &self.helper_ready
    }

    pub(super) fn feed_section(&self) -> &Section {
        &self.feed_section
    }

    /// Wait up to the production 30-second bound for the old process to freeze writes and exit
    /// cleanly, rechecking the gate and target image before authorizing the next phase.
    pub(super) fn wait_old_exit(&self) -> Result<OldExitConfirmed, HelperError> {
        self.wait_old_exit_with(OLD_EXIT_TIMEOUT)
    }

    fn wait_old_exit_with(&self, timeout: Duration) -> Result<OldExitConfirmed, HelperError> {
        let user = User::for_update()?;
        wait_for_old_exit(
            &self.old_process,
            &self.old_frozen,
            &self.old_abort,
            &self.target_directory,
            &self.layout.target_name,
            &self.layout.target,
            self.control.old,
            &self.gate,
            &user,
            timeout,
        )?;
        Ok(OldExitConfirmed {
            transaction: self.control.transaction,
            old: self.control.old,
        })
    }
}

/// Production helper entry point: admit the exact bootstrap locator list, observe the real
/// current executable path, parent pid and old-process handle properties, then run the
/// validation split. Only argv locators are accepted; environment and extra arguments are
/// never consulted.
pub(super) fn admit_helper_bootstrap<I>(args: I) -> Result<AdmittedHelper, HelperError>
where
    I: IntoIterator<Item = OsString>,
{
    let child = bootstrap::admit_helper(args)?;
    let user = User::for_update()?;
    let current_exe = std::env::current_exe().map_err(|source| {
        WinUpdateError::win32_source("current_exe for helper admission", source)
    })?;
    let observation = observe_process(&child.old_process)?;
    admit_observed(child, &user, &current_exe, &observation)
}

/// Production helper session: parse locators, admit local identity, verify retained
/// authorization and the staged candidate, publish the canonical boot reply, then wait up to
/// 30 seconds for the old process to freeze writes and exit cleanly. Failures before bootstrap
/// admission return without touching unknown handles. Any failure after bootstrap admission
/// attempts to publish a deterministic `BootRejected` frame and signal `helper_ready` once
/// before returning the typed error. `updater` carries caller-injected verification keys and
/// the already initialized current-user state store; no key or feed source is read from the
/// environment or arguments. No replacement or commit is performed.
pub(super) fn run_helper_bootstrap<I>(
    args: I,
    updater: &AppUpdater,
) -> Result<AuthorizedHelper, HelperError>
where
    I: IntoIterator<Item = OsString>,
{
    // Failures here occur before the reply channel is admitted; they simply exit.
    let child = bootstrap::admit_helper(args)?;
    let HelperChild {
        control,
        feed,
        reply,
        helper_ready,
        old_frozen,
        old_abort,
        old_process,
        gate,
    } = child;
    let boot = BootReply::new(reply, helper_ready, control.transaction, control.nonce);
    let outcome: Result<(LocalHelper, VerifiedCandidate, StableVersion), HelperError> = (|| {
        let user = User::for_update()?;
        let current_exe = std::env::current_exe().map_err(|source| {
            WinUpdateError::win32_source("current_exe for helper admission", source)
        })?;
        let observation = observe_process(&old_process)?;
        session_local(
            LocalInputs {
                control,
                feed_section: feed,
                old_frozen,
                old_abort,
                old_process,
                gate,
            },
            &user,
            &current_exe,
            &observation,
            None,
            updater,
        )
    })();
    finish_session(boot, outcome)
}

fn admit_observed(
    child: HelperChild,
    user: &User,
    current_exe: &Path,
    observation: &ProcessObservation,
) -> Result<AdmittedHelper, HelperError> {
    let HelperChild {
        control,
        feed: feed_section,
        reply,
        helper_ready,
        old_frozen,
        old_abort,
        old_process,
        gate,
    } = child;
    let local = admit_local(
        LocalInputs {
            control,
            feed_section,
            old_frozen,
            old_abort,
            old_process,
            gate,
        },
        user,
        current_exe,
        observation,
    )?;
    Ok(local.into_admitted(reply, helper_ready))
}

struct LocalInputs {
    control: Control,
    feed_section: Section,
    old_frozen: WaitEvent,
    old_abort: WaitEvent,
    old_process: ProcessHandle,
    gate: ChildHandle,
}

fn admit_local(
    inputs: LocalInputs,
    user: &User,
    current_exe: &Path,
    observation: &ProcessObservation,
) -> Result<LocalHelper, HelperError> {
    let LocalInputs {
        control,
        feed_section,
        old_frozen,
        old_abort,
        old_process,
        gate,
    } = inputs;
    let layout = derive_layout(&control)?;
    let feed_section_bytes = feed_section.read::<FEED_LEN>()?;
    let feed = validate_feed(&control, &feed_section_bytes)?;
    validate_helper_exe(&layout, current_exe)?;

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

    let helper_image = identify_user_file(user, &layout.helper)?;
    let target_image = identify_user_file(user, &layout.target)?;
    if target_directory.id().volume != target_image.id.volume {
        return Err(WinUpdateError::unsafe_path(&layout.target).into());
    }
    if staging_directory.id().volume != helper_image.id.volume {
        return Err(HelperError::HelperImageId);
    }
    validate_images(&control, helper_image, target_image)?;

    let handle_pid = old_process.pid()?;
    validate_process_identity(&layout, handle_pid, observation)?;
    let gate = Gate::admit_child(gate, &target_directory, &layout.target_name)?;

    Ok(LocalHelper {
        control,
        feed,
        layout,
        target_directory,
        staging_directory,
        gate,
        old_process,
        old_frozen,
        old_abort,
        helper_image,
        target_image,
        feed_section,
    })
}

/// Testable split of the helper session with explicit observations and installed version so
/// local admission, authorization and candidate rejection paths can be exercised without a
/// real helper executable or a PE version resource.
#[cfg(test)]
fn run_helper_session_observed(
    child: HelperChild,
    user: &User,
    current_exe: &Path,
    observation: &ProcessObservation,
    installed: StableVersion,
    updater: &AppUpdater,
) -> Result<AuthorizedHelper, HelperError> {
    let HelperChild {
        control,
        feed,
        reply,
        helper_ready,
        old_frozen,
        old_abort,
        old_process,
        gate,
    } = child;
    let boot = BootReply::new(reply, helper_ready, control.transaction, control.nonce);
    let outcome = session_local(
        LocalInputs {
            control,
            feed_section: feed,
            old_frozen,
            old_abort,
            old_process,
            gate,
        },
        user,
        current_exe,
        observation,
        Some(installed),
        updater,
    );
    finish_session(boot, outcome)
}

fn session_local(
    inputs: LocalInputs,
    user: &User,
    current_exe: &Path,
    observation: &ProcessObservation,
    installed: Option<StableVersion>,
    updater: &AppUpdater,
) -> Result<(LocalHelper, VerifiedCandidate, StableVersion), HelperError> {
    let local = admit_local(inputs, user, current_exe, observation)?;
    let installed = match installed {
        Some(version) => version,
        None => installed_version_from_target(&local.layout.target)?,
    };
    let candidate = authorize_and_validate_candidate(
        &local.control,
        &local.feed,
        &local.staging_directory,
        user,
        installed,
        updater,
    )?;
    Ok((local, candidate, installed))
}

fn finish_session(
    boot: BootReply,
    outcome: Result<(LocalHelper, VerifiedCandidate, StableVersion), HelperError>,
) -> Result<AuthorizedHelper, HelperError> {
    match outcome {
        Ok((local, candidate, installed)) => {
            let (reply, helper_ready) = boot.accept()?;
            let admitted = local.into_admitted(reply, helper_ready);
            let old_exit = admitted.wait_old_exit()?;
            Ok(AuthorizedHelper {
                admitted,
                candidate,
                installed,
                old_exit,
            })
        }
        Err(error) => {
            // Best effort only: the original typed failure is returned either way. A failed
            // write leaves the reply untouched and helper_ready unsignaled.
            let _ = boot.reject(boot_reject_code(&error));
            Err(error)
        }
    }
}

/// Read the installed version from the original target executable's PE ProductVersion.
fn installed_version_from_target(path: &Path) -> Result<StableVersion, HelperError> {
    let version =
        executable_product_version(path).map_err(|source| HelperError::InstalledVersion {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;
    format!("v{version}")
        .parse()
        .map_err(|source| HelperError::InstalledVersion {
            path: path.to_path_buf(),
            source: Box::new(source),
        })
}

/// Reauthenticate the retained signed feed and reevaluate it against the already initialized
/// state without advancing the watermark, then bind the enabled, newer candidate to its
/// canonical asset filename and the staged file's observed identity.
fn authorize_and_validate_candidate(
    control: &Control,
    signed_feed: &[u8],
    staging_directory: &Directory,
    user: &User,
    installed: StableVersion,
    updater: &AppUpdater,
) -> Result<VerifiedCandidate, HelperError> {
    updater
        .with_post_exit_authorization(signed_feed, installed, |candidate| {
            validate_candidate_staging(candidate, control, staging_directory, user)?;
            Ok::<VerifiedCandidate, HelperError>(candidate.clone())
        })
        .map_err(HelperError::Authorization)?
}

fn canonical_asset_name(version: StableVersion) -> Result<String, HelperError> {
    let text = version.to_string();
    let Some(bare) = text.strip_prefix('v') else {
        return Err(HelperError::CandidateName);
    };
    Ok(format!("BrowserHarbor-{bare}-x64.exe"))
}

fn validate_candidate_staging(
    candidate: &VerifiedCandidate,
    control: &Control,
    staging_directory: &Directory,
    user: &User,
) -> Result<(), HelperError> {
    let canonical = canonical_asset_name(candidate.version())?;
    let asset_name = candidate.asset_name();
    if asset_name != canonical || !image::valid_name(asset_name) || asset_name.contains(['/', '\\'])
    {
        return Err(HelperError::CandidateName);
    }
    if candidate.size() != control.new.len || *candidate.sha256() != control.new.digest {
        return Err(HelperError::CandidateControl);
    }
    if control.new.id == control.old.id
        || control.new.id.volume != control.old.id.volume
        || control.new.id.volume != staging_directory.id().volume
    {
        return Err(HelperError::StagedImage);
    }
    let staged_path = staging_directory.path().join(asset_name);
    if image::disk_path(&staged_path).map_err(|_| HelperError::StagedPath)? != staged_path {
        return Err(HelperError::StagedPath);
    }
    staging_directory
        .recheck()
        .map_err(HelperError::StagedFile)?;
    let mut file =
        image::open(&staged_path, FILE_SHARE_READ, false).map_err(HelperError::StagedFile)?;
    user.check_file(&file, &staged_path)
        .map_err(HelperError::StagedFile)?;
    let observed = image::identify(&mut file, &staged_path).map_err(HelperError::StagedFile)?;
    staging_directory
        .recheck()
        .map_err(HelperError::StagedFile)?;
    if observed != control.new {
        return Err(HelperError::StagedImage);
    }
    Ok(())
}

fn identify_user_file(user: &User, path: &Path) -> Result<Image, HelperError> {
    let mut file = image::open(path, FILE_SHARE_READ, false)?;
    user.check_file(&file, path)?;
    Ok(image::identify(&mut file, path)?)
}

/// Validate and derive the target name, parent directory, fixed transaction staging directory
/// and fixed `helper.exe` path from the control document alone.
fn derive_layout(control: &Control) -> Result<LayoutPaths, HelperError> {
    if control.role != Role::Helper {
        return Err(HelperError::ControlRole);
    }
    if control.transaction == [0u8; 16] {
        return Err(HelperError::ZeroTransaction);
    }
    if control.nonce.iter().all(|&byte| byte == 0) {
        return Err(HelperError::ZeroNonce);
    }
    let raw = Path::new(&control.target);
    let target = image::disk_path(raw).map_err(|_| HelperError::TargetPath {
        path: raw.to_path_buf(),
    })?;
    if target.as_os_str() != raw.as_os_str() {
        return Err(HelperError::TargetPath {
            path: raw.to_path_buf(),
        });
    }
    let Some(parent) = target.parent().map(Path::to_path_buf) else {
        return Err(HelperError::TargetPath { path: target });
    };
    let Some(name) = target
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
    else {
        return Err(HelperError::TargetPath { path: target });
    };
    if !image::valid_name(&name) || !name.to_ascii_lowercase().ends_with(".exe") {
        return Err(HelperError::TargetPath { path: target });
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

/// Require the feed section length to be 1..=FEED_LEN and every byte after the declared feed
/// length to be zero. Return only the declared feed bytes. Signature verification is the
/// responsibility of a later slice and is intentionally not performed here.
fn validate_feed(control: &Control, section: &[u8; FEED_LEN]) -> Result<Vec<u8>, HelperError> {
    let len = usize::try_from(control.feed_len)
        .map_err(|_| HelperError::FeedLength { len: usize::MAX })?;
    if !(1..=FEED_LEN).contains(&len) {
        return Err(HelperError::FeedLength { len });
    }
    if section[len..].iter().any(|&byte| byte != 0) {
        return Err(HelperError::FeedPadding { len });
    }
    Ok(section[..len].to_vec())
}

fn validate_helper_exe(layout: &LayoutPaths, current_exe: &Path) -> Result<(), HelperError> {
    let observed = image::disk_path(current_exe).map_err(|_| HelperError::HelperPath {
        path: current_exe.to_path_buf(),
    })?;
    if observed != layout.helper {
        return Err(HelperError::HelperPath { path: observed });
    }
    Ok(())
}

fn validate_images(
    control: &Control,
    helper_image: Image,
    target_image: Image,
) -> Result<(), HelperError> {
    if target_image != control.old {
        return Err(HelperError::TargetImage);
    }
    if helper_image.len != control.old.len {
        return Err(HelperError::HelperImageLength {
            observed: helper_image.len,
            expected: control.old.len,
        });
    }
    if helper_image.digest != control.old.digest {
        return Err(HelperError::HelperImageDigest);
    }
    if helper_image.id.volume != control.old.id.volume
        || helper_image.id == control.old.id
        || helper_image.id == control.new.id
    {
        return Err(HelperError::HelperImageId);
    }
    Ok(())
}

fn validate_process_identity(
    layout: &LayoutPaths,
    handle_pid: u32,
    observation: &ProcessObservation,
) -> Result<(), HelperError> {
    if observation.old_pid != handle_pid {
        return Err(HelperError::OldPid {
            observed: observation.old_pid,
            handle: handle_pid,
        });
    }
    if observation.parent_pid == 0 || observation.parent_pid != handle_pid {
        return Err(HelperError::ParentPid {
            parent: observation.parent_pid,
            old: handle_pid,
        });
    }
    if !observation.old_alive {
        return Err(HelperError::OldProcessExited);
    }
    if observation.old_image_path != layout.target {
        return Err(HelperError::OldImagePath {
            path: observation.old_image_path.clone(),
        });
    }
    Ok(())
}

/// Observe the real old-process handle and the current helper process's parent. Only ordinary
/// user rights are required: the inherited process handle carries wait and limited query.
fn observe_process(process: &ProcessHandle) -> Result<ProcessObservation, HelperError> {
    Ok(ProcessObservation {
        old_pid: process.pid()?,
        parent_pid: parent_process_id()?,
        old_alive: process_alive(process)?,
        old_image_path: process_image_path(process)?,
    })
}

/// Parent process id of the current helper process via a Toolhelp snapshot, requiring no
/// privileges beyond the ordinary account.
fn parent_process_id() -> Result<u32, HelperError> {
    // SAFETY: kernel32 snapshot API; no handle names or target process needed.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(WinUpdateError::win32("CreateToolhelp32Snapshot for helper parent").into());
    }
    // SAFETY: CreateToolhelp32Snapshot returned a new owned handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: always-safe Win32 query for the current process id.
    let current = unsafe { GetCurrentProcessId() };
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: live snapshot handle and a valid PROCESSENTRY32W with dwSize initialized.
    if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
        return Err(WinUpdateError::win32("Process32FirstW for helper parent").into());
    }
    loop {
        if entry.th32ProcessID == current {
            let parent = entry.th32ParentProcessID;
            if parent == 0 || parent == current {
                return Err(HelperError::ParentProcess);
            }
            return Ok(parent);
        }
        // SAFETY: live snapshot handle and valid entry buffer.
        if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return if io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_FILES as i32)
            {
                Err(HelperError::ParentProcess)
            } else {
                Err(WinUpdateError::win32("Process32NextW for helper parent").into())
            };
        }
    }
}

fn process_alive(process: &ProcessHandle) -> Result<bool, HelperError> {
    // SAFETY: live admitted process handle; zero timeout never blocks.
    match unsafe { WaitForSingleObject(process.raw_handle(), 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        WAIT_FAILED => {
            Err(WinUpdateError::win32("WaitForSingleObject for old process state").into())
        }
        result => Err(HelperError::WaitResult { result }),
    }
}

fn process_image_path(process: &ProcessHandle) -> Result<PathBuf, HelperError> {
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    // SAFETY: live admitted process handle with limited query rights and a writable UTF-16
    // buffer whose capacity is supplied in `len`.
    if unsafe { QueryFullProcessImageNameW(process.raw_handle(), 0, buffer.as_mut_ptr(), &mut len) }
        == 0
    {
        return Err(WinUpdateError::win32("QueryFullProcessImageNameW for old process").into());
    }
    let Some(observed) = buffer.get(..len as usize) else {
        return Err(
            WinUpdateError::Unavailable("old process image path length is out of range").into(),
        );
    };
    let raw = PathBuf::from(OsString::from_wide(observed));
    image::disk_path(&raw).map_err(|_| HelperError::OldImagePath { path: raw })
}

fn process_exit_code(process: &ProcessHandle) -> Result<u32, HelperError> {
    let mut code = 0u32;
    // SAFETY: live admitted process handle with limited query rights and a valid output pointer.
    if unsafe { GetExitCodeProcess(process.raw_handle(), &mut code) } == 0 {
        return Err(WinUpdateError::win32("GetExitCodeProcess for old process").into());
    }
    Ok(code)
}

/// Wait for either the old process exit (index 0, highest priority) or `old_frozen` while
/// still checking `old_abort`. All waits share one absolute deadline and are never retried
/// after a timeout or failure.
fn wait_signaled(handles: &[HANDLE], deadline: Instant) -> Result<usize, HelperError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HelperError::OldExitTimeout);
    }
    let ms = remaining
        .as_micros()
        .div_ceil(1_000)
        .clamp(1, u128::from(u32::MAX - 1)) as u32;
    let count =
        u32::try_from(handles.len()).map_err(|_| HelperError::WaitResult { result: u32::MAX })?;
    if count == 0 || count > 64 {
        return Err(HelperError::WaitResult { result: count });
    }
    // SAFETY: every handle is live for the call and owned by the caller; the timeout is finite
    // and never the INFINITE sentinel.
    match unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, ms) } {
        WAIT_FAILED => {
            Err(WinUpdateError::win32("WaitForMultipleObjects for old process exit").into())
        }
        WAIT_TIMEOUT => Err(HelperError::OldExitTimeout),
        result if result < count => Ok(result as usize),
        result => Err(HelperError::WaitResult { result }),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit context keeps the wait checks free of implicit global state"
)]
fn wait_for_old_exit(
    process: &ProcessHandle,
    frozen: &WaitEvent,
    abort: &WaitEvent,
    directory: &Directory,
    target_name: &str,
    target_path: &Path,
    old: Image,
    gate: &Exclusive,
    user: &User,
    timeout: Duration,
) -> Result<(), HelperError> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(HelperError::OldExitTimeout)?;
    let process_handle = process.raw_handle();
    let frozen_handle = frozen.raw_handle();
    let abort_handle = abort.raw_handle();
    let first = [process_handle, frozen_handle, abort_handle];
    match wait_signaled(&first, deadline)? {
        0 => {}
        1 => {
            // `old_frozen` was observed first; keep waiting for exit or abort. Process exit
            // stays at index 0 so a simultaneous exit wins the wait result.
            let second = [process_handle, abort_handle];
            match wait_signaled(&second, deadline)? {
                0 => {}
                _ => return Err(HelperError::OldAborted),
            }
        }
        _ => return Err(HelperError::OldAborted),
    }
    // Fail closed if abort is set, even when frozen is also set or exit was signaled first.
    if abort.signaled()? {
        return Err(HelperError::OldAborted);
    }
    if !frozen.signaled()? {
        return Err(HelperError::OldNotFrozen);
    }
    let code = process_exit_code(process)?;
    if code != 0 {
        return Err(HelperError::OldExit { code });
    }
    let expected_target = directory.path().join(target_name);
    if expected_target.as_os_str() != target_path.as_os_str() {
        return Err(WinUpdateError::unsafe_path(target_path).into());
    }
    gate.recheck(directory, target_name)?;
    let mut file = image::open(target_path, FILE_SHARE_READ, false)?;
    user.check_file(&file, target_path)?;
    let observed = image::identify(&mut file, target_path)?;
    if observed != old {
        return Err(HelperError::TargetImage);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ed25519_dalek::{Signer, SigningKey};
    use rand_core::OsRng;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::{
        cell::Cell,
        fs,
        process::{Child as StdChild, Command, Stdio},
        ptr,
        time::{SystemTime, UNIX_EPOCH},
    };
    use windows_sys::Win32::{
        Foundation::{DuplicateHandle, ERROR_ACCESS_DENIED, GetLastError},
        Storage::FileSystem::SYNCHRONIZE,
        System::{
            Memory::{FILE_MAP_READ, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx},
            Threading::{
                GetCurrentProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                TerminateProcess,
            },
        },
    };

    use super::super::{
        bootstrap::{
            BOOTSTRAP_MARKER, CONTROL_SCHEMA, Event, HelperChannels, STATUS_LEN, SectionKind,
            admit_helper,
        },
        gate::ChildHandle,
        image::Id,
        peer::inherit,
    };
    use crate::services::app_update::protocol::UpdateKeys;

    const TARGET_NAME: &str = "Browser Harbor 空格.exe";
    const OLD_BYTES: &[u8] = b"MZ synthetic old helper admission image";
    const NEW_BYTES: &[u8] = b"MZ synthetic new helper admission image";
    const FEED_BYTES: &[u8] = b"BHFEED-SYNTHETIC-HELPER-ADMISSION";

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

    fn assert_narrowed(raw: HANDLE) {
        // SAFETY: `raw` is a live narrowed process handle; only queries and expected
        // access-denied operations are performed.
        unsafe {
            assert_ne!(windows_sys::Win32::System::Threading::GetProcessId(raw), 0);
            let terminated = TerminateProcess(raw, 0);
            let terminate_error = GetLastError();
            assert_eq!(terminated, 0, "narrowed handle must not allow terminate");
            assert_eq!(terminate_error, ERROR_ACCESS_DENIED);
            let allocation = VirtualAllocEx(
                raw,
                ptr::null(),
                1,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            let allocate_error = GetLastError();
            assert!(
                allocation.is_null(),
                "narrowed handle must not allow VM operations"
            );
            assert_eq!(allocate_error, ERROR_ACCESS_DENIED);
        }
    }

    fn compile_peer_fixture(path: &Path) {
        compile_peer_fixture_mode(path, &[]);
    }

    fn compile_peer_fixture_mode(path: &Path, cfgs: &[&str]) {
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/infra/windows/app_update/peer_fixture.rs");
        let mut command = Command::new(compiler);
        command
            .arg(source)
            .args(["--edition=2024", "-D", "warnings", "-o"])
            .arg(path);
        for cfg in cfgs {
            command.args(["--cfg", cfg]);
        }
        let output = command.output().expect("run rustc for peer fixture");
        assert!(
            output.status.success(),
            "peer fixture compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn compile_bootstrap_fixture(path: &Path, cfgs: &[&str]) {
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/infra/windows/app_update/bootstrap_fixture.rs");
        let mut command = Command::new(compiler);
        command
            .arg(source)
            .args(["--edition=2024", "-D", "warnings", "-o"])
            .arg(path);
        for cfg in cfgs {
            command.args(["--cfg", cfg]);
        }
        let output = command.output().expect("run rustc for bootstrap fixture");
        assert!(
            output.status.success(),
            "bootstrap fixture compilation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn args_from_raw(raw: &[usize]) -> Vec<OsString> {
        std::iter::once(OsString::from(BOOTSTRAP_MARKER))
            .chain(raw.iter().map(|slot| OsString::from(slot.to_string())))
            .collect()
    }

    fn rejection(result: Result<AdmittedHelper, HelperError>) -> HelperError {
        match result {
            Ok(_) => panic!("helper admission unexpectedly succeeded"),
            Err(error) => error,
        }
    }

    struct AdmissionFixture {
        user: User,
        directory_path: PathBuf,
        target_name: String,
        target_path: PathBuf,
        staging_path: PathBuf,
        helper_path: PathBuf,
        old: Image,
        control: Control,
        feed: Vec<u8>,
        exclusive: Exclusive,
        _root: tempfile::TempDir,
    }

    impl AdmissionFixture {
        fn new() -> Self {
            let user = User::fixture_current().unwrap();
            let root = user_tmpdir("harbor helper admission ");
            let directory = Directory::open(root.path()).unwrap();
            let directory_path = directory.path().to_path_buf();
            let target_name = TARGET_NAME.to_owned();
            let target_path = directory_path.join(&target_name);
            fs::write(&target_path, OLD_BYTES).unwrap();
            let old = identify_at(&target_path);
            let staging_path = directory_path.join(format!(
                ".browser-harbor-update-{}",
                Gate::key(&target_name)
            ));
            user.create_private_directory(&staging_path).unwrap();
            let helper_path = staging_path.join(HELPER_NAME);
            fs::write(&helper_path, OLD_BYTES).unwrap();
            let candidate_path = staging_path.join("candidate.exe");
            fs::write(&candidate_path, NEW_BYTES).unwrap();
            let candidate = identify_at(&candidate_path);
            let feed = FEED_BYTES.to_vec();
            let control = Control {
                schema: CONTROL_SCHEMA,
                role: Role::Helper,
                transaction: [0x31; 16],
                nonce: image::random_bytes::<16>().unwrap(),
                target: target_path.to_str().unwrap().to_owned(),
                old,
                new: candidate,
                feed_len: feed.len() as u32,
            };
            let gate = Gate::new(&directory, &target_name);
            let exclusive = gate
                .upgrade(gate.shared().unwrap().unwrap())
                .unwrap()
                .unwrap();
            Self {
                user,
                directory_path,
                target_name,
                target_path,
                staging_path,
                helper_path,
                old,
                control,
                feed,
                exclusive,
                _root: root,
            }
        }

        fn child_with(&self, control: &Control, feed: &[u8]) -> (HelperChild, HelperChannels) {
            let channels = HelperChannels::create().unwrap();
            channels.publish(control, feed).unwrap();
            let raw = channels.export(&self.exclusive).unwrap().into_raw_slots();
            let child = admit_helper(args_from_raw(&raw)).unwrap();
            (child, channels)
        }

        fn child(&self) -> (HelperChild, HelperChannels) {
            self.child_with(&self.control, &self.feed)
        }

        fn observation(&self) -> ProcessObservation {
            let pid = std::process::id();
            ProcessObservation {
                old_pid: pid,
                parent_pid: pid,
                old_alive: true,
                old_image_path: self.target_path.clone(),
            }
        }

        fn admit(
            &self,
            child: HelperChild,
            current_exe: &Path,
            observation: &ProcessObservation,
        ) -> Result<AdmittedHelper, HelperError> {
            admit_observed(child, &self.user, current_exe, observation)
        }
    }

    const INSTALLED_TEXT: &str = "v0.9.12";
    const UPDATE_TEXT: &str = "v0.9.13";
    const UPDATE_ASSET: &str = "BrowserHarbor-0.9.13-x64.exe";
    const AUTH_DOMAIN: &[u8] = b"BrowserHarbor.app-update.authorization.v1\0";

    fn test_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn installed() -> StableVersion {
        INSTALLED_TEXT.parse().unwrap()
    }

    fn new_digest() -> [u8; 32] {
        Sha256::digest(NEW_BYTES).into()
    }

    #[derive(Debug)]
    struct FeedSigner {
        key: SigningKey,
    }

    impl FeedSigner {
        fn deterministic() -> Self {
            Self {
                key: SigningKey::generate(&mut OsRng),
            }
        }

        fn other() -> Self {
            Self {
                key: SigningKey::generate(&mut OsRng),
            }
        }

        fn keys(&self) -> UpdateKeys {
            UpdateKeys::new(self.key.verifying_key()).unwrap()
        }

        fn sign(key: &SigningKey, domain: &[u8], payload: &[u8]) -> Value {
            let signature = key.sign(&[domain, payload].concat());
            json!({
                "payload": STANDARD.encode(payload),
                "signature": STANDARD.encode(signature.to_bytes())
            })
        }

        fn authorization(
            &self,
            revision: u64,
            version: &str,
            size: u64,
            sha: &[u8; 32],
            now: u64,
        ) -> Value {
            let bare = version.strip_prefix('v').unwrap();
            json!({
                "schema": 1, "product": "browser-harbor", "channel": "stable",
                "platform": "windows-x64", "revision": revision, "issuedAt": now - 60,
                "status": "enabled", "maxVersion": version, "maxNotAfter": now + 10_000,
                "artifact": {
                    "version": version,
                    "name": format!("BrowserHarbor-{bare}-x64.exe"),
                    "size": size,
                    "sha256": hex::encode(sha)
                }
            })
        }

        fn disabled(revision: u64, now: u64) -> Value {
            json!({
                "schema": 1, "product": "browser-harbor", "channel": "stable",
                "platform": "windows-x64", "revision": revision, "issuedAt": now - 60,
                "status": "disabled", "maxVersion": UPDATE_TEXT
            })
        }

        fn feed_with(
            &self,
            authorization: &Value,
            auth_key: &SigningKey,
            _lease: Option<Value>,
        ) -> Vec<u8> {
            let payload = serde_json::to_vec(authorization).unwrap();
            let auth = Self::sign(auth_key, AUTH_DOMAIN, &payload);
            serde_json::to_vec(&json!({"authorization": auth})).unwrap()
        }

        fn feed(&self, authorization: &Value, _now: u64, _sequence: u64) -> Vec<u8> {
            self.feed_with(authorization, &self.key, None)
        }
    }

    struct SessionFixture {
        user: User,
        signer: FeedSigner,
        directory_path: PathBuf,
        target_name: String,
        target_path: PathBuf,
        staging_path: PathBuf,
        helper_path: PathBuf,
        candidate_path: PathBuf,
        old: Image,
        new: Image,
        control: Control,
        feed: Vec<u8>,
        feed_now: u64,
        exclusive: Option<Exclusive>,
        updater: AppUpdater,
        state_root: tempfile::TempDir,
        _root: tempfile::TempDir,
    }

    impl SessionFixture {
        fn new() -> Self {
            Self::build(NEW_BYTES)
        }

        fn with_trial_fixture(cfgs: &[&str]) -> Self {
            let template_dir = user_tmpdir("harbor helper trial template ");
            let template = template_dir.path().join("trial.exe");
            compile_bootstrap_fixture(&template, cfgs);
            let bytes = fs::read(&template).unwrap();
            Self::build(&bytes)
        }

        fn build(candidate_bytes: &[u8]) -> Self {
            let user = User::fixture_current().unwrap();
            let signer = FeedSigner::deterministic();
            let keys = signer.keys();
            let root = user_tmpdir("harbor helper session ");
            let directory = Directory::open(root.path()).unwrap();
            let directory_path = directory.path().to_path_buf();
            let target_name = TARGET_NAME.to_owned();
            let target_path = directory_path.join(&target_name);
            fs::write(&target_path, OLD_BYTES).unwrap();
            let old = identify_at(&target_path);
            let staging_path = directory_path.join(format!(
                ".browser-harbor-update-{}",
                Gate::key(&target_name)
            ));
            user.create_private_directory(&staging_path).unwrap();
            let helper_path = staging_path.join(HELPER_NAME);
            fs::write(&helper_path, OLD_BYTES).unwrap();
            let candidate_path = staging_path.join(UPDATE_ASSET);
            fs::write(&candidate_path, candidate_bytes).unwrap();
            let new = identify_at(&candidate_path);
            let feed_now = test_now();
            let digest: [u8; 32] = Sha256::digest(candidate_bytes).into();
            let authorization = signer.authorization(
                1,
                UPDATE_TEXT,
                candidate_bytes.len() as u64,
                &digest,
                feed_now,
            );
            let feed = signer.feed(&authorization, feed_now, 1);
            let control = Control {
                schema: CONTROL_SCHEMA,
                role: Role::Helper,
                transaction: [0x61; 16],
                nonce: image::random_bytes::<16>().unwrap(),
                target: target_path.to_str().unwrap().to_owned(),
                old,
                new,
                feed_len: feed.len() as u32,
            };
            let gate = Gate::new(&directory, &target_name);
            let exclusive = gate
                .upgrade(gate.shared().unwrap().unwrap())
                .unwrap()
                .unwrap();
            let state_root = user_tmpdir("harbor helper state ");
            let updater = AppUpdater::fixture_state(keys, state_root.path());
            Self {
                user,
                signer,
                directory_path,
                target_name,
                target_path,
                staging_path,
                helper_path,
                candidate_path,
                old,
                new,
                control,
                feed,
                feed_now,
                exclusive: Some(exclusive),
                updater,
                state_root,
                _root: root,
            }
        }

        fn authorize_for_run(&mut self) -> AuthorizedHelper {
            let (mut child, channels) = self.child();
            // The helper adopted its own restricted gate handle; drop the fixture's original
            // reservation so the authorized helper is the sole gate owner in the test process.
            self.exclusive = None;
            let (mut old_child, process) = spawn_wait_process(self._root.path(), 0, 150);
            let observation = ProcessObservation {
                old_pid: old_child.id(),
                parent_pid: old_child.id(),
                old_alive: true,
                old_image_path: self.target_path.clone(),
            };
            child.old_process = process;
            channels.old_frozen().signal().unwrap();
            let authorized = run_helper_session_observed(
                child,
                &self.user,
                &self.helper_path,
                &observation,
                installed(),
                &self.updater,
            )
            .unwrap();
            assert_eq!(old_child.wait().unwrap().code(), Some(0));
            authorized
        }

        fn control_with_feed(&self, feed: &[u8]) -> Control {
            let mut control = self.control.clone();
            control.feed_len = u32::try_from(feed.len()).unwrap();
            control
        }

        fn state_dir(&self) -> PathBuf {
            self.state_root
                .path()
                .join("browser-harbor")
                .join("app-update")
        }

        fn persist(&self, feeds: &[&[u8]]) -> VerifiedCandidate {
            let now = test_now();
            self.updater
                .record_fixture_observation(feeds, installed(), now)
                .unwrap()
                .expect("fixture feed must yield a candidate")
        }

        fn child_with(&self, control: &Control, feed: &[u8]) -> (HelperChild, HelperChannels) {
            let channels = HelperChannels::create().unwrap();
            channels.publish(control, feed).unwrap();
            let raw = channels
                .export(self.exclusive.as_ref().unwrap())
                .unwrap()
                .into_raw_slots();
            let child = admit_helper(args_from_raw(&raw)).unwrap();
            (child, channels)
        }

        fn child(&self) -> (HelperChild, HelperChannels) {
            self.child_with(&self.control, &self.feed)
        }

        fn current_observation(&self) -> ProcessObservation {
            let pid = std::process::id();
            ProcessObservation {
                old_pid: pid,
                parent_pid: pid,
                old_alive: true,
                old_image_path: self.target_path.clone(),
            }
        }

        fn session(
            &self,
            child: HelperChild,
            observation: &ProcessObservation,
        ) -> Result<AuthorizedHelper, HelperError> {
            run_helper_session_observed(
                child,
                &self.user,
                &self.helper_path,
                observation,
                installed(),
                &self.updater,
            )
        }

        fn expect_rejected(
            &self,
            child: HelperChild,
            channels: &HelperChannels,
            observation: &ProcessObservation,
            updater: &AppUpdater,
            expected_installed: StableVersion,
            code: u8,
        ) -> HelperError {
            let before = snapshot(self.state_root.path());
            let result = run_helper_session_observed(
                child,
                &self.user,
                &self.helper_path,
                observation,
                expected_installed,
                updater,
            );
            let error = authorized_error(result);
            assert_eq!(boot_reject_code(&error), code, "{error:?}");
            channels
                .helper_ready()
                .wait(Instant::now() + Duration::from_secs(1))
                .unwrap();
            let frame = reply_frame(channels);
            assert_eq!(frame.role, Role::Helper);
            assert_eq!(frame.kind, Kind::BootRejected);
            assert_eq!(frame.code, code);
            assert_eq!(frame.transaction, self.control.transaction);
            assert_eq!(frame.nonce, self.control.nonce);
            assert_eq!(frame.sequence, 1);
            assert_eq!(
                snapshot(self.state_root.path()),
                before,
                "rejected helper must not modify update state"
            );
            error
        }

        fn expect_rejected_default(
            &self,
            child: HelperChild,
            channels: &HelperChannels,
            code: u8,
        ) -> HelperError {
            let observation = self.current_observation();
            self.expect_rejected(
                child,
                channels,
                &observation,
                &self.updater,
                installed(),
                code,
            )
        }
    }

    fn reply_frame(channels: &HelperChannels) -> StatusFrame {
        let bytes = channels.reply().read::<STATUS_LEN>().unwrap();
        StatusFrame::decode(&bytes).unwrap()
    }

    fn snapshot(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, Option<Vec<u8>>)>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let entry = entry.unwrap();
                let path = entry.path();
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

    fn spawn_wait_process(directory: &Path, code: u8, delay_ms: u64) -> (StdChild, ProcessHandle) {
        let exe = directory.join("wait-fixture.exe");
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

    fn run_accept_session(
        fixture: &SessionFixture,
        control: &Control,
        feed: &[u8],
    ) -> (AuthorizedHelper, StdChild, HelperChannels) {
        let (mut child, channels) = fixture.child_with(control, feed);
        let (old_child, process) = spawn_wait_process(fixture._root.path(), 0, 150);
        let observation = ProcessObservation {
            old_pid: old_child.id(),
            parent_pid: old_child.id(),
            old_alive: true,
            old_image_path: fixture.target_path.clone(),
        };
        child.old_process = process;
        channels.old_frozen().signal().unwrap();
        let authorized = run_helper_session_observed(
            child,
            &fixture.user,
            &fixture.helper_path,
            &observation,
            installed(),
            &fixture.updater,
        )
        .unwrap();
        (authorized, old_child, channels)
    }

    fn gate_available(fixture: &SessionFixture) -> bool {
        let directory = Directory::open(&fixture.directory_path).unwrap();
        Gate::new(&directory, &fixture.target_name)
            .shared()
            .unwrap()
            .is_some()
    }

    fn wait_gate_available(fixture: &SessionFixture) {
        // Allow scheduling slack for fixture child exit while the full test suite runs in parallel.
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            if gate_available(fixture) {
                return;
            }
            assert!(Instant::now() < until, "gate did not release");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn failed_run(result: Result<HelperRunOutcome, HelperError>) -> HelperError {
        match result {
            Ok(outcome) => panic!("helper run unexpectedly succeeded: {outcome:?}"),
            Err(error) => error,
        }
    }

    fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
        let mut text = error.to_string();
        let mut source = error.source();
        while let Some(current) = source {
            text.push_str(" | ");
            text.push_str(&current.to_string());
            source = current.source();
        }
        text
    }

    fn authorized_error(result: Result<AuthorizedHelper, HelperError>) -> HelperError {
        match result {
            Ok(_) => panic!("helper session unexpectedly succeeded"),
            Err(error) => error,
        }
    }

    #[test]
    fn valid_admission_populates_context_and_preserves_narrow_process_handle() {
        let fixture = AdmissionFixture::new();
        assert!(derive_layout(&fixture.control).is_ok());
        let (child, channels) = fixture.child();
        let admitted = fixture
            .admit(child, &fixture.helper_path, &fixture.observation())
            .unwrap();
        assert_eq!(admitted.control(), &fixture.control);
        assert_eq!(admitted.feed(), fixture.feed.as_slice());
        assert_eq!(admitted.transaction(), fixture.control.transaction);
        assert_eq!(admitted.nonce(), fixture.control.nonce);
        assert_eq!(admitted.helper_image().len, fixture.old.len);
        assert_eq!(admitted.helper_image().digest, fixture.old.digest);
        assert_ne!(admitted.helper_image().id, fixture.old.id);
        assert_eq!(admitted.target_image(), fixture.old);
        assert_eq!(admitted.target_path(), fixture.target_path.as_path());
        assert_eq!(admitted.target_name(), fixture.target_name.as_str());
        assert_eq!(
            admitted.target_directory().path(),
            fixture.directory_path.as_path()
        );
        assert_eq!(
            admitted.staging_directory().path(),
            fixture.staging_path.as_path()
        );
        assert_eq!(
            admitted.target_directory().id().volume,
            fixture.old.id.volume
        );
        admitted
            .gate()
            .recheck(admitted.target_directory(), admitted.target_name())
            .unwrap();
        assert!(
            Gate::new(admitted.target_directory(), admitted.target_name())
                .shared()
                .unwrap()
                .is_none(),
            "adopted helper gate must keep the share=0 reservation"
        );
        assert_eq!(admitted.old_process().pid().unwrap(), std::process::id());
        assert_narrowed(admitted.old_process().raw_handle());
        admitted.helper_ready().signal().unwrap();
        channels
            .helper_ready()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert!(matches!(
            admitted
                .old_frozen()
                .wait(Instant::now() + Duration::from_millis(1)),
            Err(BootstrapError::Timeout)
        ));
        channels.old_frozen().signal().unwrap();
        admitted
            .old_frozen()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert!(matches!(
            admitted
                .old_abort()
                .wait(Instant::now() + Duration::from_millis(1)),
            Err(BootstrapError::Timeout)
        ));
        assert_eq!(
            admitted.feed_section().read::<FEED_LEN>().unwrap()[..fixture.feed.len()],
            fixture.feed[..]
        );
    }

    #[test]
    fn admission_normalizes_verbatim_current_exe_path() {
        let fixture = AdmissionFixture::new();
        let (child, _channels) = fixture.child();
        let verbatim = PathBuf::from(format!(r"\\?\{}", fixture.helper_path.display()));
        let admitted = fixture
            .admit(child, &verbatim, &fixture.observation())
            .unwrap();
        assert_eq!(admitted.target_path(), fixture.target_path.as_path());
    }

    #[test]
    fn admission_rejects_wrong_helper_path_and_derived_layout() {
        let fixture = AdmissionFixture::new();
        let observation = fixture.observation();
        let wrong_key = fixture.directory_path.join(format!(
            ".browser-harbor-update-{}/helper.exe",
            "0".repeat(64)
        ));
        for bad in [
            fixture.target_path.clone(),
            fixture.staging_path.join("other.exe"),
            wrong_key,
            PathBuf::from(r"relative\helper.exe"),
        ] {
            let (child, _channels) = fixture.child();
            let error = rejection(fixture.admit(child, &bad, &observation));
            assert!(
                matches!(error, HelperError::HelperPath { .. }),
                "unexpected error for {}: {error:?}",
                bad.display()
            );
        }

        // Target path must already be normalized, absolute, valid and end in .exe.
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
            let error = derive_layout(&control).unwrap_err();
            assert!(
                matches!(error, HelperError::TargetPath { .. }),
                "unexpected error for {bad:?}: {error:?}"
            );
        }

        let layout = derive_layout(&fixture.control).unwrap();
        assert_eq!(layout.target, fixture.target_path);
        assert_eq!(layout.target_name, fixture.target_name);
        assert_eq!(layout.parent, fixture.directory_path);
        assert_eq!(layout.staging, fixture.staging_path);
        assert_eq!(layout.helper, fixture.helper_path);
    }

    #[test]
    fn admission_rejects_wrong_role_zero_identifiers_and_foreign_gate() {
        let fixture = AdmissionFixture::new();
        let observation = fixture.observation();

        let (mut child, _channels) = fixture.child();
        child.control.role = Role::Trial;
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &observation),
            Err(HelperError::ControlRole)
        ));

        let (mut child, _channels) = fixture.child();
        child.control.transaction = [0u8; 16];
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &observation),
            Err(HelperError::ZeroTransaction)
        ));

        let (mut child, _channels) = fixture.child();
        child.control.nonce = [0u8; 16];
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &observation),
            Err(HelperError::ZeroNonce)
        ));

        let foreign_root = user_tmpdir("harbor helper foreign gate ");
        let foreign_directory = Directory::open(foreign_root.path()).unwrap();
        let foreign_gate = Gate::new(&foreign_directory, &fixture.target_name);
        let foreign = foreign_gate
            .upgrade(foreign_gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap();
        let (mut child, _channels) = fixture.child();
        child.gate = ChildHandle::fixture(foreign.child_handle(false).unwrap());
        let error = rejection(fixture.admit(child, &fixture.helper_path, &observation));
        assert!(
            matches!(
                error,
                HelperError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );
        foreign
            .recheck(&foreign_directory, &fixture.target_name)
            .unwrap();
    }

    #[test]
    fn admission_rejects_non_helper_arguments_and_production_entry_mismatch() {
        let marker = OsString::from(BOOTSTRAP_MARKER);
        let args = |slots: &[&str]| {
            std::iter::once(marker.clone())
                .chain(slots.iter().map(OsString::from))
                .collect::<Vec<_>>()
        };
        assert!(matches!(
            admit_helper_bootstrap(args(&["4", "8", "12", "16", "20", "24"])),
            Err(HelperError::Bootstrap(BootstrapError::WrongRole))
        ));
        assert!(matches!(
            admit_helper_bootstrap(args(&["4", "8", "12", "16", "20", "24", "28"])),
            Err(HelperError::Bootstrap(BootstrapError::ArgumentCount))
        ));
        assert!(matches!(
            admit_helper_bootstrap(vec![OsString::from("--not-bootstrap")]),
            Err(HelperError::Bootstrap(BootstrapError::InvalidMarker))
        ));

        // The real production entry must reject the test runner's current_exe because it is
        // not the derived staging helper copy.
        let fixture = AdmissionFixture::new();
        let (raw, _channels) = {
            let channels = HelperChannels::create().unwrap();
            channels.publish(&fixture.control, &fixture.feed).unwrap();
            let raw = channels
                .export(&fixture.exclusive)
                .unwrap()
                .into_raw_slots();
            (raw, channels)
        };
        let error = rejection(admit_helper_bootstrap(args_from_raw(&raw)));
        assert!(matches!(error, HelperError::HelperPath { .. }), "{error:?}");
    }

    #[test]
    fn feed_validation_enforces_bounds_and_zero_padding() {
        let fixture = AdmissionFixture::new();
        let mut control = fixture.control.clone();
        control.feed_len = 0;
        let zero = [0u8; FEED_LEN];
        assert!(matches!(
            validate_feed(&control, &zero),
            Err(HelperError::FeedLength { len: 0 })
        ));
        control.feed_len = 1;
        let mut bytes = [0u8; FEED_LEN];
        bytes[0] = 0xA5;
        assert_eq!(validate_feed(&control, &bytes).unwrap(), vec![0xA5]);
        bytes[1] = 1;
        assert!(matches!(
            validate_feed(&control, &bytes),
            Err(HelperError::FeedPadding { len: 1 })
        ));
        let full: [u8; FEED_LEN] = std::array::from_fn(|index| (index % 251) as u8);
        control.feed_len = FEED_LEN as u32;
        assert_eq!(validate_feed(&control, &full).unwrap(), full);
        control.feed_len = FEED_LEN as u32 + 1;
        assert!(matches!(
            validate_feed(&control, &full),
            Err(HelperError::FeedLength { len }) if len == FEED_LEN + 1
        ));

        // Admission-level zero length and nonzero padding through the real section.
        let mut zero_feed_control = fixture.control.clone();
        zero_feed_control.feed_len = 0;
        let (child, _channels) = fixture.child_with(&zero_feed_control, &[]);
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &fixture.observation()),
            Err(HelperError::FeedLength { len: 0 })
        ));
        let (mut child, _channels) = fixture.child();
        let padded = bootstrap::Section::create(SectionKind::Feed).unwrap();
        let mut section_bytes = [0u8; FEED_LEN];
        section_bytes[..fixture.feed.len()].copy_from_slice(&fixture.feed);
        section_bytes[fixture.feed.len()] = 0xEE;
        padded.write(&section_bytes).unwrap();
        child.feed = padded;
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &fixture.observation()),
            Err(HelperError::FeedPadding { len }) if len == fixture.feed.len()
        ));
    }

    #[test]
    fn admission_rejects_helper_and_target_image_mismatches() {
        // Helper digest mismatch with unchanged length.
        let fixture = AdmissionFixture::new();
        let mut changed = OLD_BYTES.to_vec();
        *changed.last_mut().unwrap() ^= 0xFF;
        fs::write(&fixture.helper_path, &changed).unwrap();
        let (child, _channels) = fixture.child();
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &fixture.observation()),
            Err(HelperError::HelperImageDigest)
        ));

        // Helper length mismatch.
        let fixture = AdmissionFixture::new();
        let mut longer = OLD_BYTES.to_vec();
        longer.push(0);
        fs::write(&fixture.helper_path, &longer).unwrap();
        let (child, _channels) = fixture.child();
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &fixture.observation()),
            Err(HelperError::HelperImageLength { observed, expected })
                if observed == fixture.old.len + 1 && expected == fixture.old.len
        ));

        // Target content changed after the control was issued.
        let fixture = AdmissionFixture::new();
        let mut changed_target = OLD_BYTES.to_vec();
        *changed_target.last_mut().unwrap() ^= 0xFF;
        fs::write(&fixture.target_path, &changed_target).unwrap();
        let (child, _channels) = fixture.child();
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &fixture.observation()),
            Err(HelperError::TargetImage)
        ));

        // Target replaced by a new file with identical bytes must fail on file identity.
        let fixture = AdmissionFixture::new();
        let replacement = fixture.directory_path.join("replacement.tmp");
        fs::write(&replacement, OLD_BYTES).unwrap();
        fs::rename(&replacement, &fixture.target_path).unwrap();
        assert_ne!(identify_at(&fixture.target_path).id, fixture.old.id);
        let (child, _channels) = fixture.child();
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &fixture.observation()),
            Err(HelperError::TargetImage)
        ));

        // Target replaced by a hard link (alias) is rejected by the image checks.
        let fixture = AdmissionFixture::new();
        let alias_source = fixture.directory_path.join("alias.exe");
        fs::write(&alias_source, OLD_BYTES).unwrap();
        fs::remove_file(&fixture.target_path).unwrap();
        fs::hard_link(&alias_source, &fixture.target_path).unwrap();
        let (child, _channels) = fixture.child();
        let error = rejection(fixture.admit(child, &fixture.helper_path, &fixture.observation()));
        assert!(
            matches!(
                error,
                HelperError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );

        // Pure identity rules: helper must be a new file on the old volume, not old/new.
        let control = fixture.control.clone();
        let old = control.old;
        let target_ok = old;
        let helper_ok = Image {
            id: Id {
                volume: old.id.volume,
                file: [0x77; 16],
            },
            len: old.len,
            digest: old.digest,
        };
        assert!(validate_images(&control, helper_ok, target_ok).is_ok());
        for bad_helper in [
            Image {
                id: old.id,
                ..helper_ok
            },
            Image {
                id: control.new.id,
                ..helper_ok
            },
            Image {
                id: Id {
                    volume: old.id.volume.wrapping_add(1),
                    file: [0x77; 16],
                },
                ..helper_ok
            },
        ] {
            assert!(matches!(
                validate_images(&control, bad_helper, target_ok),
                Err(HelperError::HelperImageId)
            ));
        }
        assert!(matches!(
            validate_images(
                &control,
                helper_ok,
                Image {
                    id: Id {
                        volume: old.id.volume,
                        file: [0x88; 16],
                    },
                    ..old
                }
            ),
            Err(HelperError::TargetImage)
        ));
    }

    #[test]
    fn admission_rejects_parent_pid_old_pid_dead_process_and_wrong_image_path() {
        let fixture = AdmissionFixture::new();
        let valid = fixture.observation();

        let mut mismatched = ProcessObservation {
            old_pid: valid.old_pid,
            parent_pid: valid.parent_pid.wrapping_add(1).max(1),
            old_alive: valid.old_alive,
            old_image_path: valid.old_image_path.clone(),
        };
        let (child, _channels) = fixture.child();
        let error = rejection(fixture.admit(child, &fixture.helper_path, &mismatched));
        assert!(
            matches!(error, HelperError::ParentPid { parent, old } if parent == mismatched.parent_pid && old == std::process::id()),
            "{error:?}"
        );

        mismatched = ProcessObservation {
            old_pid: valid.old_pid.wrapping_add(1).max(1),
            parent_pid: valid.parent_pid,
            old_alive: valid.old_alive,
            old_image_path: valid.old_image_path.clone(),
        };
        let (child, _channels) = fixture.child();
        let error = rejection(fixture.admit(child, &fixture.helper_path, &mismatched));
        assert!(
            matches!(error, HelperError::OldPid { observed, handle } if observed == mismatched.old_pid && handle == std::process::id()),
            "{error:?}"
        );

        mismatched = ProcessObservation {
            old_pid: valid.old_pid,
            parent_pid: valid.parent_pid,
            old_alive: false,
            old_image_path: valid.old_image_path.clone(),
        };
        let (child, _channels) = fixture.child();
        assert!(matches!(
            fixture.admit(child, &fixture.helper_path, &mismatched),
            Err(HelperError::OldProcessExited)
        ));

        let wrong_path = fixture.directory_path.join("other-target.exe");
        mismatched = ProcessObservation {
            old_pid: valid.old_pid,
            parent_pid: valid.parent_pid,
            old_alive: true,
            old_image_path: wrong_path.clone(),
        };
        let (child, _channels) = fixture.child();
        let error = rejection(fixture.admit(child, &fixture.helper_path, &mismatched));
        assert!(
            matches!(error, HelperError::OldImagePath { ref path } if path == &wrong_path),
            "{error:?}"
        );
    }

    #[test]
    fn real_process_observations_match_current_process_and_spawned_child() {
        let current = std::env::current_exe().unwrap();
        let current_normalized = image::disk_path(&current).unwrap();
        // SAFETY: GetCurrentProcess returns a pseudo handle valid for duplication.
        let raw = narrow_handle(
            unsafe { GetCurrentProcess() },
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
        );
        let process = ProcessHandle::fixture(raw);
        let observation = observe_process(&process).unwrap();
        assert_eq!(observation.old_pid, std::process::id());
        assert_ne!(observation.parent_pid, 0);
        assert_ne!(observation.parent_pid, std::process::id());
        assert!(observation.old_alive);
        assert_eq!(observation.old_image_path, current_normalized);
        assert!(process_alive(&process).unwrap());
        assert_eq!(process_image_path(&process).unwrap(), current_normalized);
        assert_narrowed(process.raw_handle());

        let root = user_tmpdir("harbor helper observe ");
        let exe = root.path().join("observe-fixture.exe");
        compile_peer_fixture(&exe);
        let exe_normalized = image::disk_path(&exe).unwrap();
        let mut child = Command::new(&exe)
            .args(["--wait-fixture", "0", "300"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let observed = narrow_process(child.as_raw_handle());
        assert_eq!(observed.pid().unwrap(), child.id());
        assert!(process_alive(&observed).unwrap());
        assert_eq!(process_image_path(&observed).unwrap(), exe_normalized);
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(0));
        assert!(
            !process_alive(&observed).unwrap(),
            "exited child must no longer be alive"
        );
        assert_eq!(process_exit_code(&observed).unwrap(), 0);
    }

    struct WaitFixture {
        directory: Directory,
        target_name: String,
        target_path: PathBuf,
        old: Image,
        exclusive: Exclusive,
        frozen_parent: Event,
        frozen: WaitEvent,
        abort_parent: Event,
        abort: WaitEvent,
        user: User,
        _root: tempfile::TempDir,
    }

    impl WaitFixture {
        fn new() -> Self {
            let user = User::fixture_current().unwrap();
            let root = user_tmpdir("harbor helper wait ");
            let directory = Directory::open(root.path()).unwrap();
            let target_name = TARGET_NAME.to_owned();
            let target_path = directory.path().join(&target_name);
            fs::write(&target_path, OLD_BYTES).unwrap();
            let old = identify_at(&target_path);
            let gate = Gate::new(&directory, &target_name);
            let exclusive = gate
                .upgrade(gate.shared().unwrap().unwrap())
                .unwrap()
                .unwrap();
            let frozen_parent = Event::create().unwrap();
            let abort_parent = Event::create().unwrap();
            let frozen = WaitEvent::fixture(narrow_handle(
                frozen_parent.handle().as_raw_handle(),
                SYNCHRONIZE,
            ));
            let abort = WaitEvent::fixture(narrow_handle(
                abort_parent.handle().as_raw_handle(),
                SYNCHRONIZE,
            ));
            Self {
                directory,
                target_name,
                target_path,
                old,
                exclusive,
                frozen_parent,
                frozen,
                abort_parent,
                abort,
                user,
                _root: root,
            }
        }

        fn spawn_child(&self, code: u8, delay_ms: u64) -> (StdChild, ProcessHandle) {
            let exe = self._root.path().join("wait-fixture.exe");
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

        fn wait(&self, process: &ProcessHandle, timeout: Duration) -> Result<(), HelperError> {
            wait_for_old_exit(
                process,
                &self.frozen,
                &self.abort,
                &self.directory,
                &self.target_name,
                &self.target_path,
                self.old,
                &self.exclusive,
                &self.user,
                timeout,
            )
        }
    }

    fn wait_until_exited(child: &mut StdChild) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if child.try_wait().unwrap().is_some() {
                return;
            }
            assert!(Instant::now() < deadline, "fixture child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn cleanup_child(child: &mut StdChild) {
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn wait_old_exit_requires_zero_exit_frozen_state_and_unchanged_target() {
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 150);
        fixture.frozen_parent.signal().unwrap();
        fixture.wait(&process, Duration::from_secs(3)).unwrap();
        assert!(!process_alive(&process).unwrap());
        assert_eq!(child.wait().unwrap().code(), Some(0));
        assert!(
            Gate::new(&fixture.directory, &fixture.target_name)
                .shared()
                .unwrap()
                .is_none(),
            "gate must stay exclusive after a successful wait"
        );
    }

    #[test]
    fn wait_old_exit_gives_process_exit_priority_over_simultaneous_frozen() {
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 0);
        wait_until_exited(&mut child);
        fixture.frozen_parent.signal().unwrap();
        fixture.wait(&process, Duration::from_secs(2)).unwrap();
        assert_eq!(child.try_wait().unwrap().and_then(|s| s.code()), Some(0));
    }

    #[test]
    fn wait_old_exit_rejects_nonzero_exit_even_when_frozen() {
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(7, 0);
        wait_until_exited(&mut child);
        fixture.frozen_parent.signal().unwrap();
        let error = fixture.wait(&process, Duration::from_secs(2)).unwrap_err();
        assert!(
            matches!(error, HelperError::OldExit { code: 7 }),
            "{error:?}"
        );
    }

    #[test]
    fn wait_old_exit_fails_closed_when_frozen_and_abort_are_both_signaled() {
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 10_000);
        fixture.frozen_parent.signal().unwrap();
        fixture.abort_parent.signal().unwrap();
        let error = fixture
            .wait(&process, Duration::from_millis(200))
            .unwrap_err();
        assert!(matches!(error, HelperError::OldAborted), "{error:?}");
        cleanup_child(&mut child);

        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 10_000);
        fixture.abort_parent.signal().unwrap();
        let error = fixture
            .wait(&process, Duration::from_millis(200))
            .unwrap_err();
        assert!(matches!(error, HelperError::OldAborted), "{error:?}");
        cleanup_child(&mut child);
    }

    #[test]
    fn wait_old_exit_rejects_exit_without_frozen_without_waiting_for_timeout() {
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 0);
        wait_until_exited(&mut child);
        let started = Instant::now();
        let error = fixture.wait(&process, Duration::from_secs(3)).unwrap_err();
        assert!(matches!(error, HelperError::OldNotFrozen), "{error:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "missing frozen must fail on process exit rather than timing out"
        );
    }

    #[test]
    fn wait_old_exit_times_out_when_process_stays_alive_without_freeze() {
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 10_000);
        let started = Instant::now();
        let error = fixture
            .wait(&process, Duration::from_millis(120))
            .unwrap_err();
        assert!(matches!(error, HelperError::OldExitTimeout), "{error:?}");
        assert!(started.elapsed() >= Duration::from_millis(90));
        cleanup_child(&mut child);

        // Frozen observed first still requires exit within the same bound.
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 10_000);
        fixture.frozen_parent.signal().unwrap();
        let error = fixture
            .wait(&process, Duration::from_millis(120))
            .unwrap_err();
        assert!(matches!(error, HelperError::OldExitTimeout), "{error:?}");
        cleanup_child(&mut child);
    }

    #[test]
    fn wait_old_exit_rechecks_gate_and_target_image() {
        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 0);
        wait_until_exited(&mut child);
        fixture.frozen_parent.signal().unwrap();
        let foreign_root = user_tmpdir("harbor helper wait foreign ");
        let foreign_directory = Directory::open(foreign_root.path()).unwrap();
        let foreign_gate = Gate::new(&foreign_directory, &fixture.target_name);
        let foreign = foreign_gate
            .upgrade(foreign_gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap();
        let error = wait_for_old_exit(
            &process,
            &fixture.frozen,
            &fixture.abort,
            &fixture.directory,
            &fixture.target_name,
            &fixture.target_path,
            fixture.old,
            &foreign,
            &fixture.user,
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                HelperError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );

        let fixture = WaitFixture::new();
        let (mut child, process) = fixture.spawn_child(0, 0);
        wait_until_exited(&mut child);
        fixture.frozen_parent.signal().unwrap();
        let mut changed = OLD_BYTES.to_vec();
        *changed.last_mut().unwrap() ^= 0xFF;
        fs::write(&fixture.target_path, &changed).unwrap();
        let error = fixture.wait(&process, Duration::from_secs(2)).unwrap_err();
        assert!(matches!(error, HelperError::TargetImage), "{error:?}");
    }

    #[test]
    fn admitted_helper_wait_method_returns_small_confirmation() {
        let fixture = AdmissionFixture::new();
        let (child, channels) = fixture.child();
        let admitted = fixture
            .admit(child, &fixture.helper_path, &fixture.observation())
            .unwrap();
        let (mut old_child, old_process) = {
            let exe = fixture.directory_path.join("wait-fixture.exe");
            compile_peer_fixture(&exe);
            let child = Command::new(&exe)
                .args(["--wait-fixture", "0", "100"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let process = narrow_process(child.as_raw_handle());
            (child, process)
        };
        // Replace the context's old-process handle with a real exiting child; events still
        // come from the admitted channels.
        let admitted = AdmittedHelper {
            old_process,
            ..admitted
        };
        channels.old_frozen().signal().unwrap();
        let confirmed = admitted.wait_old_exit_with(Duration::from_secs(3)).unwrap();
        assert_eq!(confirmed.transaction(), fixture.control.transaction);
        assert_eq!(confirmed.old(), fixture.old);
        assert_eq!(old_child.wait().unwrap().code(), Some(0));
    }

    #[test]
    fn production_old_exit_timeout_is_thirty_seconds() {
        assert_eq!(OLD_EXIT_TIMEOUT, Duration::from_secs(30));
    }

    #[test]
    fn boot_reply_writes_full_frame_before_signaling_once() {
        let fixture = SessionFixture::new();

        // Accepted frame is complete before helper_ready becomes observable.
        let (child, channels) = fixture.child();
        let HelperChild {
            reply,
            helper_ready,
            ..
        } = child;
        let boot = BootReply::new(
            reply,
            helper_ready,
            fixture.control.transaction,
            fixture.control.nonce,
        );
        boot.accept().unwrap();
        channels
            .helper_ready()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            reply_frame(&channels),
            StatusFrame {
                role: Role::Helper,
                kind: Kind::BootAccepted,
                code: 0,
                transaction: fixture.control.transaction,
                nonce: fixture.control.nonce,
                sequence: 1,
            }
        );

        // Rejected frames carry a nonzero code and exact transaction/nonce/sequence.
        let (child, channels) = fixture.child();
        let HelperChild {
            reply,
            helper_ready,
            ..
        } = child;
        let boot = BootReply::new(
            reply,
            helper_ready,
            fixture.control.transaction,
            fixture.control.nonce,
        );
        boot.reject(REJECT_STAGED).unwrap();
        channels
            .helper_ready()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            reply_frame(&channels),
            StatusFrame {
                role: Role::Helper,
                kind: Kind::BootRejected,
                code: REJECT_STAGED,
                transaction: fixture.control.transaction,
                nonce: fixture.control.nonce,
                sequence: 1,
            }
        );

        // Zero code for a reject is rejected by frame validation before any write or signal.
        let (child, channels) = fixture.child();
        let HelperChild {
            reply,
            helper_ready,
            ..
        } = child;
        let boot = BootReply::new(
            reply,
            helper_ready,
            fixture.control.transaction,
            fixture.control.nonce,
        );
        let error = boot.reject(0).unwrap_err();
        assert!(
            matches!(error, HelperError::Bootstrap(BootstrapError::FrameCode)),
            "{error:?}"
        );
        assert!(matches!(
            channels
                .helper_ready()
                .wait(Instant::now() + Duration::from_millis(50)),
            Err(BootstrapError::Timeout)
        ));
        assert_eq!(
            channels.reply().read::<STATUS_LEN>().unwrap(),
            [0u8; STATUS_LEN]
        );

        // A failed full-frame write leaves helper_ready unsignaled and the reply untouched.
        let (child, channels) = fixture.child();
        let HelperChild {
            reply,
            helper_ready,
            ..
        } = child;
        let read_only = Section::from_owned(
            inherit(reply.handle().as_raw_handle(), Some(FILE_MAP_READ)).unwrap(),
            SectionKind::Status,
        );
        drop(reply);
        let boot = BootReply::new(
            read_only,
            helper_ready,
            fixture.control.transaction,
            fixture.control.nonce,
        );
        assert!(boot.reject(REJECT_STAGED).is_err());
        assert!(matches!(
            channels
                .helper_ready()
                .wait(Instant::now() + Duration::from_millis(50)),
            Err(BootstrapError::Timeout)
        ));
        assert_eq!(
            channels.reply().read::<STATUS_LEN>().unwrap(),
            [0u8; STATUS_LEN]
        );
    }

    #[test]
    fn valid_session_accepts_only_with_initialized_state_and_returns_authorized_context() {
        let fixture = SessionFixture::new();
        let persisted = fixture.persist(&[&fixture.feed]);
        assert_eq!(persisted.version(), UPDATE_TEXT.parse().unwrap());
        let before = snapshot(fixture.state_root.path());

        // Without an initialized current-user state the same signed feed must fail closed and
        // create nothing on disk.
        let empty = SessionFixture::new();
        let (child, channels) = empty.child();
        let error = empty.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
        assert!(matches!(error, HelperError::Authorization(_)), "{error:?}");
        assert!(!empty.state_root.path().join("browser-harbor").exists());
        assert!(snapshot(empty.state_root.path()).is_empty());

        let (authorized, mut old_child, channels) =
            run_accept_session(&fixture, &fixture.control, &fixture.feed);
        channels
            .helper_ready()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            reply_frame(&channels),
            StatusFrame {
                role: Role::Helper,
                kind: Kind::BootAccepted,
                code: 0,
                transaction: fixture.control.transaction,
                nonce: fixture.control.nonce,
                sequence: 1,
            }
        );
        assert_eq!(old_child.wait().unwrap().code(), Some(0));
        assert_eq!(authorized.installed(), installed());
        assert_eq!(
            authorized.candidate().version(),
            UPDATE_TEXT.parse().unwrap()
        );
        assert_eq!(authorized.candidate().asset_name(), UPDATE_ASSET);
        assert_eq!(authorized.candidate().size(), NEW_BYTES.len() as u64);
        assert_eq!(*authorized.candidate().sha256(), new_digest());
        assert_eq!(
            authorized.old_exit().transaction(),
            fixture.control.transaction
        );
        assert_eq!(authorized.old_exit().old(), fixture.old);
        assert_eq!(authorized.admitted().control(), &fixture.control);
        assert_eq!(
            authorized.admitted().target_path(),
            fixture.target_path.as_path()
        );
        assert_eq!(
            authorized.admitted().staging_directory().path(),
            fixture.staging_path.as_path()
        );
        authorized
            .admitted()
            .gate()
            .recheck(
                authorized.admitted().target_directory(),
                authorized.admitted().target_name(),
            )
            .unwrap();
        assert_eq!(
            snapshot(fixture.state_root.path()),
            before,
            "accepted helper must not advance update state"
        );
    }

    #[test]
    fn session_rejects_absent_marker_corrupt_or_pending_state_without_writes() {
        #[derive(Clone, Copy)]
        enum Mutation {
            RemoveMarker,
            CorruptMarker,
            CorruptState,
            Pending,
            MissingState,
            MissingPair,
        }
        for mutation in [
            Mutation::RemoveMarker,
            Mutation::CorruptMarker,
            Mutation::CorruptState,
            Mutation::Pending,
            Mutation::MissingState,
            Mutation::MissingPair,
        ] {
            let fixture = SessionFixture::new();
            fixture.persist(&[&fixture.feed]);
            let dir = fixture.state_dir();
            match mutation {
                Mutation::RemoveMarker => {
                    fs::remove_file(dir.join("watermark.initialized")).unwrap();
                }
                Mutation::CorruptMarker => {
                    fs::write(dir.join("watermark.initialized"), b"corrupt marker").unwrap();
                }
                Mutation::CorruptState => {
                    fs::write(dir.join("watermark.json"), b"{}").unwrap();
                }
                Mutation::Pending => {
                    fs::write(dir.join("watermark.pending"), b"interrupted").unwrap();
                }
                Mutation::MissingState => {
                    fs::remove_file(dir.join("watermark.json")).unwrap();
                }
                Mutation::MissingPair => {
                    fs::remove_file(dir.join("watermark.json")).unwrap();
                    fs::remove_file(dir.join("watermark.initialized")).unwrap();
                }
            }
            let before = snapshot(fixture.state_root.path());
            let (child, channels) = fixture.child();
            let error = fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
            assert!(matches!(error, HelperError::Authorization(_)), "{error:?}");
            assert_eq!(snapshot(fixture.state_root.path()), before);
        }
    }

    #[test]
    fn session_rejects_disabled_expired_and_not_newer_feeds() {
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let now = test_now();

        let disabled_auth = FeedSigner::disabled(2, now);
        let disabled_feed = fixture
            .signer
            .feed_with(&disabled_auth, &fixture.signer.key, None);
        let (child, channels) =
            fixture.child_with(&fixture.control_with_feed(&disabled_feed), &disabled_feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
        assert!(matches!(error, HelperError::Authorization(_)), "{error:?}");

        let mut expired_auth = fixture.signer.authorization(
            2,
            UPDATE_TEXT,
            NEW_BYTES.len() as u64,
            &new_digest(),
            now,
        );
        expired_auth["issuedAt"] = json!(now - 200);
        expired_auth["maxNotAfter"] = json!(now - 100);
        let expired_feed = fixture
            .signer
            .feed_with(&expired_auth, &fixture.signer.key, None);
        let (child, channels) =
            fixture.child_with(&fixture.control_with_feed(&expired_feed), &expired_feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
        assert!(matches!(error, HelperError::Authorization(_)), "{error:?}");

        let equal: StableVersion = UPDATE_TEXT.parse().unwrap();
        let (child, channels) = fixture.child();
        let observation = fixture.current_observation();
        let error = fixture.expect_rejected(
            child,
            &channels,
            &observation,
            &fixture.updater,
            equal,
            REJECT_AUTHORIZATION,
        );
        assert!(matches!(error, HelperError::Authorization(_)), "{error:?}");
    }

    #[test]
    fn session_rejects_wrong_verification_key_and_wrong_product() {
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let other = FeedSigner::other();
        let wrong_updater = AppUpdater::fixture_state(other.keys(), fixture.state_root.path());
        let (child, channels) = fixture.child();
        let observation = fixture.current_observation();
        let error = fixture.expect_rejected(
            child,
            &channels,
            &observation,
            &wrong_updater,
            installed(),
            REJECT_AUTHORIZATION,
        );
        assert!(
            matches!(
                error,
                HelperError::Authorization(AppUpdateError::Protocol(_))
            ),
            "{error:?}"
        );

        let now = test_now();
        let mut auth = fixture.signer.authorization(
            2,
            UPDATE_TEXT,
            NEW_BYTES.len() as u64,
            &new_digest(),
            now,
        );
        auth["product"] = json!("other-product");
        let feed = fixture.signer.feed(&auth, now, 1);
        let (child, channels) = fixture.child_with(&fixture.control_with_feed(&feed), &feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
        assert!(matches!(error, HelperError::Authorization(_)), "{error:?}");
    }

    #[test]
    fn session_allows_persisted_state_and_rejects_authorization_replay() {
        let now = test_now();
        let fixture = SessionFixture::new();
        let auth = fixture.signer.authorization(
            1,
            UPDATE_TEXT,
            NEW_BYTES.len() as u64,
            &new_digest(),
            now,
        );
        let feed = fixture.signer.feed(&auth, now, 1);
        let candidate = fixture.persist(&[&feed]);
        assert_eq!(candidate.asset_name(), UPDATE_ASSET);
        let before = snapshot(fixture.state_root.path());

        let (authorized, mut old_child, channels) =
            run_accept_session(&fixture, &fixture.control_with_feed(&feed), &feed);
        assert_eq!(old_child.wait().unwrap().code(), Some(0));
        assert_eq!(
            authorized.candidate().version(),
            UPDATE_TEXT.parse().unwrap()
        );
        assert_eq!(authorized.candidate().asset_name(), UPDATE_ASSET);
        assert_eq!(*authorized.candidate().sha256(), new_digest());
        assert_eq!(reply_frame(&channels).kind, Kind::BootAccepted);
        assert_eq!(snapshot(fixture.state_root.path()), before);

        // An older authorization revision compared with persisted state is a replay.
        let replay_fixture = SessionFixture::new();
        let replay_now = test_now();
        let auth2 = replay_fixture.signer.authorization(
            2,
            UPDATE_TEXT,
            NEW_BYTES.len() as u64,
            &new_digest(),
            replay_now - 1,
        );
        let feed2 = replay_fixture.signer.feed(&auth2, replay_now, 1);
        replay_fixture.persist(&[&feed2]);
        let (child, channels) = replay_fixture.child();
        let error = replay_fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
        assert!(matches!(error, HelperError::Authorization(_)), "{error:?}");
    }

    #[test]
    fn session_rejects_newer_authorization_revision_mismatch_without_state_change() {
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let now = test_now();
        let auth = fixture.signer.authorization(
            2,
            UPDATE_TEXT,
            NEW_BYTES.len() as u64,
            &new_digest(),
            now,
        );
        let feed = fixture.signer.feed(&auth, now, 2);
        let (child, channels) = fixture.child_with(&fixture.control_with_feed(&feed), &feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
        assert!(
            matches!(
                error,
                HelperError::Authorization(AppUpdateError::AuthorizationChanged)
            ),
            "{error:?}"
        );
    }

    #[test]
    fn session_rejects_noncanonical_asset_names_and_path_traversal() {
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let now = test_now();
        for bad_name in [
            "BrowserHarbor-v0.9.13-x64.exe",
            "BrowserHarbor-0.9.13-x86.exe",
            "BrowserHarbor-0.9.14-x64.exe",
            "BrowserHarbor-0.9.13-x64.exe.tmp",
            "../BrowserHarbor-0.9.13-x64.exe",
            "..\\BrowserHarbor-0.9.13-x64.exe",
            "BrowserHarbor-0.9.13-x64.exe ",
        ] {
            let mut auth = fixture.signer.authorization(
                2,
                UPDATE_TEXT,
                NEW_BYTES.len() as u64,
                &new_digest(),
                now,
            );
            auth["artifact"]["name"] = json!(bad_name);
            let feed = fixture.signer.feed(&auth, now, 1);
            let (child, channels) = fixture.child_with(&fixture.control_with_feed(&feed), &feed);
            let error = fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
            assert!(
                matches!(error, HelperError::Authorization(_)),
                "{bad_name}: {error:?}"
            );
        }
    }

    #[test]
    fn session_rejects_staged_digest_identity_path_and_control_mismatches() {
        // Staged bytes digest differs from candidate/control.new.
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let mut changed = NEW_BYTES.to_vec();
        *changed.last_mut().unwrap() ^= 0xFF;
        fs::write(&fixture.candidate_path, &changed).unwrap();
        let (child, channels) = fixture.child();
        let error = fixture.expect_rejected_default(child, &channels, REJECT_STAGED);
        assert!(matches!(error, HelperError::StagedImage), "{error:?}");

        // Identical bytes in a replaced file fail on file identity.
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let replacement = fixture._root.path().join("replacement.bin");
        fs::write(&replacement, NEW_BYTES).unwrap();
        fs::remove_file(&fixture.candidate_path).unwrap();
        fs::rename(&replacement, &fixture.candidate_path).unwrap();
        assert_ne!(identify_at(&fixture.candidate_path).id, fixture.new.id);
        let (child, channels) = fixture.child();
        let error = fixture.expect_rejected_default(child, &channels, REJECT_STAGED);
        assert!(matches!(error, HelperError::StagedImage), "{error:?}");

        // The file only exists under a non-canonical staged name.
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        fs::remove_file(&fixture.candidate_path).unwrap();
        fs::write(fixture.staging_path.join("candidate.exe"), NEW_BYTES).unwrap();
        let (child, channels) = fixture.child();
        let error = fixture.expect_rejected_default(child, &channels, REJECT_STAGED);
        assert!(matches!(error, HelperError::StagedFile(_)), "{error:?}");

        // control.new length or digest differs from the authorized candidate.
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let mut control = fixture.control.clone();
        control.new.len += 1;
        let (child, channels) = fixture.child_with(&control, &fixture.feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_CANDIDATE);
        assert!(matches!(error, HelperError::CandidateControl), "{error:?}");

        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let mut control = fixture.control.clone();
        control.new.digest[0] ^= 0xFF;
        let (child, channels) = fixture.child_with(&control, &fixture.feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_CANDIDATE);
        assert!(matches!(error, HelperError::CandidateControl), "{error:?}");

        // control.new must be a distinct file identity from control.old.
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let mut control = fixture.control.clone();
        control.new.id = fixture.old.id;
        let (child, channels) = fixture.child_with(&control, &fixture.feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_STAGED);
        assert!(matches!(error, HelperError::StagedImage), "{error:?}");
    }

    #[test]
    fn helper_session_publishes_reject_for_local_admission_and_entry_failures() {
        let fixture = SessionFixture::new();

        // Local admission failure after bootstrap admission publishes a reject frame.
        let mut control = fixture.control.clone();
        control.target = r"relative\BrowserHarbor.exe".to_owned();
        let (child, channels) = fixture.child_with(&control, &fixture.feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_ADMISSION);
        assert!(matches!(error, HelperError::TargetPath { .. }), "{error:?}");

        // Failures before bootstrap admission exit without touching a reply channel.
        let error = authorized_error(run_helper_bootstrap(
            [OsString::from("--browser-harbor-update-bootstrap-v2")],
            &fixture.updater,
        ));
        assert!(
            matches!(error, HelperError::Bootstrap(BootstrapError::InvalidMarker)),
            "{error:?}"
        );

        // The production entry observes the test executable path, which is not the derived
        // helper copy; after bootstrap admission it must publish BootRejected and signal once.
        let channels = HelperChannels::create().unwrap();
        channels.publish(&fixture.control, &fixture.feed).unwrap();
        let raw = channels
            .export(fixture.exclusive.as_ref().unwrap())
            .unwrap()
            .into_raw_slots();
        let error = authorized_error(run_helper_bootstrap(args_from_raw(&raw), &fixture.updater));
        assert!(matches!(error, HelperError::HelperPath { .. }), "{error:?}");
        channels
            .helper_ready()
            .wait(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            reply_frame(&channels),
            StatusFrame {
                role: Role::Helper,
                kind: Kind::BootRejected,
                code: REJECT_ADMISSION,
                transaction: fixture.control.transaction,
                nonce: fixture.control.nonce,
                sequence: 1,
            }
        );
        assert!(!fixture.state_root.path().join("browser-harbor").exists());
    }

    #[test]
    fn helper_errors_never_expose_feed_signature_or_key_material() {
        let fixture = SessionFixture::new();
        fixture.persist(&[&fixture.feed]);
        let now = test_now();
        let sentinel = "SENTINEL-SECRET-KEY-MATERIAL-9f3a";
        let mut auth = fixture.signer.authorization(
            2,
            UPDATE_TEXT,
            NEW_BYTES.len() as u64,
            &new_digest(),
            now,
        );
        auth["channel"] = json!(sentinel);
        let feed = fixture.signer.feed(&auth, now, 1);
        let parsed: Value = serde_json::from_slice(&feed).unwrap();
        let payload = parsed["authorization"]["payload"]
            .as_str()
            .unwrap()
            .to_owned();
        let signature = parsed["authorization"]["signature"]
            .as_str()
            .unwrap()
            .to_owned();
        let (child, channels) = fixture.child_with(&fixture.control_with_feed(&feed), &feed);
        let error = fixture.expect_rejected_default(child, &channels, REJECT_AUTHORIZATION);
        let chain = error_chain(&error);
        let debug = format!("{error:?}");
        for material in [sentinel, payload.as_str(), signature.as_str()] {
            assert!(!chain.contains(material), "error chain leaked: {chain}");
            assert!(!debug.contains(material), "debug output leaked: {debug}");
        }
        let key_hex = hex::encode(fixture.signer.key.to_bytes());
        assert!(!chain.contains(&key_hex) && !debug.contains(&key_hex));
    }

    fn assert_staging_old_recovery(fixture: &SessionFixture) {
        assert_eq!(
            fs::read(fixture.staging_path.join("recovery.exe")).unwrap(),
            OLD_BYTES
        );
        assert!(fixture.staging_path.join("pending.json").is_file());
    }

    #[test]
    fn helper_run_prepares_replaces_commits_ready_trial_and_launches_normal_after_exit() {
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let before = snapshot(fixture.state_root.path());
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let authorized = fixture.authorize_for_run();
        let launches = Cell::new(0u32);
        let mut observed: Option<(PathBuf, PathBuf)> = None;
        let outcome = run_authorized_helper_full(
            authorized,
            &fixture.updater,
            TRIAL_TIMEOUT,
            || {},
            NORMAL_LAUNCH_WAIT,
            |target, directory| {
                assert!(
                    gate_available(&fixture),
                    "normal launch must happen only after the trial exited and the gate was released"
                );
                launches.set(launches.get() + 1);
                observed = Some((target.to_path_buf(), directory.to_path_buf()));
                Ok(())
            },
        )
        .unwrap();
        let HelperRunOutcome::Committed {
            receipt,
            normal_launch,
        } = outcome
        else {
            panic!("expected committed outcome, got {outcome:?}");
        };
        assert!(receipt);
        assert_eq!(normal_launch, NormalLaunch::Launched);
        assert_eq!(launches.get(), 1, "normal target must be launched once");
        assert_eq!(
            observed,
            Some((fixture.target_path.clone(), fixture.directory_path.clone())),
            "normal launch must target the verified image with the target directory as working directory"
        );
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert_eq!(
            fs::read(fixture.staging_path.join("replace-backup.exe")).unwrap(),
            OLD_BYTES
        );
        assert_staging_old_recovery(&fixture);
        assert!(fixture.staging_path.join("committed.json").is_file());
        assert!(!fixture.staging_path.join("commit.part").exists());
        assert_eq!(snapshot(fixture.state_root.path()), before);
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_waits_for_slow_committed_trial_exit_before_launch() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_slow_exit"]);
        fixture.persist(&[&fixture.feed]);
        let authorized = fixture.authorize_for_run();
        let launches = Cell::new(0u32);
        let started = Instant::now();
        let outcome = run_authorized_helper_full(
            authorized,
            &fixture.updater,
            Duration::from_secs(3),
            || {},
            Duration::from_secs(4),
            |_, _| {
                launches.set(launches.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        let HelperRunOutcome::Committed {
            receipt,
            normal_launch,
        } = outcome
        else {
            panic!("expected committed outcome, got {outcome:?}");
        };
        assert!(receipt);
        assert_eq!(normal_launch, NormalLaunch::Launched);
        assert_eq!(launches.get(), 1);
        assert!(
            started.elapsed() >= Duration::from_millis(1_000),
            "helper must wait for the trial to exit before launching the normal target"
        );
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_committed_trial_still_running_is_not_killed_or_launched() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_slow_exit"]);
        fixture.persist(&[&fixture.feed]);
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let authorized = fixture.authorize_for_run();
        let launches = Cell::new(0u32);
        let outcome = run_authorized_helper_full(
            authorized,
            &fixture.updater,
            Duration::from_secs(3),
            || {},
            Duration::from_millis(150),
            |_, _| {
                launches.set(launches.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        let HelperRunOutcome::Committed {
            receipt,
            normal_launch,
        } = outcome
        else {
            panic!("expected committed outcome, got {outcome:?}");
        };
        assert!(receipt);
        assert_eq!(normal_launch, NormalLaunch::TrialStillRunning);
        assert_eq!(launches.get(), 0, "must not launch while the trial runs");
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert!(fixture.staging_path.join("committed.json").is_file());
        assert!(
            !gate_available(&fixture),
            "the still-running trial keeps its inherited gate and is not terminated"
        );
        // The trial exits on its own timer, proving the helper did not kill it.
        wait_gate_available(&fixture);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
    }

    #[test]
    fn helper_run_committed_trial_nonzero_exit_does_not_launch() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_fail_after_receipt"]);
        fixture.persist(&[&fixture.feed]);
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let authorized = fixture.authorize_for_run();
        let launches = Cell::new(0u32);
        let outcome = run_authorized_helper_full(
            authorized,
            &fixture.updater,
            Duration::from_secs(3),
            || {},
            Duration::from_secs(3),
            |_, _| {
                launches.set(launches.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        let HelperRunOutcome::Committed {
            receipt,
            normal_launch,
        } = outcome
        else {
            panic!("expected committed outcome, got {outcome:?}");
        };
        assert!(receipt);
        assert_eq!(normal_launch, NormalLaunch::TrialExited(82));
        assert_eq!(launches.get(), 0);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert!(fixture.staging_path.join("committed.json").is_file());
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_launch_failure_after_commit_still_returns_committed() {
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let authorized = fixture.authorize_for_run();
        let launches = Cell::new(0u32);
        let outcome = run_authorized_helper_full(
            authorized,
            &fixture.updater,
            Duration::from_secs(3),
            || {},
            NORMAL_LAUNCH_WAIT,
            |_, _| {
                launches.set(launches.get() + 1);
                Err(WinUpdateError::Unavailable(
                    "synthetic normal launch failure",
                ))
            },
        )
        .unwrap();
        let HelperRunOutcome::Committed {
            receipt,
            normal_launch,
        } = outcome
        else {
            panic!("expected committed outcome, got {outcome:?}");
        };
        assert!(receipt);
        assert_eq!(normal_launch, NormalLaunch::Failed);
        assert_eq!(launches.get(), 1);
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert!(fixture.staging_path.join("committed.json").is_file());
        assert!(
            gate_available(&fixture),
            "the exclusive gate must already be released even when the normal launch fails"
        );
    }

    #[test]
    fn spawn_normal_target_passes_no_marker_no_handles_and_target_directory() {
        let root = user_tmpdir("harbor normal launch ");
        let target = root.path().join("normal-fixture.exe");
        compile_peer_fixture_mode(&target, &["normal_fixture"]);
        // An inheritable handle held by this process must not be inherited by the launch.
        // SAFETY: GetCurrentProcess returns a pseudo handle valid for duplication.
        let inheritable = inherit(unsafe { GetCurrentProcess() }, Some(SYNCHRONIZE)).unwrap();
        fs::write(
            root.path().join("probe-handle.txt"),
            (inheritable.as_raw_handle() as usize).to_string(),
        )
        .unwrap();
        super::super::peer::spawn_normal_target(&target, root.path()).unwrap();
        let report_path = root.path().join("normal-report.txt");
        let until = Instant::now() + Duration::from_secs(10);
        while !report_path.is_file() {
            assert!(
                Instant::now() < until,
                "normal fixture did not write a report"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let report = fs::read_to_string(&report_path).unwrap();
        assert!(report.contains("args=0\n"), "{report}");
        assert!(report.contains("probe_inherited=false\n"), "{report}");
        let expected = fs::canonicalize(root.path()).unwrap();
        let expected = expected.to_string_lossy();
        let expected = expected.strip_prefix(r"\\?\").unwrap_or(&expected);
        let observed = report
            .lines()
            .find_map(|line| line.strip_prefix("cwd="))
            .expect("report cwd");
        let observed_canonical = fs::canonicalize(observed).unwrap();
        let observed_text = observed_canonical.to_string_lossy();
        assert_eq!(
            observed_text
                .strip_prefix(r"\\?\")
                .unwrap_or(&observed_text),
            expected
        );
        drop(inheritable);

        // A non-executable target fails the normal launch without touching anything else.
        let broken = root.path().join("broken.exe");
        fs::write(&broken, b"not an executable").unwrap();
        let error = super::super::peer::spawn_normal_target(&broken, root.path()).unwrap_err();
        assert!(matches!(error, WinUpdateError::Win32 { .. }), "{error:?}");
    }

    #[test]
    fn helper_run_restores_after_rejected_failed_invalid_or_early_trial() {
        for (cfgs, expected) in [
            (&["trial_reject"][..], HelperStopReason::TrialRejected(3)),
            (&["trial_fail"][..], HelperStopReason::TrialFailed(4)),
            (
                &["trial_invalid_magic"][..],
                HelperStopReason::TrialInvalidStatus,
            ),
            (
                &["trial_mismatch_tx"][..],
                HelperStopReason::TrialInvalidStatus,
            ),
            (
                &["trial_mismatch_nonce"][..],
                HelperStopReason::TrialInvalidStatus,
            ),
            (&["trial_seq2"][..], HelperStopReason::TrialInvalidStatus),
            (
                &["trial_exit_early"][..],
                HelperStopReason::TrialExitedEarly(23),
            ),
        ] {
            let mut fixture = SessionFixture::with_trial_fixture(cfgs);
            fixture.persist(&[&fixture.feed]);
            let authorized = fixture.authorize_for_run();
            let launches = Cell::new(0u32);
            let outcome = run_authorized_helper_full(
                authorized,
                &fixture.updater,
                Duration::from_secs(3),
                || {},
                NORMAL_LAUNCH_WAIT,
                |_, _| {
                    launches.set(launches.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                launches.get(),
                0,
                "rollback must never launch the normal target: {cfgs:?}"
            );
            match outcome {
                HelperRunOutcome::Restored { reason, changed } => {
                    assert_eq!(reason, expected, "{cfgs:?}");
                    assert!(changed, "{cfgs:?}");
                }
                other => panic!("unexpected outcome for {cfgs:?}: {other:?}"),
            }
            assert_eq!(fs::read(&fixture.target_path).unwrap(), OLD_BYTES);
            assert_staging_old_recovery(&fixture);
            assert!(!fixture.staging_path.join("committed.json").exists());
            assert!(!fixture.staging_path.join("commit.part").exists());
            assert!(!fixture.staging_path.join("rollback.part").exists());
            wait_gate_available(&fixture);
        }
    }

    #[test]
    fn helper_run_retains_pending_while_trial_still_runs_at_timeout() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_silent"]);
        fixture.persist(&[&fixture.feed]);
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let authorized = fixture.authorize_for_run();
        let outcome = run_authorized_helper_with(
            authorized,
            &fixture.updater,
            Duration::from_millis(150),
            || {},
        )
        .unwrap();
        let HelperRunOutcome::RetainedPending {
            reason: HelperStopReason::TrialTimeout,
            trial: Some(trial),
        } = outcome
        else {
            panic!("expected retained pending timeout, got {outcome:?}");
        };
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert!(
            !gate_available(&fixture),
            "trial inherited gate must stay held"
        );
        assert_staging_old_recovery(&fixture);
        assert!(!fixture.staging_path.join("committed.json").exists());
        assert!(!fixture.staging_path.join("commit.part").exists());
        assert!(!fixture.staging_path.join("rollback.part").exists());
        assert_eq!(trial.wait(Duration::from_secs(4)).unwrap(), Some(82));
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_rejects_late_ready_after_timeout_without_commit() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_late"]);
        fixture.persist(&[&fixture.feed]);
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let authorized = fixture.authorize_for_run();
        let outcome = run_authorized_helper_with(
            authorized,
            &fixture.updater,
            Duration::from_millis(100),
            || {},
        )
        .unwrap();
        let HelperRunOutcome::RetainedPending {
            reason: HelperStopReason::TrialTimeout,
            trial: Some(trial),
        } = outcome
        else {
            panic!("expected retained pending timeout, got {outcome:?}");
        };
        assert_eq!(trial.wait(Duration::from_secs(4)).unwrap(), Some(82));
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert_staging_old_recovery(&fixture);
        assert!(!fixture.staging_path.join("committed.json").exists());
        assert!(!fixture.staging_path.join("commit.part").exists());
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_ready_trial_exited_before_commit_checks_never_commits() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_ready_exit_delay"]);
        fixture.persist(&[&fixture.feed]);
        let authorized = fixture.authorize_for_run();
        let outcome = run_authorized_helper_with(
            authorized,
            &fixture.updater,
            Duration::from_secs(3),
            || std::thread::sleep(Duration::from_millis(600)),
        )
        .unwrap();
        match outcome {
            HelperRunOutcome::Restored {
                reason: HelperStopReason::TrialExitedBeforeCommit(0),
                changed: true,
            } => {}
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(fs::read(&fixture.target_path).unwrap(), OLD_BYTES);
        assert_staging_old_recovery(&fixture);
        assert!(!fixture.staging_path.join("committed.json").exists());
        assert!(!fixture.staging_path.join("commit.part").exists());
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_authorization_failure_before_replace_leaves_old_intact() {
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let authorized = fixture.authorize_for_run();
        let now = test_now();
        let disabled = FeedSigner::disabled(2, now);
        let disabled_feed = fixture
            .signer
            .feed_with(&disabled, &fixture.signer.key, None);
        assert!(
            fixture
                .updater
                .record_fixture_observation(&[&disabled_feed], installed(), now)
                .unwrap()
                .is_none()
        );
        let before = snapshot(fixture.state_root.path());
        let candidate_bytes = fs::read(&fixture.candidate_path).unwrap();
        let outcome = run_authorized_helper(authorized, &fixture.updater).unwrap();
        match outcome {
            HelperRunOutcome::Restored {
                reason: HelperStopReason::Authorization,
                changed: false,
            } => {}
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(fs::read(&fixture.target_path).unwrap(), OLD_BYTES);
        assert_eq!(fs::read(&fixture.candidate_path).unwrap(), candidate_bytes);
        assert_staging_old_recovery(&fixture);
        assert!(!fixture.staging_path.join("replace-backup.exe").exists());
        assert!(!fixture.staging_path.join("committed.json").exists());
        assert_eq!(snapshot(fixture.state_root.path()), before);
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_commit_authorization_failure_retains_pending_while_trial_alive() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_short_receipt"]);
        fixture.persist(&[&fixture.feed]);
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let authorized = fixture.authorize_for_run();
        let now = test_now();
        let disabled = FeedSigner::disabled(2, now);
        let disabled_feed = fixture
            .signer
            .feed_with(&disabled, &fixture.signer.key, None);
        let state_root = fixture.state_root.path().to_path_buf();
        let updater = &fixture.updater;
        let mut after_state: Option<Vec<(PathBuf, Option<Vec<u8>>)>> = None;
        let outcome =
            run_authorized_helper_with(authorized, updater, Duration::from_secs(3), || {
                assert!(
                    updater
                        .record_fixture_observation(&[&disabled_feed], installed(), now)
                        .unwrap()
                        .is_none()
                );
                after_state = Some(snapshot(&state_root));
            })
            .unwrap();
        let HelperRunOutcome::RetainedPending {
            reason: HelperStopReason::CommitAuthorization,
            trial: Some(trial),
        } = outcome
        else {
            panic!("expected retained pending state, got {outcome:?}");
        };
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert_staging_old_recovery(&fixture);
        assert!(!fixture.staging_path.join("committed.json").exists());
        assert!(!fixture.staging_path.join("commit.part").exists());
        assert!(!fixture.staging_path.join("rollback.part").exists());
        assert_eq!(snapshot(&state_root), after_state.unwrap());
        assert_eq!(trial.wait(Duration::from_secs(4)).unwrap(), Some(82));
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_ambiguous_commit_intent_retains_without_rollback() {
        let mut fixture = SessionFixture::with_trial_fixture(&["trial_short_receipt"]);
        fixture.persist(&[&fixture.feed]);
        let new_bytes = fs::read(&fixture.candidate_path).unwrap();
        let staging_path = fixture.staging_path.clone();
        let authorized = fixture.authorize_for_run();
        let outcome = run_authorized_helper_with(
            authorized,
            &fixture.updater,
            Duration::from_secs(3),
            || {
                fs::write(staging_path.join("commit.part"), b"torn intent").unwrap();
            },
        )
        .unwrap();
        let HelperRunOutcome::Uncertain {
            reason: HelperStopReason::CommitAmbiguous,
            trial: Some(trial),
        } = outcome
        else {
            panic!("expected uncertain ambiguous commit, got {outcome:?}");
        };
        assert_eq!(trial.wait(Duration::from_secs(4)).unwrap(), Some(82));
        assert_eq!(fs::read(&fixture.target_path).unwrap(), new_bytes);
        assert_eq!(
            fs::read(fixture.staging_path.join("commit.part")).unwrap(),
            b"torn intent"
        );
        assert_staging_old_recovery(&fixture);
        assert!(!fixture.staging_path.join("committed.json").exists());
        assert!(!fixture.staging_path.join("rollback.part").exists());
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_prepare_rejects_tampered_target_candidate_or_recovery() {
        // Candidate bytes changed after admission: prepare fails before recovery/journal.
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let authorized = fixture.authorize_for_run();
        fs::write(&fixture.candidate_path, NEW_BYTES).unwrap();
        let error = failed_run(run_authorized_helper(authorized, &fixture.updater));
        assert!(
            matches!(
                error,
                HelperError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );
        assert_eq!(fs::read(&fixture.target_path).unwrap(), OLD_BYTES);
        assert!(!fixture.staging_path.join("pending.json").exists());
        assert!(!fixture.staging_path.join("recovery.exe").exists());
        wait_gate_available(&fixture);

        // Target bytes changed after admission.
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let authorized = fixture.authorize_for_run();
        let tampered = b"MZ tampered target bytes";
        fs::write(&fixture.target_path, tampered).unwrap();
        let error = failed_run(run_authorized_helper(authorized, &fixture.updater));
        assert!(
            matches!(
                error,
                HelperError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );
        assert_eq!(fs::read(&fixture.target_path).unwrap(), tampered);
        assert!(!fixture.staging_path.join("pending.json").exists());
        assert!(!fixture.staging_path.join("recovery.exe").exists());
        wait_gate_available(&fixture);

        // Same staged bytes under a new file identity.
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let authorized = fixture.authorize_for_run();
        let bytes = fs::read(&fixture.candidate_path).unwrap();
        let other = fixture.directory_path.join("other-candidate.exe");
        fs::write(&other, &bytes).unwrap();
        let replacement_id = identify_at(&other);
        assert_ne!(replacement_id.id, fixture.new.id);
        fs::remove_file(&fixture.candidate_path).unwrap();
        fs::rename(&other, &fixture.candidate_path).unwrap();
        let error = failed_run(run_authorized_helper(authorized, &fixture.updater));
        assert!(
            matches!(
                error,
                HelperError::Windows(WinUpdateError::UnsafePath { .. })
            ),
            "{error:?}"
        );
        assert_eq!(fs::read(&fixture.target_path).unwrap(), OLD_BYTES);
        assert!(!fixture.staging_path.join("pending.json").exists());
        assert!(!fixture.staging_path.join("recovery.exe").exists());
        wait_gate_available(&fixture);

        // Recovery path collision fails before journal or replacement.
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let authorized = fixture.authorize_for_run();
        fs::write(fixture.staging_path.join("recovery.exe"), b"collision").unwrap();
        let error = failed_run(run_authorized_helper(authorized, &fixture.updater));
        assert!(matches!(error, HelperError::Windows(_)), "{error:?}");
        assert_eq!(fs::read(&fixture.target_path).unwrap(), OLD_BYTES);
        assert_eq!(
            fs::read(fixture.staging_path.join("recovery.exe")).unwrap(),
            b"collision"
        );
        assert!(!fixture.staging_path.join("pending.json").exists());
        wait_gate_available(&fixture);
    }

    #[test]
    fn helper_run_rejects_old_exit_proof_that_does_not_match_control() {
        let mut fixture = SessionFixture::with_trial_fixture(&[]);
        fixture.persist(&[&fixture.feed]);
        let mut authorized = fixture.authorize_for_run();
        authorized.old_exit = OldExitConfirmed {
            transaction: [0x99; 16],
            old: fixture.old,
        };
        let error = failed_run(run_authorized_helper(authorized, &fixture.updater));
        assert!(matches!(error, HelperError::OldExitMismatch), "{error:?}");
        assert_eq!(fs::read(&fixture.target_path).unwrap(), OLD_BYTES);
        assert!(!fixture.staging_path.join("pending.json").exists());
        assert!(!fixture.staging_path.join("recovery.exe").exists());
        wait_gate_available(&fixture);
    }
}
