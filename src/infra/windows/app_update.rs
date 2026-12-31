//! Dormant Windows self-update entry points. These are not wired to application startup.

#[cfg_attr(
    test,
    allow(
        dead_code,
        reason = "private fixture helper is exercised by the integration target"
    )
)]
mod access;
#[allow(
    dead_code,
    reason = "bootstrap transport helpers are exercised by fixtures as well as startup routing"
)]
mod bootstrap;
mod error;
#[allow(
    dead_code,
    reason = "exclusive upgrade remains dormant; integration tests exercise it"
)]
mod gate;
#[allow(
    dead_code,
    reason = "retained helper fixture fields and methods are not all used by production entry"
)]
mod helper;
mod image;
// No inherited product handle is admitted until authenticated bootstrap exists.
#[allow(
    dead_code,
    reason = "only synthetic fixtures can construct process bindings"
)]
mod peer;
#[allow(
    dead_code,
    reason = "config-only preflight has no product startup or launch caller"
)]
mod preflight;
mod startup;
// The transaction has no product caller until authenticated bootstrap and legacy-process
// admission can be established. The integration target exercises the bound disk/process flow.
#[allow(dead_code, reason = "transaction deliberately has no product caller")]
mod transaction;
#[allow(
    dead_code,
    reason = "dormant trial helpers and proof accessors remain for fixtures and later slices"
)]
mod trial;

#[cfg_attr(
    test,
    allow(
        unused_imports,
        reason = "unit tests do not include the Windows fixture target"
    )
)]
pub use error::{OccupancyState, WinUpdateError};
pub use startup::{RecoveryNotice, UpdateInProgressNotice};
pub(crate) use trial::TrialCommitVerified;

use std::{
    cell::RefCell,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Seek},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use crate::services::app_update::{StagingArea, VerifiedHandoff};

use self::{
    access::User,
    bootstrap::{
        BootstrapError, Control, HelperChannels, HelperHandoff, HelperProgress, Kind, Role,
    },
    gate::{Exclusive, Gate, Shared},
    image::{Directory, Id, Image},
    peer::Child,
    preflight::{PinnedImage, PreflightError},
};

/// Fixed helper copy name inside the pinned staging directory. Never taken from a feed,
/// command line or environment value.
const HELPER_NAME: &str = "helper.exe";
/// Maximum time to wait for the helper readiness event and boot reply. Finite for every
/// wait call; never the `INFINITE` sentinel.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);

/// Internal staging capability. Only this module constructs it after the directory is pinned.
#[derive(Debug)]
pub(crate) struct StagingDirectory(Directory);

impl StagingDirectory {
    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }
}

#[derive(Debug)]
pub struct UpdateLayout {
    current: CurrentImage,
    staging: StagingArea,
    staging_path: PathBuf,
    staging_id: Id,
}

impl UpdateLayout {
    pub fn for_current_image() -> Result<Self, WinUpdateError> {
        let current = CurrentImage::read()?;
        let user = validate_current_image(&current)?;
        let staging_path = current.transaction_path();
        // Fixed per-EXE path. Never reuse an existing directory or infer that it's safe to
        // delete; unresolved or foreign material is preserved for inspection/recovery.
        user.create_private_directory(&staging_path)?;
        let directory = Directory::open(&staging_path)?;
        user.check_directory(&directory, true)?;
        if directory.id().volume != current.identity.id.volume
            || directory.id() == current.directory.id()
        {
            return Err(WinUpdateError::unsafe_path(&staging_path));
        }
        let staging_id = directory.id();
        let staging = StagingArea::from_windows_layout(StagingDirectory(directory));
        Ok(Self {
            current,
            staging,
            staging_path,
            staging_id,
        })
    }

    /// Read-only check that the current executable's location satisfies the same pinned
    /// NTFS, ACL, single-link and staging-volume requirements as [`Self::for_current_image`]
    /// without creating the staging directory. Used before offering signed updates so that
    /// confirmation never pre-creates writable state.
    pub fn probe_current_image() -> Result<(), WinUpdateError> {
        let current = CurrentImage::read()?;
        let _user = validate_current_image(&current)?;
        let staging_path = current.transaction_path();
        match fs::symlink_metadata(&staging_path) {
            Err(source) if source.raw_os_error() == Some(2) => Ok(()),
            Ok(_) => Err(WinUpdateError::invalid_state(&staging_path)),
            Err(source) => Err(WinUpdateError::io(&staging_path, source)),
        }
    }

    pub fn staging(&self) -> &StagingArea {
        &self.staging
    }
}

fn validate_current_image(current: &CurrentImage) -> Result<User, WinUpdateError> {
    let user = User::for_update()?;
    user.check_directory(&current.directory, false)?;
    let image = image::open(&current.path, FILE_SHARE_READ, false)?;
    user.check_file(&image, &current.path)?;
    Ok(user)
}

#[derive(Debug)]
struct CurrentImage {
    path: PathBuf,
    name: String,
    directory: Directory,
    identity: Image,
}

impl CurrentImage {
    fn read() -> Result<Self, WinUpdateError> {
        // The only source of a product target path; no CLI or journal path is accepted.
        let current = std::env::current_exe()
            .map_err(|source| WinUpdateError::win32_source("current_exe", source))?;
        let path = image::disk_path(&current)?;
        let (Some(parent), Some(name)) = (
            path.parent(),
            path.file_name().and_then(|name| name.to_str()),
        ) else {
            return Err(WinUpdateError::unsafe_path(&path));
        };
        if !image::valid_name(name) || !name.to_ascii_lowercase().ends_with(".exe") {
            return Err(WinUpdateError::unsafe_path(&path));
        }
        let name = name.to_owned();
        let directory = Directory::open(parent)?;
        let mut file = image::open(&path, FILE_SHARE_READ, false)?;
        let identity = image::identify(&mut file, &path)?;
        if identity.id.volume != directory.id().volume {
            return Err(WinUpdateError::unsafe_path(&path));
        }
        Ok(Self {
            path,
            name,
            directory,
            identity,
        })
    }

    fn transaction_path(&self) -> PathBuf {
        self.directory
            .path()
            .join(format!(".browser-harbor-update-{}", Gate::key(&self.name)))
    }
}

#[derive(Debug)]
enum OccupancyGate {
    Shared(Shared),
    Exclusive(Exclusive),
    Released,
}

/// Normal startup permit. A future caller must keep it through application shutdown as well
/// as taking the existing per-session guard before touching configuration. The occupied gate
/// remains here across failed handoff attempts (Shared before upgrade, Exclusive after a
/// successful upgrade) and is only transferred to a `HandoffController` on success.
#[derive(Debug)]
pub struct StartupOccupancy {
    image: CurrentImage,
    gate: OccupancyGate,
}

impl StartupOccupancy {
    /// Report which gate reservation this occupancy currently holds.
    pub fn state(&self) -> OccupancyState {
        match self.gate {
            OccupancyGate::Shared(_) => OccupancyState::Shared,
            OccupancyGate::Exclusive(_) => OccupancyState::Exclusive,
            OccupancyGate::Released => OccupancyState::Released,
        }
    }

    /// Test-only mirror of `begin_handoff` transferring the exclusive gate into a
    /// `HandoffController` (which leaves the startup occupancy released).
    #[cfg(test)]
    pub(crate) fn fixture_release_gate(&mut self) {
        self.gate = OccupancyGate::Released;
    }

    /// Test-only check that the retained gate handle still verifies against the pinned
    /// target directory and name.
    #[cfg(test)]
    pub(crate) fn fixture_gate_held(&self) -> bool {
        let gate = Gate::new(&self.image.directory, &self.image.name);
        match &self.gate {
            OccupancyGate::Shared(shared) => gate.verify_shared(shared).is_ok(),
            OccupancyGate::Exclusive(exclusive) => exclusive
                .recheck(&self.image.directory, &self.image.name)
                .is_ok(),
            OccupancyGate::Released => false,
        }
    }
}

#[derive(Debug)]
pub enum StartupDisposition {
    Normal {
        occupancy: Box<StartupOccupancy>,
        notice: Option<String>,
    },
    RecoveryRequired(RecoveryNotice),
    UpdateInProgress(UpdateInProgressNotice),
    ReadOnlyTrial(TrialSession),
    HandledTermination,
}

/// No instance can be constructed from a journal or command-line argument.
#[derive(Debug)]
pub struct TrialSession {
    _unavailable: std::convert::Infallible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffState {
    Accepted,
    Authorized,
    Aborted,
}

/// Parent-side handoff state after the helper acknowledged bootstrap. Owns the exclusive
/// gate reservation, the narrowed helper process handle and the private channels. This type
/// does not freeze configuration, close the UI, restore, replace or commit anything; callers
/// decide when to authorize the old process exit.
///
/// The helper is never terminated by this controller. Dropping the controller without an
/// authorized exit only signals `old_abort` best effort. If that signal fails, the helper
/// ignores it, or the OS fails to clean up, the helper can outlive the controller and keep
/// its inherited exclusive gate handle until it exits.
pub struct HandoffController {
    // Kept alive only to own the narrowed process handle until the controller drops.
    #[allow(
        dead_code,
        reason = "owned handle keeps the helper process reference alive"
    )]
    process: Child,
    channels: HelperChannels,
    // Kept alive to preserve the share=0 reservation for the controller lifetime.
    #[allow(dead_code, reason = "owned gate reservation must outlive the helper")]
    gate: Exclusive,
    // Owns the exact transaction/nonce/target/image ids accepted from the helper.
    #[allow(
        dead_code,
        reason = "accepted handoff identifiers are retained by the controller"
    )]
    control: Control,
    state: HandoffState,
}

impl HandoffController {
    /// Signal `old_frozen` so the helper may proceed after this process exits cleanly. Only
    /// valid once, while the accepted handoff has not been aborted and the helper process is
    /// still alive; a helper exit is reported as failure before any signal is set.
    pub fn authorize_old_exit(&mut self) -> Result<(), WinUpdateError> {
        match self.state {
            HandoffState::Accepted => {
                if let Some(code) = self.process.wait(Duration::ZERO)? {
                    return Err(WinUpdateError::HelperExited { code });
                }
                self.channels
                    .old_frozen()
                    .signal()
                    .map_err(map_bootstrap_error)?;
                self.state = HandoffState::Authorized;
                Ok(())
            }
            HandoffState::Authorized | HandoffState::Aborted => Err(WinUpdateError::HandoffState(
                "old exit cannot be authorized in the current handoff state",
            )),
        }
    }

    /// Signal `old_abort` if the old exit has not been authorized. Only sets the event
    /// (no file writes). Repeating abort after a successful abort is a no-op.
    pub fn abort(&mut self) -> Result<(), WinUpdateError> {
        match self.state {
            HandoffState::Accepted => {
                self.channels
                    .old_abort()
                    .signal()
                    .map_err(map_bootstrap_error)?;
                self.state = HandoffState::Aborted;
                Ok(())
            }
            HandoffState::Authorized => Err(WinUpdateError::HandoffState(
                "abort is not allowed after old exit was authorized",
            )),
            HandoffState::Aborted => Ok(()),
        }
    }
}

impl Drop for HandoffController {
    fn drop(&mut self) {
        if self.state == HandoffState::Accepted {
            // Best effort only; never panic in Drop. The helper is not terminated or awaited,
            // so signaling failure or helper failure to observe it can leave an orphan helper
            // holding its inherited gate handle until it exits.
            let _ = self.channels.old_abort().signal();
        }
    }
}

pub fn try_dispatch_startup() -> Result<StartupDisposition, WinUpdateError> {
    // There is no product IPC bootstrap yet. Never treat reserved helper/trial arguments
    // as a normal start; arguments cannot grant a capability.
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg.to_string_lossy().starts_with("--browser-harbor-update"))
    {
        return Err(WinUpdateError::Unavailable(
            "authenticated helper/trial bootstrap not connected",
        ));
    }
    let current = CurrentImage::read()?;
    let user = User::for_update()?;
    user.check_directory(&current.directory, false)?;
    let gate = Gate::new(&current.directory, &current.name);
    let Some(shared) = gate.shared()? else {
        let outcome = {
            let context = startup::StartupContext {
                path: &current.path,
                name: &current.name,
                directory: &current.directory,
                user: &user,
            };
            startup::classify_busy_gate(&context)
        };
        return Ok(match outcome {
            startup::BusyGateOutcome::ExistingInstance => StartupDisposition::HandledTermination,
            startup::BusyGateOutcome::UpdateInProgress(notice) => {
                StartupDisposition::UpdateInProgress(notice)
            }
        });
    };
    let outcome = {
        let context = startup::StartupContext {
            path: &current.path,
            name: &current.name,
            directory: &current.directory,
            user: &user,
        };
        startup::classify_with_shared_gate(&context)
    };
    match outcome {
        startup::SharedGateOutcome::Normal { notice } => Ok(StartupDisposition::Normal {
            occupancy: Box::new(StartupOccupancy {
                image: current,
                gate: OccupancyGate::Shared(shared),
            }),
            notice,
        }),
        startup::SharedGateOutcome::RecoveryRequired(notice) => {
            drop(shared);
            Ok(StartupDisposition::RecoveryRequired(notice))
        }
    }
}

/// Outcome of the normal-startup gate check for the application window.
#[derive(Debug)]
pub enum NormalStartup {
    /// Normal window allowed; retain this occupancy for the process lifetime.
    Occupied(Box<StartupOccupancy>),
    /// Normal window allowed with a startup notice (for example an unfinished previous
    /// update that fell back to the old version, or incomplete staging cleanup).
    OccupiedWithNotice(Box<StartupOccupancy>, String),
    /// Normal window allowed without signed self-update (unsupported/read-only location or
    /// unavailable gate); only manual release links remain.
    UpdateUnavailable,
    /// Another process holds the exclusive gate or the existing window has focus.
    FocusExisting,
    /// Existing transaction state must not be run over; show the native recovery notice
    /// before any config or graphics work and exit.
    RecoveryRequired(RecoveryNotice),
    /// The exclusive update gate is held by a helper, trial or handoff; show the native
    /// in-progress notice and exit without killing or loading config.
    UpdateInProgress(UpdateInProgressNotice),
}

/// Runs the normal-startup gate before `main` touches single-instance, graphics or config.
pub fn prepare_normal_startup() -> NormalStartup {
    classify_normal_startup(try_dispatch_startup())
}

/// Classify the startup gate result without loading config or graphics. Only unknown
/// transaction state is fatal; unsupported locations cannot offer signed updates but must
/// still start the normal window.
pub fn classify_normal_startup(
    result: Result<StartupDisposition, WinUpdateError>,
) -> NormalStartup {
    match result {
        Ok(StartupDisposition::Normal { occupancy, notice }) => match notice {
            Some(notice) => NormalStartup::OccupiedWithNotice(occupancy, notice),
            None => NormalStartup::Occupied(occupancy),
        },
        Ok(StartupDisposition::RecoveryRequired(notice)) => NormalStartup::RecoveryRequired(notice),
        Ok(StartupDisposition::UpdateInProgress(notice)) => NormalStartup::UpdateInProgress(notice),
        Ok(StartupDisposition::ReadOnlyTrial(_)) => NormalStartup::UpdateUnavailable,
        Ok(StartupDisposition::HandledTermination) => NormalStartup::FocusExisting,
        Err(WinUpdateError::InvalidState { path }) => {
            NormalStartup::RecoveryRequired(RecoveryNotice::unresolved_path(&path))
        }
        Err(_) => NormalStartup::UpdateUnavailable,
    }
}

#[cfg(test)]
const FIXTURE_TARGET_NAME: &str = "Browser Harbor fixture.exe";

/// Test-only synthetic startup occupancy in a temporary directory. Production builds never
/// include this constructor.
#[cfg(test)]
fn normalized_test_root(root: &Path) -> Result<PathBuf, WinUpdateError> {
    let canonical = fs::canonicalize(root).map_err(|source| WinUpdateError::io(root, source))?;
    let text = canonical.to_string_lossy();
    Ok(PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text)))
}

#[cfg(test)]
pub(crate) fn fixture_startup_occupancy(root: &Path) -> Result<StartupOccupancy, WinUpdateError> {
    let root = normalized_test_root(root)?;
    let root = root.as_path();
    let directory = Directory::open(root)?;
    let target = root.join(FIXTURE_TARGET_NAME);
    if !target.exists() {
        fs::write(&target, b"MZ fixture old Browser Harbor image")
            .map_err(|source| WinUpdateError::io(&target, source))?;
    }
    let mut file = image::open(&target, FILE_SHARE_READ, false)?;
    let identity = image::identify(&mut file, &target)?;
    let gate = Gate::new(&directory, FIXTURE_TARGET_NAME);
    let Some(shared) = gate.shared()? else {
        return Err(WinUpdateError::GateBusy {
            state: OccupancyState::Released,
        });
    };
    Ok(StartupOccupancy {
        image: CurrentImage {
            path: target,
            name: FIXTURE_TARGET_NAME.to_owned(),
            directory: Directory::open(root)?,
            identity,
        },
        gate: OccupancyGate::Shared(shared),
    })
}

/// Test-only synthetic layout bound to a temporary directory. Production builds never
/// include this constructor.
#[cfg(test)]
pub(crate) fn fixture_layout(root: &Path) -> Result<UpdateLayout, WinUpdateError> {
    let root = normalized_test_root(root)?;
    let root = root.as_path();
    let directory = Directory::open(root)?;
    let target = root.join(FIXTURE_TARGET_NAME);
    if !target.exists() {
        fs::write(&target, b"MZ fixture old Browser Harbor image")
            .map_err(|source| WinUpdateError::io(&target, source))?;
    }
    let mut file = image::open(&target, FILE_SHARE_READ, false)?;
    let identity = image::identify(&mut file, &target)?;
    let staging_path = root.join(format!(
        ".browser-harbor-update-{}",
        Gate::key(FIXTURE_TARGET_NAME)
    ));
    if !staging_path.exists() {
        fs::create_dir(&staging_path)
            .map_err(|source| WinUpdateError::io(&staging_path, source))?;
    }
    let staging_directory = Directory::open(&staging_path)?;
    let staging_id = staging_directory.id();
    Ok(UpdateLayout {
        current: CurrentImage {
            path: target,
            name: FIXTURE_TARGET_NAME.to_owned(),
            directory,
            identity,
        },
        staging: StagingArea::from_windows_layout(StagingDirectory(staging_directory)),
        staging_path,
        staging_id,
    })
}

/// Candidate and signed feed expectations already verified by the updater service. Built
/// only from `VerifiedHandoff` in production; internal functions receive it for testing.
struct HandoffExpectation<'a> {
    asset_name: &'a str,
    staged_path: &'a Path,
    size: u64,
    sha256: &'a [u8; 32],
    signed_feed: &'a [u8],
}

/// Start the old-process -> helper handoff from an already occupied normal-startup gate.
/// Borrows the startup occupancy, verifies the layout, staging and staged candidate again,
/// upgrades the shared reservation to the exclusive gate without fallback/downgrade, copies
/// the verified old EXE into `staging/helper.exe`, launches the helper through the bootstrap
/// channel machinery and waits up to 10 seconds for a matching `BootAccepted` reply.
///
/// A failed attempt leaves the safe reservation in `occupancy`: Shared before the upgrade or
/// when the upgrade was vetoed and a shared reservation could be reacquired, Exclusive after
/// an upgrade followed by any copy/launch/handshake failure. Success transfers the exclusive
/// gate to the returned `HandoffController` and leaves `occupancy` Released.
pub fn begin_handoff(
    occupancy: &mut StartupOccupancy,
    layout: &UpdateLayout,
    verified: VerifiedHandoff,
) -> Result<HandoffController, WinUpdateError> {
    let candidate = verified.candidate();
    let expectation = HandoffExpectation {
        asset_name: candidate.asset_name(),
        staged_path: verified.staged_path(),
        size: candidate.size(),
        sha256: candidate.sha256(),
        signed_feed: candidate.signed_feed(),
    };
    let current = CurrentImage::read()?;
    begin_handoff_verified(occupancy, layout, &current, &expectation)
}

fn begin_handoff_verified(
    occupancy: &mut StartupOccupancy,
    layout: &UpdateLayout,
    current: &CurrentImage,
    expectation: &HandoffExpectation<'_>,
) -> Result<HandoffController, WinUpdateError> {
    let user = User::for_update()?;
    let (staging, candidate) = validate_handoff(&user, layout, occupancy, current, expectation)?;
    let gate = Gate::new(&layout.current.directory, &layout.current.name);
    ensure_exclusive_occupancy(occupancy, &gate)?;
    let exclusive = match &occupancy.gate {
        OccupancyGate::Exclusive(exclusive) => exclusive,
        _ => {
            return Err(WinUpdateError::HandoffState(
                "startup occupancy did not retain the exclusive gate",
            ));
        }
    };
    exclusive.recheck(&layout.current.directory, &layout.current.name)?;

    let transaction = random_bytes::<16>()?;
    let nonce = random_nonce()?;
    let target = layout
        .current
        .path
        .to_str()
        .ok_or_else(|| WinUpdateError::unsafe_path(&layout.current.path))?
        .to_owned();
    let feed_len = u32::try_from(expectation.signed_feed.len())
        .map_err(|_| WinUpdateError::Handoff("signed feed length is out of range"))?;
    let control = Control {
        schema: bootstrap::CONTROL_SCHEMA,
        role: Role::Helper,
        transaction,
        nonce,
        target,
        old: layout.current.identity,
        new: candidate,
        feed_len,
    };
    let channels = HelperChannels::create().map_err(map_bootstrap_error)?;
    channels
        .publish(&control, expectation.signed_feed)
        .map_err(map_bootstrap_error)?;
    let pinned = copy_verified_helper(
        &user,
        &layout.current.path,
        layout.current.identity,
        &staging,
    )?;
    let handoff = channels
        .launch_helper(&pinned, exclusive)
        .map_err(map_bootstrap_error)?;
    drop(pinned);
    drop(staging);
    accept_helper(handoff, occupancy, control, HANDOFF_TIMEOUT)
}

/// Upgrade the occupancy's shared reservation to the exclusive gate, or keep an already
/// exclusive reservation. On veto or upgrade error the old process keeps a safe reservation:
/// Shared is reacquired when possible; if an unrelated exclusive holder prevents reacquire,
/// occupancy is Released and the typed error reports that state.
fn ensure_exclusive_occupancy(
    occupancy: &mut StartupOccupancy,
    gate: &Gate,
) -> Result<(), WinUpdateError> {
    upgrade_occupancy(occupancy, gate, |gate, shared| gate.upgrade(shared))
}

fn upgrade_occupancy(
    occupancy: &mut StartupOccupancy,
    gate: &Gate,
    upgrade: impl FnOnce(&Gate, Shared) -> Result<Option<Exclusive>, WinUpdateError>,
) -> Result<(), WinUpdateError> {
    match std::mem::replace(&mut occupancy.gate, OccupancyGate::Released) {
        OccupancyGate::Exclusive(exclusive) => {
            occupancy.gate = OccupancyGate::Exclusive(exclusive);
            Ok(())
        }
        OccupancyGate::Shared(shared) => match upgrade(gate, shared) {
            Ok(Some(exclusive)) => {
                occupancy.gate = OccupancyGate::Exclusive(exclusive);
                Ok(())
            }
            Ok(None) => Err(restore_shared_after_failed_upgrade(occupancy, gate)),
            Err(error) => match gate.shared() {
                Ok(Some(shared)) => {
                    occupancy.gate = OccupancyGate::Shared(shared);
                    Err(error)
                }
                Ok(None) => Err(WinUpdateError::GateBusy {
                    state: OccupancyState::Released,
                }),
                Err(reacquire) => Err(reacquire),
            },
        },
        OccupancyGate::Released => Err(WinUpdateError::HandoffState(
            "startup occupancy holds no gate reservation",
        )),
    }
}

fn restore_shared_after_failed_upgrade(
    occupancy: &mut StartupOccupancy,
    gate: &Gate,
) -> WinUpdateError {
    match gate.shared() {
        Ok(Some(shared)) => {
            occupancy.gate = OccupancyGate::Shared(shared);
            WinUpdateError::GateBusy {
                state: OccupancyState::Shared,
            }
        }
        Ok(None) => WinUpdateError::GateBusy {
            state: OccupancyState::Released,
        },
        Err(error) => error,
    }
}

/// Revalidate the current executable, layout, staging directory, staged candidate and
/// occupancy baseline before any gate upgrade or helper file creation. Returns the pinned
/// staging directory and the observed candidate image.
fn validate_handoff(
    user: &User,
    layout: &UpdateLayout,
    occupancy: &StartupOccupancy,
    current: &CurrentImage,
    expectation: &HandoffExpectation<'_>,
) -> Result<(Directory, Image), WinUpdateError> {
    layout.current.directory.recheck()?;
    occupancy.image.directory.recheck()?;
    if current.identity != layout.current.identity
        || current.directory.id() != layout.current.directory.id()
        || current.path != layout.current.path
        || current.name != layout.current.name
        || current.directory.path() != layout.current.directory.path()
    {
        return Err(WinUpdateError::unsafe_path(&layout.current.path));
    }
    if occupancy.image.identity != layout.current.identity
        || occupancy.image.directory.id() != layout.current.directory.id()
        || occupancy.image.path != layout.current.path
        || occupancy.image.name != layout.current.name
        || occupancy.image.directory.path() != layout.current.directory.path()
    {
        return Err(WinUpdateError::unsafe_path(&layout.current.path));
    }
    let target_name = layout
        .current
        .path
        .file_name()
        .and_then(|name| name.to_str());
    if target_name != Some(layout.current.name.as_str())
        || !image::valid_name(&layout.current.name)
        || !layout.current.name.to_ascii_lowercase().ends_with(".exe")
        || layout.current.path.to_str().is_none()
    {
        return Err(WinUpdateError::unsafe_path(&layout.current.path));
    }
    let gate = Gate::new(&layout.current.directory, &layout.current.name);
    match &occupancy.gate {
        OccupancyGate::Shared(shared) => gate.verify_shared(shared)?,
        OccupancyGate::Exclusive(exclusive) => {
            exclusive.recheck(&layout.current.directory, &layout.current.name)?;
        }
        OccupancyGate::Released => {
            return Err(WinUpdateError::HandoffState(
                "startup occupancy holds no gate reservation",
            ));
        }
    }

    let staging = Directory::open(&layout.staging_path)?;
    if staging.path() != layout.staging_path.as_path()
        || staging.id() != layout.staging_id
        || staging.id().volume != layout.current.identity.id.volume
    {
        return Err(WinUpdateError::unsafe_path(&layout.staging_path));
    }
    user.check_directory(&staging, true)?;

    if !image::valid_name(expectation.asset_name)
        || !expectation
            .asset_name
            .to_ascii_lowercase()
            .ends_with(".exe")
        || expectation.asset_name.eq_ignore_ascii_case(HELPER_NAME)
    {
        return Err(WinUpdateError::unsafe_path(&layout.staging_path));
    }
    let staged = layout.staging_path.join(expectation.asset_name);
    if staged.as_os_str() != expectation.staged_path.as_os_str() {
        return Err(WinUpdateError::unsafe_path(&staged));
    }
    let mut file = image::open(&staged, FILE_SHARE_READ, false)?;
    user.check_file(&file, &staged)?;
    let observed = image::identify(&mut file, &staged)?;
    if observed.id.volume != layout.current.identity.id.volume
        || observed.id == layout.current.identity.id
        || observed.len != expectation.size
        || observed.digest != *expectation.sha256
    {
        return Err(WinUpdateError::unsafe_path(&staged));
    }
    if expectation.signed_feed.is_empty() || expectation.signed_feed.len() > bootstrap::FEED_LEN {
        return Err(WinUpdateError::Handoff(
            "signed feed length is out of range for the helper control",
        ));
    }
    Ok((staging, observed))
}

/// Copy the reverified old executable into the pinned staging directory as the fixed
/// `helper.exe` using exclusive creation, flush it, re-identify it and require the old
/// length and SHA-256 (the copy has a new file id). An existing helper path is never
/// overwritten. The returned pinned image holds the file write-denied through launch.
fn copy_verified_helper<'a>(
    user: &User,
    current_path: &Path,
    current: Image,
    staging: &'a Directory,
) -> Result<PinnedImage<'a>, WinUpdateError> {
    staging.recheck()?;
    user.check_directory(staging, true)?;
    let mut source = image::open(current_path, FILE_SHARE_READ, false)?;
    user.check_file(&source, current_path)?;
    if image::identify(&mut source, current_path)? != current {
        return Err(WinUpdateError::unsafe_path(current_path));
    }
    let helper_path = staging.path().join(HELPER_NAME);
    let mut helper = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&helper_path)
        .map_err(|source| {
            if source.kind() == io::ErrorKind::AlreadyExists
                || matches!(source.raw_os_error(), Some(80) | Some(183))
            {
                WinUpdateError::invalid_state(&helper_path)
            } else {
                WinUpdateError::io(&helper_path, source)
            }
        })?;
    source
        .rewind()
        .map_err(|error| WinUpdateError::io(current_path, error))?;
    io::copy(&mut source, &mut helper).map_err(|error| WinUpdateError::io(&helper_path, error))?;
    helper
        .sync_all()
        .map_err(|error| WinUpdateError::io(&helper_path, error))?;
    let helper_image = image::identify(&mut helper, &helper_path)?;
    if helper_image.id.volume != current.id.volume
        || helper_image.id == current.id
        || helper_image.len != current.len
        || helper_image.digest != current.digest
    {
        return Err(WinUpdateError::unsafe_path(&helper_path));
    }
    user.check_file(&helper, &helper_path)?;
    drop(helper);
    drop(source);
    let pinned =
        PinnedImage::open(staging, HELPER_NAME, helper_image).map_err(map_preflight_error)?;
    let pinned_image = pinned.image();
    if pinned_image.id.volume != current.id.volume
        || pinned_image.len != current.len
        || pinned_image.digest != current.digest
    {
        return Err(WinUpdateError::unsafe_path(&helper_path));
    }
    Ok(pinned)
}

fn random_bytes<const N: usize>() -> Result<[u8; N], WinUpdateError> {
    image::random_bytes::<N>()
        .map_err(|()| WinUpdateError::Handoff("cannot generate handoff identifiers"))
}

fn random_nonce() -> Result<[u8; 16], WinUpdateError> {
    for _ in 0..8 {
        let nonce = image::random_bytes::<16>()
            .map_err(|()| WinUpdateError::Handoff("cannot generate handoff identifiers"))?;
        if nonce.iter().any(|&byte| byte != 0) {
            return Ok(nonce);
        }
    }
    Err(WinUpdateError::Handoff(
        "cannot generate a nonzero handoff nonce",
    ))
}

/// Wait for the helper boot reply and convert it into controller state or a typed error.
/// Any failure after a helper process was launched signals `old_abort` best effort and leaves
/// the exclusive gate in `occupancy` for the still-running old process. On success the
/// exclusive gate is moved from `occupancy` into the returned controller. The helper is never
/// terminated; if abort signaling or helper cleanup fails, the helper may remain alive
/// holding its inherited gate handle until it exits.
fn accept_helper(
    handoff: HelperHandoff,
    occupancy: &mut StartupOccupancy,
    control: Control,
    timeout: Duration,
) -> Result<HandoffController, WinUpdateError> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(WinUpdateError::HandoffTimeout)?;
    match wait_boot_accepted(&handoff.process, &handoff.channels, &control, deadline) {
        Ok(()) => {
            let gate = match std::mem::replace(&mut occupancy.gate, OccupancyGate::Released) {
                OccupancyGate::Exclusive(gate) => gate,
                other => {
                    occupancy.gate = other;
                    let _ = handoff.channels.old_abort().signal();
                    return Err(WinUpdateError::HandoffState(
                        "accepted handoff requires exclusive occupancy",
                    ));
                }
            };
            Ok(HandoffController {
                process: handoff.process,
                channels: handoff.channels,
                gate,
                control,
                state: HandoffState::Accepted,
            })
        }
        Err(error) => {
            let _ = handoff.channels.old_abort().signal();
            Err(error)
        }
    }
}

fn wait_boot_accepted(
    process: &Child,
    channels: &HelperChannels,
    control: &Control,
    deadline: Instant,
) -> Result<(), WinUpdateError> {
    match bootstrap::wait_helper_progress(process, channels.helper_ready(), deadline)
        .map_err(map_bootstrap_error)?
    {
        HelperProgress::Exited(code) => return Err(WinUpdateError::HelperExited { code }),
        HelperProgress::Ready => (),
    }
    // Exit prefers failure both before and after reading the reply.
    if let Some(code) = process.wait(Duration::ZERO)? {
        return Err(WinUpdateError::HelperExited { code });
    }
    let frame = bootstrap::read_helper_reply(channels.reply(), control.transaction, control.nonce)
        .map_err(map_bootstrap_error)?;
    if let Some(code) = process.wait(Duration::ZERO)? {
        return Err(WinUpdateError::HelperExited { code });
    }
    if Instant::now() >= deadline {
        return Err(WinUpdateError::HandoffTimeout);
    }
    match frame.kind {
        Kind::BootAccepted if frame.code == 0 => Ok(()),
        Kind::BootRejected => Err(WinUpdateError::HandoffRejected { code: frame.code }),
        _ => Err(WinUpdateError::HandshakeInvalid),
    }
}

fn map_bootstrap_error(error: BootstrapError) -> WinUpdateError {
    match error {
        BootstrapError::Timeout => WinUpdateError::HandoffTimeout,
        BootstrapError::Windows(error) => error,
        BootstrapError::FrameMagic
        | BootstrapError::FrameProtocol
        | BootstrapError::FrameRole
        | BootstrapError::FrameKind
        | BootstrapError::FrameRoleKind
        | BootstrapError::FrameCode
        | BootstrapError::FrameSequence
        | BootstrapError::FrameReserved
        | BootstrapError::FrameLength
        | BootstrapError::FrameMismatch => WinUpdateError::HandshakeInvalid,
        _ => WinUpdateError::Handoff("bootstrap transport or control encoding failed"),
    }
}

fn map_preflight_error(error: PreflightError) -> WinUpdateError {
    match error {
        PreflightError::Windows(error) => error,
        _ => WinUpdateError::HandshakeInvalid,
    }
}

/// How a process should be routed before normal startup touches the single-instance guard,
/// configuration or graphics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupRoute {
    Normal,
    Helper,
    Trial,
}

/// Classifies process arguments (excluding the program name) before any normal startup work.
///
/// Only an exact `--browser-harbor-update-bootstrap-v1` first argument followed by exactly 8
/// (Helper) or 6 (Trial) distinct canonical positive decimal locators selects a bootstrap
/// mode. Any malformed or misplaced argument starting with the reserved
/// `--browser-harbor-update` prefix fails closed instead of falling back to a normal window.
pub fn classify_startup_arguments<I>(args: I) -> Result<StartupRoute, WinUpdateError>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    if args.first().and_then(|arg| arg.to_str()) == Some(bootstrap::BOOTSTRAP_MARKER) {
        return bootstrap::Slots::parse(args)
            .map(|slots| match slots {
                bootstrap::Slots::Helper(_) => StartupRoute::Helper,
                bootstrap::Slots::Trial(_) => StartupRoute::Trial,
            })
            .map_err(|_| WinUpdateError::InvalidBootstrap);
    }
    if args
        .iter()
        .any(|arg| arg.to_string_lossy().starts_with("--browser-harbor-update"))
    {
        return Err(WinUpdateError::InvalidBootstrap);
    }
    Ok(StartupRoute::Normal)
}

/// Helper process exit status. Only a verified durable commit returns 0; a safe restore,
/// retained/unconfirmed state, uncertain rollback, admission failure or missing product keys
/// all return a nonzero code so the helper never looks successful without a commit record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperExit {
    Committed,
    Restored,
    RetainedPending,
    Uncertain,
    Failed,
    Unavailable,
}

impl HelperExit {
    const fn code(self) -> u8 {
        match self {
            Self::Committed => 0,
            Self::Restored
            | Self::RetainedPending
            | Self::Uncertain
            | Self::Failed
            | Self::Unavailable => 1,
        }
    }
}

/// Product helper entry: admit inherited bootstrap handles, wait for the old process to exit,
/// replace/launch trial/commit as authorized. There is no UI and no output of secrets or paths.
pub fn run_helper_entry<I>(args: I) -> u8
where
    I: IntoIterator<Item = OsString>,
{
    let Some(keys) = crate::services::app_update::product_keys() else {
        return HelperExit::Unavailable.code();
    };
    let Ok(updater) = crate::services::app_update::AppUpdater::new(keys) else {
        return HelperExit::Failed.code();
    };
    let Ok(authorized) = helper::run_helper_bootstrap(args, &updater) else {
        return HelperExit::Failed.code();
    };
    let exit = match helper::run_authorized_helper(authorized, &updater) {
        Ok(helper::HelperRunOutcome::Committed { .. }) => HelperExit::Committed,
        Ok(helper::HelperRunOutcome::Restored { .. }) => HelperExit::Restored,
        Ok(helper::HelperRunOutcome::RetainedPending { .. }) => HelperExit::RetainedPending,
        Ok(helper::HelperRunOutcome::Uncertain { .. }) => HelperExit::Uncertain,
        Err(_) => HelperExit::Failed,
    };
    exit.code()
}

/// Crate-internal trial control facade used by the trial startup/UI module. The status
/// reporter is one-shot behind a shared cell so early rejections, ready/failed reports and
/// run completion can never signal `trial_status` twice.
#[derive(Clone)]
pub(crate) struct TrialControl {
    inner: Rc<RefCell<TrialControlInner>>,
}

struct TrialControlInner {
    reporter: Option<trial::TrialReporter>,
    waiter: Option<trial::TrialCommitWaiter>,
    #[cfg(test)]
    fixture: Option<FixtureControl>,
}

#[cfg(test)]
struct FixtureControl {
    ready: bool,
    outcome: Option<TrialCommitOutcome>,
}

#[derive(Debug)]
pub(crate) enum TrialCommitOutcome {
    Pending,
    Verified(Box<TrialCommitVerified>),
    Unconfirmed(TrialUnconfirmedReason),
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrialUnconfirmedReason {
    HelperExited(u32),
    Deadline,
}

impl TrialControl {
    pub(crate) fn admit<I>(args: I) -> Result<Self, WinUpdateError>
    where
        I: IntoIterator<Item = OsString>,
    {
        let admitted = trial::admit_trial_bootstrap(args).map_err(map_trial_error)?;
        let (reporter, waiter) = admitted.into_parts();
        Ok(Self {
            inner: Rc::new(RefCell::new(TrialControlInner {
                reporter: Some(reporter),
                waiter: Some(waiter),
                #[cfg(test)]
                fixture: None,
            })),
        })
    }

    fn with_inner<R>(&self, update: impl FnOnce(&mut TrialControlInner) -> R) -> Option<R> {
        let mut guard = self.inner.try_borrow_mut().ok()?;
        Some(update(&mut guard))
    }

    pub(crate) fn reject_instance_occupied(&self) {
        self.reject(trial::TRIAL_REJECT_INSTANCE_OCCUPIED);
    }

    pub(crate) fn reject_config_rejected(&self) {
        self.reject(trial::TRIAL_REJECT_CONFIG_REJECTED);
    }

    pub(crate) fn reject_graphics_unavailable(&self) {
        self.reject(trial::TRIAL_REJECT_GRAPHICS_UNAVAILABLE);
    }

    fn reject(&self, code: u8) {
        let _ = self.with_inner(|inner| {
            if let Some(reporter) = inner.reporter.take() {
                let _ = reporter.rejected(code);
            }
        });
    }

    pub(crate) fn report_ready(&self) -> bool {
        self.with_inner(|inner| {
            #[cfg(test)]
            if let Some(fixture) = inner.fixture.as_mut() {
                return std::mem::take(&mut fixture.ready);
            }
            match inner.reporter.take() {
                Some(reporter) => reporter.ready().is_ok(),
                None => false,
            }
        })
        .unwrap_or(false)
    }

    fn fail(&self, code: u8) {
        let _ = self.with_inner(|inner| {
            if let Some(reporter) = inner.reporter.take() {
                let _ = reporter.failed(code);
            }
        });
    }

    pub(crate) fn fail_device_lost(&self) {
        self.fail(trial::TRIAL_FAIL_DEVICE_LOST);
    }

    pub(crate) fn fail_uncaptured_error(&self) {
        self.fail(trial::TRIAL_FAIL_UNCAPTURED_ERROR);
    }

    pub(crate) fn fail_deadline(&self) {
        self.fail(trial::TRIAL_FAIL_DEADLINE);
    }

    pub(crate) fn try_poll_commit(&self, deadline: Instant) -> TrialCommitOutcome {
        self.with_inner(|inner| {
            #[cfg(test)]
            if let Some(fixture) = inner.fixture.as_mut() {
                return if fixture.ready {
                    TrialCommitOutcome::Pending
                } else {
                    fixture
                        .outcome
                        .take()
                        .unwrap_or(TrialCommitOutcome::Pending)
                };
            }
            let Some(waiter) = inner.waiter.as_mut() else {
                return TrialCommitOutcome::Pending;
            };
            match waiter.try_poll_commit(deadline) {
                None => TrialCommitOutcome::Pending,
                Some(trial::TrialCommitPoll::Verified(proof)) => {
                    TrialCommitOutcome::Verified(proof)
                }
                Some(trial::TrialCommitPoll::Unconfirmed(
                    trial::TrialUnconfirmed::HelperExited(code),
                )) => TrialCommitOutcome::Unconfirmed(TrialUnconfirmedReason::HelperExited(code)),
                Some(trial::TrialCommitPoll::Unconfirmed(trial::TrialUnconfirmed::Deadline)) => {
                    TrialCommitOutcome::Unconfirmed(TrialUnconfirmedReason::Deadline)
                }
                Some(trial::TrialCommitPoll::Invalid(_)) => TrialCommitOutcome::Invalid,
            }
        })
        .unwrap_or(TrialCommitOutcome::Invalid)
    }

    #[cfg(test)]
    fn fixture_reporter(reporter: trial::TrialReporter) -> Self {
        Self {
            inner: Rc::new(RefCell::new(TrialControlInner {
                reporter: Some(reporter),
                waiter: None,
                fixture: None,
            })),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_scripted(outcome: TrialCommitOutcome) -> Self {
        Self {
            inner: Rc::new(RefCell::new(TrialControlInner {
                reporter: None,
                waiter: None,
                fixture: Some(FixtureControl {
                    ready: true,
                    outcome: Some(outcome),
                }),
            })),
        }
    }
}

fn map_trial_error(error: trial::TrialError) -> WinUpdateError {
    match error {
        trial::TrialError::Bootstrap(error) => map_bootstrap_error(error),
        trial::TrialError::Windows(error) => error,
        _ => WinUpdateError::HandshakeInvalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::app_update::StagingArea;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, GetLastError},
        System::{
            Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx},
            Threading::{GetProcessId, TerminateProcess},
        },
    };

    const FIXTURE_TARGET: &str = "synthetic target.exe";
    const OLD_IMAGE: &[u8] = b"MZ synthetic old Browser Harbor image";
    const NEW_IMAGE: &[u8] = b"MZ synthetic new Browser Harbor image";
    const UNKNOWN_IMAGE: &[u8] = b"MZ unknown file must not be overwritten";

    fn test_base() -> PathBuf {
        let base = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let canonical = std::fs::canonicalize(&base).unwrap_or(base);
        let text = canonical.to_string_lossy();
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
    }

    fn test_tempdir(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(test_base())
            .unwrap()
    }

    #[test]
    fn helper_exits_zero_only_after_a_verified_commit() {
        assert_eq!(HelperExit::Committed.code(), 0);
        for exit in [
            HelperExit::Restored,
            HelperExit::RetainedPending,
            HelperExit::Uncertain,
            HelperExit::Failed,
            HelperExit::Unavailable,
        ] {
            assert_ne!(exit.code(), 0);
        }
    }

    fn identify_at(path: &Path) -> Image {
        let mut file = image::open(path, FILE_SHARE_READ, false).unwrap();
        image::identify(&mut file, path).unwrap()
    }

    fn compile_bootstrap_fixture(path: &Path, cfgs: &[&str]) {
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/infra/windows/app_update/bootstrap_fixture.rs");
        let mut command = std::process::Command::new(compiler);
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

    struct HelperFixture {
        _root: tempfile::TempDir,
        directory: Directory,
        staging: Directory,
    }

    fn helper_fixture(cfgs: &[&str]) -> HelperFixture {
        let root = test_tempdir("harbor handoff fixture ");
        let directory = Directory::open(root.path()).unwrap();
        fs::write(
            directory.path().join(FIXTURE_TARGET),
            b"MZ synthetic fixture target",
        )
        .unwrap();
        let staging_path = directory.path().join(format!(
            ".browser-harbor-update-{}",
            Gate::key(FIXTURE_TARGET)
        ));
        fs::create_dir(&staging_path).unwrap();
        let staging = Directory::open(&staging_path).unwrap();
        compile_bootstrap_fixture(&staging_path.join(HELPER_NAME), cfgs);
        HelperFixture {
            _root: root,
            directory,
            staging,
        }
    }

    fn fixture_control() -> Control {
        Control {
            schema: bootstrap::CONTROL_SCHEMA,
            role: Role::Helper,
            transaction: [0x11; 16],
            nonce: image::random_bytes::<16>().unwrap(),
            target: r"C:\synthetic\Browser Harbor.exe".to_owned(),
            old: Image {
                id: Id {
                    volume: 1,
                    file: [1; 16],
                },
                len: 10,
                digest: [2; 32],
            },
            new: Image {
                id: Id {
                    volume: 1,
                    file: [3; 16],
                },
                len: 20,
                digest: [4; 32],
            },
            feed_len: 64,
        }
    }

    fn fixture_feed() -> [u8; 64] {
        let mut feed = [0u8; 64];
        feed[..16].copy_from_slice(b"BHFEED-SYNTHETIC");
        feed
    }

    fn launch_fixture_helper(
        directory: &Directory,
        staging: &Directory,
        control: &Control,
        feed: &[u8],
    ) -> (HelperHandoff, Exclusive) {
        let helper_image = identify_at(&staging.path().join(HELPER_NAME));
        let pinned = PinnedImage::open(staging, HELPER_NAME, helper_image).unwrap();
        let gate = Gate::new(directory, FIXTURE_TARGET);
        let exclusive = gate
            .upgrade(gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap();
        let channels = HelperChannels::create().unwrap();
        channels.publish(control, feed).unwrap();
        let handoff = channels.launch_helper(&pinned, &exclusive).unwrap();
        drop(pinned);
        (handoff, exclusive)
    }

    fn fixture_occupancy(directory: &Directory, exclusive: Exclusive) -> StartupOccupancy {
        let path = directory.path().join(FIXTURE_TARGET);
        let identity = identify_at(&path);
        StartupOccupancy {
            image: CurrentImage {
                path,
                name: FIXTURE_TARGET.to_owned(),
                directory: Directory::open(directory.path()).unwrap(),
                identity,
            },
            gate: OccupancyGate::Exclusive(exclusive),
        }
    }

    fn wait_gate_shared(directory: &Directory, target: &str) {
        let gate = Gate::new(directory, target);
        // Allow scheduling slack for fixture child exit while the full test suite runs in parallel.
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            if gate.shared().unwrap().is_some() {
                return;
            }
            assert!(
                Instant::now() < until,
                "gate did not release after helper exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_narrowed_process(process: &Child) {
        let raw = process.handle().as_raw_handle();
        // SAFETY: `raw` is the live narrowed child process handle owned by `process`.
        // Only queries and expected access-denied operations are performed.
        unsafe {
            assert_ne!(GetProcessId(raw), 0);
            let terminated = TerminateProcess(raw, 0);
            let terminate_error = GetLastError();
            assert_eq!(terminated, 0, "narrowed handle must not allow terminate");
            assert_eq!(terminate_error, ERROR_ACCESS_DENIED);
            let allocation = VirtualAllocEx(
                raw,
                std::ptr::null(),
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
        assert_eq!(process.wait(Duration::ZERO).unwrap(), None);
    }

    fn unexpected<T>(result: Result<T, WinUpdateError>, message: &str) -> WinUpdateError {
        match result {
            Ok(_) => panic!("{message}"),
            Err(error) => error,
        }
    }

    #[test]
    fn helper_handoff_accepts_matching_boot_reply_and_authorizes_exit_once() {
        let fixture = helper_fixture(&[]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        assert_eq!(occupancy.state(), OccupancyState::Exclusive);
        let mut controller =
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)).unwrap();
        assert_eq!(occupancy.state(), OccupancyState::Released);
        drop(occupancy);
        assert_eq!(controller.state, HandoffState::Accepted);
        assert_narrowed_process(&controller.process);
        let gate = Gate::new(&fixture.directory, FIXTURE_TARGET);
        assert!(
            gate.shared().unwrap().is_none(),
            "controller must hold the exclusive gate"
        );
        controller.authorize_old_exit().unwrap();
        assert!(
            controller
                .channels
                .old_frozen()
                .wait(Instant::now() + Duration::from_secs(1))
                .is_ok()
        );
        assert!(matches!(
            controller.authorize_old_exit(),
            Err(WinUpdateError::HandoffState(_))
        ));
        assert!(
            controller
                .channels
                .old_abort()
                .wait(Instant::now() + Duration::from_millis(50))
                .is_err()
        );
        assert_eq!(
            controller.process.wait(Duration::from_secs(5)).unwrap(),
            Some(0)
        );
        assert!(
            gate.shared().unwrap().is_none(),
            "gate remains exclusive across the controller after helper exit"
        );
        drop(controller);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn helper_reply_rejects_mismatched_transaction_nonce_role_kind_code_and_reserved() {
        let control = fixture_control();
        let base = bootstrap::StatusFrame {
            role: Role::Helper,
            kind: Kind::BootAccepted,
            code: 0,
            transaction: control.transaction,
            nonce: control.nonce,
            sequence: 1,
        };
        let valid = base.encode().unwrap();
        let read = |bytes: [u8; bootstrap::STATUS_LEN]| {
            let section = bootstrap::Section::create(bootstrap::SectionKind::Status).unwrap();
            section.write(&bytes).unwrap();
            bootstrap::read_helper_reply(&section, control.transaction, control.nonce)
        };
        assert_eq!(read(valid).unwrap(), base);

        let mut wrong_transaction = base;
        wrong_transaction.transaction = [0x33; 16];
        assert!(matches!(
            read(wrong_transaction.encode().unwrap()),
            Err(BootstrapError::FrameMismatch)
        ));

        let mut wrong_nonce = base;
        wrong_nonce.nonce[0] ^= 0x01;
        assert!(matches!(
            read(wrong_nonce.encode().unwrap()),
            Err(BootstrapError::FrameMismatch)
        ));

        let mut bad_role = valid;
        bad_role[5] = 2;
        bad_role[6] = 3; // well-formed TrialReady frame for the wrong role
        assert!(matches!(read(bad_role), Err(BootstrapError::FrameMismatch)));

        let mut bad_kind = valid;
        bad_kind[6] = 3; // Helper with a Trial kind
        assert!(matches!(read(bad_kind), Err(BootstrapError::FrameRoleKind)));

        let mut bad_code = valid;
        bad_code[7] = 1; // BootAccepted with nonzero code
        assert!(matches!(read(bad_code), Err(BootstrapError::FrameCode)));

        let mut reserved = valid;
        reserved[44] = 1;
        assert!(matches!(read(reserved), Err(BootstrapError::FrameReserved)));
    }

    #[test]
    fn launched_helper_with_wrong_transaction_is_rejected_and_aborted() {
        let fixture = helper_fixture(&["boot_tx"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let error = unexpected(
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)),
            "a mismatched transaction frame must be rejected",
        );
        assert!(
            matches!(error, WinUpdateError::HandshakeInvalid),
            "{error:?}"
        );
        assert_eq!(occupancy.state(), OccupancyState::Exclusive);
        assert!(
            Gate::new(&fixture.directory, FIXTURE_TARGET)
                .shared()
                .unwrap()
                .is_none()
        );
        drop(occupancy);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn helper_boot_reject_frame_aborts_and_returns_typed_error() {
        let fixture = helper_fixture(&["boot_reject"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let error = unexpected(
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)),
            "a rejected boot frame must fail",
        );
        assert!(
            matches!(error, WinUpdateError::HandoffRejected { code: 7 }),
            "{error:?}"
        );
        assert_eq!(occupancy.state(), OccupancyState::Exclusive);
        assert!(
            Gate::new(&fixture.directory, FIXTURE_TARGET)
                .shared()
                .unwrap()
                .is_none()
        );
        drop(occupancy);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn helper_early_exit_fails_before_accept_and_returns_exit_code() {
        let fixture = helper_fixture(&["early_exit"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let error = unexpected(
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)),
            "early helper exit must fail",
        );
        assert!(
            matches!(error, WinUpdateError::HelperExited { code: 23 }),
            "{error:?}"
        );
        assert_eq!(occupancy.state(), OccupancyState::Exclusive);
        drop(occupancy);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn helper_ready_without_valid_frame_is_rejected_and_aborted() {
        let fixture = helper_fixture(&["no_frame"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let error = unexpected(
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)),
            "readiness without a valid frame must fail",
        );
        assert!(
            matches!(error, WinUpdateError::HandshakeInvalid),
            "{error:?}"
        );
        assert_eq!(occupancy.state(), OccupancyState::Exclusive);
        drop(occupancy);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn missing_helper_readiness_times_out_and_aborts_launched_helper() {
        let fixture = helper_fixture(&["silent"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let started = Instant::now();
        let error = unexpected(
            accept_helper(handoff, &mut occupancy, control, Duration::from_millis(150)),
            "missing readiness must time out",
        );
        assert!(matches!(error, WinUpdateError::HandoffTimeout), "{error:?}");
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(occupancy.state(), OccupancyState::Exclusive);
        assert!(
            Gate::new(&fixture.directory, FIXTURE_TARGET)
                .shared()
                .unwrap()
                .is_none()
        );
        // The fixture only exits after observing old_abort, proving the timeout signaled it.
        drop(occupancy);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn controller_abort_signals_old_abort_and_authorize_is_refused() {
        let fixture = helper_fixture(&["accepted_wait_abort"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let mut controller =
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)).unwrap();
        controller.abort().unwrap();
        assert!(
            controller
                .channels
                .old_abort()
                .wait(Instant::now() + Duration::from_secs(1))
                .is_ok()
        );
        assert!(
            controller
                .channels
                .old_frozen()
                .wait(Instant::now() + Duration::from_millis(50))
                .is_err()
        );
        assert!(matches!(
            controller.authorize_old_exit(),
            Err(WinUpdateError::HandoffState(_))
        ));
        assert!(controller.abort().is_ok());
        assert_eq!(
            controller.process.wait(Duration::from_secs(5)).unwrap(),
            Some(0)
        );
        assert!(
            Gate::new(&fixture.directory, FIXTURE_TARGET)
                .shared()
                .unwrap()
                .is_none()
        );
        drop(controller);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn controller_abort_after_authorized_exit_is_refused_without_abort_signal() {
        let fixture = helper_fixture(&[]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let mut controller =
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)).unwrap();
        controller.authorize_old_exit().unwrap();
        assert!(matches!(
            controller.abort(),
            Err(WinUpdateError::HandoffState(_))
        ));
        assert!(
            controller
                .channels
                .old_abort()
                .wait(Instant::now() + Duration::from_millis(50))
                .is_err()
        );
        assert_eq!(
            controller.process.wait(Duration::from_secs(5)).unwrap(),
            Some(0)
        );
        drop(controller);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn dropping_accepted_controller_signals_old_abort_best_effort() {
        let fixture = helper_fixture(&["accepted_wait_abort"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let controller =
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)).unwrap();
        drop(controller);
        // The fixture exits only after observing old_abort, releasing the inherited gate.
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    struct SyntheticHandoff {
        _root: tempfile::TempDir,
        target_name: String,
        target_path: PathBuf,
        staging_path: PathBuf,
        staging: Directory,
        helper_path: PathBuf,
        candidate_name: String,
        staged_path: PathBuf,
        candidate: Image,
        feed: Vec<u8>,
        layout: UpdateLayout,
        occupancy: StartupOccupancy,
    }

    impl SyntheticHandoff {
        fn new() -> Self {
            let user = User::fixture_current().unwrap();
            // Use the user profile root when available so the inherited ancestor ACL is the
            // normal per-user profile ACL checked by `User::check_directory`.
            let base = test_base();
            let root = tempfile::Builder::new()
                .prefix(".harbor-handoff-layout-")
                .tempdir_in(base)
                .unwrap();
            let directory = Directory::open(root.path()).unwrap();
            let target_name = "Browser Harbor 空格.exe".to_owned();
            let target_path = directory.path().join(&target_name);
            fs::write(&target_path, OLD_IMAGE).unwrap();
            let old = identify_at(&target_path);
            let staging_path = directory.path().join(format!(
                ".browser-harbor-update-{}",
                Gate::key(&target_name)
            ));
            user.create_private_directory(&staging_path).unwrap();
            let staging = Directory::open(&staging_path).unwrap();
            let candidate_name = "BrowserHarbor-update.exe".to_owned();
            let staged_path = staging.path().join(&candidate_name);
            fs::write(&staged_path, NEW_IMAGE).unwrap();
            let candidate = identify_at(&staged_path);
            let mut feed = vec![0u8; 64];
            feed[..16].copy_from_slice(b"BHFEED-SYNTHETIC");
            let helper_path = staging.path().join(HELPER_NAME);
            let layout_directory = Directory::open(root.path()).unwrap();
            let layout = UpdateLayout {
                current: CurrentImage {
                    path: target_path.clone(),
                    name: target_name.clone(),
                    directory: layout_directory,
                    identity: old,
                },
                staging: StagingArea::from_windows_layout(StagingDirectory(
                    Directory::open(&staging_path).unwrap(),
                )),
                staging_path: staging_path.clone(),
                staging_id: staging.id(),
            };
            let occupancy_directory = Directory::open(root.path()).unwrap();
            let gate = Gate::new(&occupancy_directory, &target_name);
            let shared = gate.shared().unwrap().expect("shared gate");
            let occupancy = StartupOccupancy {
                image: CurrentImage {
                    path: target_path.clone(),
                    name: target_name.clone(),
                    directory: occupancy_directory,
                    identity: old,
                },
                gate: OccupancyGate::Shared(shared),
            };
            Self {
                _root: root,
                target_name,
                target_path,
                staging_path,
                staging,
                helper_path,
                candidate_name,
                staged_path,
                candidate,
                feed,
                layout,
                occupancy,
            }
        }

        fn current(&self) -> CurrentImage {
            CurrentImage {
                path: self.target_path.clone(),
                name: self.target_name.clone(),
                directory: Directory::open(self._root.path()).unwrap(),
                identity: self.layout.current.identity,
            }
        }

        fn current_actual(&self) -> CurrentImage {
            CurrentImage {
                path: self.target_path.clone(),
                name: self.target_name.clone(),
                directory: Directory::open(self._root.path()).unwrap(),
                identity: identify_at(&self.target_path),
            }
        }

        fn expectation(&self) -> HandoffExpectation<'_> {
            HandoffExpectation {
                asset_name: &self.candidate_name,
                staged_path: &self.staged_path,
                size: self.candidate.len,
                sha256: &self.candidate.digest,
                signed_feed: &self.feed,
            }
        }
    }

    #[test]
    fn stale_layout_and_candidate_are_rejected_before_helper_creation() {
        let valid = SyntheticHandoff::new();
        let user = User::fixture_current().unwrap();
        let current = valid.current();
        let expectation = valid.expectation();
        validate_handoff(
            &user,
            &valid.layout,
            &valid.occupancy,
            &current,
            &expectation,
        )
        .unwrap();
        assert!(!valid.helper_path.exists());

        // Target replaced on disk after the layout was taken.
        let stale = SyntheticHandoff::new();
        fs::write(&stale.target_path, b"MZ stale replacement image").unwrap();
        let current = stale.current_actual();
        let expectation = stale.expectation();
        assert!(matches!(
            validate_handoff(
                &user,
                &stale.layout,
                &stale.occupancy,
                &current,
                &expectation
            ),
            Err(WinUpdateError::UnsafePath { .. })
        ));
        assert!(!stale.helper_path.exists());

        // Candidate bytes no longer match the verified candidate size/digest.
        let stale = SyntheticHandoff::new();
        fs::write(&stale.staged_path, b"MZ different candidate bytes").unwrap();
        let current = stale.current();
        let expectation = stale.expectation();
        assert!(matches!(
            validate_handoff(
                &user,
                &stale.layout,
                &stale.occupancy,
                &current,
                &expectation
            ),
            Err(WinUpdateError::UnsafePath { .. })
        ));
        assert!(!stale.helper_path.exists());

        // Occupancy identity differs from the layout.
        let mut mismatched = SyntheticHandoff::new();
        mismatched.occupancy.image.identity.digest[0] ^= 1;
        let current = mismatched.current();
        let expectation = mismatched.expectation();
        assert!(matches!(
            validate_handoff(
                &user,
                &mismatched.layout,
                &mismatched.occupancy,
                &current,
                &expectation
            ),
            Err(WinUpdateError::UnsafePath { .. })
        ));
        assert!(!mismatched.helper_path.exists());

        // Staged path is not the layout staging directory plus the verified asset name.
        let other_path = valid.staging_path.join("other.exe");
        let wrong_path = HandoffExpectation {
            staged_path: &other_path,
            ..valid.expectation()
        };
        assert!(matches!(
            validate_handoff(
                &user,
                &valid.layout,
                &valid.occupancy,
                &valid.current(),
                &wrong_path
            ),
            Err(WinUpdateError::UnsafePath { .. })
        ));
        assert!(!valid.helper_path.exists());

        // A verified asset name that collides with the fixed helper copy is rejected.
        let helper_staged = valid.staging_path.join(HELPER_NAME);
        let wrong_name = HandoffExpectation {
            asset_name: HELPER_NAME,
            staged_path: &helper_staged,
            ..valid.expectation()
        };
        assert!(matches!(
            validate_handoff(
                &user,
                &valid.layout,
                &valid.occupancy,
                &valid.current(),
                &wrong_name
            ),
            Err(WinUpdateError::UnsafePath { .. })
        ));
        assert!(!valid.helper_path.exists());

        // An occupancy shared reservation from another gate cannot match this layout.
        let foreign = SyntheticHandoff::new();
        let foreign_shared = match foreign.occupancy.gate {
            OccupancyGate::Shared(shared) => shared,
            _ => panic!("synthetic occupancy must be shared"),
        };
        let mut foreign_owner = SyntheticHandoff::new();
        foreign_owner.occupancy.gate = OccupancyGate::Shared(foreign_shared);
        let current = foreign_owner.current();
        let expectation = foreign_owner.expectation();
        assert!(matches!(
            validate_handoff(
                &user,
                &foreign_owner.layout,
                &foreign_owner.occupancy,
                &current,
                &expectation
            ),
            Err(WinUpdateError::UnsafePath { .. })
        ));
        assert!(!foreign_owner.helper_path.exists());
    }

    #[test]
    fn begin_handoff_rejects_stale_layout_before_gate_upgrade_or_helper_copy() {
        let mut fixture = SyntheticHandoff::new();
        let helper_path = fixture.helper_path.clone();
        fs::write(&fixture.target_path, b"MZ stale replacement image").unwrap();
        let current = fixture.current_actual();
        let expectation = HandoffExpectation {
            asset_name: &fixture.candidate_name,
            staged_path: &fixture.staged_path,
            size: fixture.candidate.len,
            sha256: &fixture.candidate.digest,
            signed_feed: &fixture.feed,
        };
        let error = unexpected(
            begin_handoff_verified(
                &mut fixture.occupancy,
                &fixture.layout,
                &current,
                &expectation,
            ),
            "stale layout must be rejected",
        );
        assert!(
            matches!(error, WinUpdateError::UnsafePath { .. }),
            "{error:?}"
        );
        assert_eq!(fixture.occupancy.state(), OccupancyState::Shared);
        assert!(!helper_path.exists());
    }

    #[test]
    fn failed_upgrade_with_concurrent_shared_holder_restores_shared_occupancy() {
        let mut fixture = SyntheticHandoff::new();
        let gate = Gate::new(&fixture.layout.current.directory, &fixture.target_name);
        let other_shared = gate.shared().unwrap().unwrap();
        let current = fixture.current();
        let expectation = HandoffExpectation {
            asset_name: &fixture.candidate_name,
            staged_path: &fixture.staged_path,
            size: fixture.candidate.len,
            sha256: &fixture.candidate.digest,
            signed_feed: &fixture.feed,
        };
        let error = unexpected(
            begin_handoff_verified(
                &mut fixture.occupancy,
                &fixture.layout,
                &current,
                &expectation,
            ),
            "a concurrent shared holder must veto the upgrade",
        );
        assert!(
            matches!(
                error,
                WinUpdateError::GateBusy {
                    state: OccupancyState::Shared
                }
            ),
            "{error:?}"
        );
        assert_eq!(fixture.occupancy.state(), OccupancyState::Shared);
        assert!(!fixture.helper_path.exists());
        // The caller still holds a shared reservation.
        assert!(gate.shared().unwrap().is_some());
        drop(other_shared);
        assert!(gate.shared().unwrap().is_some());
    }

    #[test]
    fn reacquire_failure_reports_released_occupancy_and_recovers_after_holder_drops() {
        let mut fixture = SyntheticHandoff::new();
        let gate = Gate::new(&fixture.layout.current.directory, &fixture.target_name);
        let mut holder: Option<Exclusive> = None;
        // Simulate an unrelated instance winning the exclusive transition in the window
        // between our shared release and reacquire: the upgrade is vetoed and shared
        // reacquisition fails while that holder is alive.
        let result: Result<(), WinUpdateError> =
            upgrade_occupancy(&mut fixture.occupancy, &gate, |gate, shared| {
                drop(shared);
                let shared = gate.shared().unwrap().unwrap();
                holder = Some(gate.upgrade(shared).unwrap().unwrap());
                Ok(None)
            });
        let error = unexpected(result, "an unrelated exclusive holder must veto reacquire");
        assert!(
            matches!(
                error,
                WinUpdateError::GateBusy {
                    state: OccupancyState::Released
                }
            ),
            "{error:?}"
        );
        assert_eq!(fixture.occupancy.state(), OccupancyState::Released);
        assert!(gate.shared().unwrap().is_none());
        drop(holder);
        let error = restore_shared_after_failed_upgrade(&mut fixture.occupancy, &gate);
        assert!(
            matches!(
                error,
                WinUpdateError::GateBusy {
                    state: OccupancyState::Shared
                }
            ),
            "{error:?}"
        );
        assert_eq!(fixture.occupancy.state(), OccupancyState::Shared);
    }

    #[test]
    fn copy_failure_after_upgrade_keeps_exclusive_occupancy_until_dropped() {
        let mut fixture = SyntheticHandoff::new();
        fs::write(&fixture.helper_path, UNKNOWN_IMAGE).unwrap();
        let current = fixture.current();
        let expectation = HandoffExpectation {
            asset_name: &fixture.candidate_name,
            staged_path: &fixture.staged_path,
            size: fixture.candidate.len,
            sha256: &fixture.candidate.digest,
            signed_feed: &fixture.feed,
        };
        let error = unexpected(
            begin_handoff_verified(
                &mut fixture.occupancy,
                &fixture.layout,
                &current,
                &expectation,
            ),
            "an existing helper file must fail the copy after the upgrade",
        );
        assert!(
            matches!(error, WinUpdateError::InvalidState { .. }),
            "{error:?}"
        );
        assert_eq!(fixture.occupancy.state(), OccupancyState::Exclusive);
        let gate = Gate::new(&fixture.layout.current.directory, &fixture.target_name);
        assert!(
            gate.shared().unwrap().is_none(),
            "failed copy must keep the exclusive gate in the old occupancy"
        );
        assert_eq!(fs::read(&fixture.helper_path).unwrap(), UNKNOWN_IMAGE);
        let directory = Directory::open(fixture.layout.current.directory.path()).unwrap();
        let target = fixture.target_name.clone();
        drop(fixture.occupancy);
        wait_gate_shared(&directory, &target);
    }

    #[test]
    fn launch_failure_after_upgrade_keeps_exclusive_occupancy() {
        let mut fixture = SyntheticHandoff::new();
        let current = fixture.current();
        let expectation = HandoffExpectation {
            asset_name: &fixture.candidate_name,
            staged_path: &fixture.staged_path,
            size: fixture.candidate.len,
            sha256: &fixture.candidate.digest,
            signed_feed: &fixture.feed,
        };
        // OLD_IMAGE is not executable: the copy succeeds, then CreateProcessW fails.
        let error = unexpected(
            begin_handoff_verified(
                &mut fixture.occupancy,
                &fixture.layout,
                &current,
                &expectation,
            ),
            "a non-executable helper copy must fail launch",
        );
        assert!(matches!(error, WinUpdateError::Win32 { .. }), "{error:?}");
        assert_eq!(fixture.occupancy.state(), OccupancyState::Exclusive);
        assert!(fixture.helper_path.is_file());
        let gate = Gate::new(&fixture.layout.current.directory, &fixture.target_name);
        assert!(
            gate.shared().unwrap().is_none(),
            "failed launch must keep the exclusive gate in the old occupancy"
        );
        let directory = Directory::open(fixture.layout.current.directory.path()).unwrap();
        let target = fixture.target_name.clone();
        drop(fixture.occupancy);
        wait_gate_shared(&directory, &target);
    }

    #[test]
    fn authorize_old_exit_refuses_when_helper_already_exited() {
        let fixture = helper_fixture(&["accepted_late_exit"]);
        let control = fixture_control();
        let feed = fixture_feed();
        let (handoff, exclusive) =
            launch_fixture_helper(&fixture.directory, &fixture.staging, &control, &feed);
        let mut occupancy = fixture_occupancy(&fixture.directory, exclusive);
        let mut controller =
            accept_helper(handoff, &mut occupancy, control, Duration::from_secs(5)).unwrap();
        assert_eq!(occupancy.state(), OccupancyState::Released);
        // The fixture exits with 23 after its bounded old_frozen wait times out.
        assert_eq!(
            controller.process.wait(Duration::from_secs(3)).unwrap(),
            Some(23)
        );
        let error = unexpected(
            controller.authorize_old_exit(),
            "an exited helper must refuse old exit authorization",
        );
        assert!(
            matches!(error, WinUpdateError::HelperExited { code: 23 }),
            "{error:?}"
        );
        assert!(
            controller
                .channels
                .old_frozen()
                .wait(Instant::now() + Duration::from_millis(50))
                .is_err(),
            "old_frozen must not be signaled after the helper exited"
        );
        assert_eq!(controller.state, HandoffState::Accepted);
        let gate = Gate::new(&fixture.directory, FIXTURE_TARGET);
        assert!(
            gate.shared().unwrap().is_none(),
            "controller still holds the exclusive gate"
        );
        drop(controller);
        wait_gate_shared(&fixture.directory, FIXTURE_TARGET);
    }

    #[test]
    fn helper_copy_is_verified_pinned_and_never_overwrites_existing_file() {
        let user = User::fixture_current().unwrap();
        let fixture = SyntheticHandoff::new();
        let pinned = copy_verified_helper(
            &user,
            &fixture.target_path,
            fixture.layout.current.identity,
            &fixture.staging,
        )
        .unwrap();
        assert_eq!(pinned.path(), fixture.helper_path.as_path());
        assert_eq!(fs::read(&fixture.helper_path).unwrap(), OLD_IMAGE);
        let observed = identify_at(&fixture.helper_path);
        let old = fixture.layout.current.identity;
        assert_eq!(observed.len, old.len);
        assert_eq!(observed.digest, old.digest);
        assert_ne!(observed.id, old.id);
        assert!(
            OpenOptions::new()
                .write(true)
                .open(&fixture.helper_path)
                .is_err(),
            "pinned helper copy must stay write-denied"
        );
        drop(pinned);

        // Existing unknown helper file is preserved and reported, never overwritten.
        let existing = SyntheticHandoff::new();
        fs::write(&existing.helper_path, UNKNOWN_IMAGE).unwrap();
        let error = unexpected(
            copy_verified_helper(
                &user,
                &existing.target_path,
                existing.layout.current.identity,
                &existing.staging,
            ),
            "an existing helper file must not be overwritten",
        );
        assert!(
            matches!(error, WinUpdateError::InvalidState { .. }),
            "{error:?}"
        );
        assert_eq!(fs::read(&existing.helper_path).unwrap(), UNKNOWN_IMAGE);

        // Modified old image fails before creating the helper file.
        let stale = SyntheticHandoff::new();
        fs::write(&stale.target_path, b"MZ modified old image").unwrap();
        let error = unexpected(
            copy_verified_helper(
                &user,
                &stale.target_path,
                stale.layout.current.identity,
                &stale.staging,
            ),
            "a changed old image must not be copied",
        );
        assert!(
            matches!(error, WinUpdateError::UnsafePath { .. }),
            "{error:?}"
        );
        assert!(!stale.helper_path.exists());
    }

    #[test]
    fn gate_upgrade_verifies_shared_baseline_and_never_downgrades() {
        let root = test_tempdir("harbor gate upgrade ");
        let directory = Directory::open(root.path()).unwrap();
        let gate = Gate::new(&directory, FIXTURE_TARGET);
        let first = gate.shared().unwrap().unwrap();
        let second = gate.shared().unwrap().unwrap();
        assert!(
            gate.upgrade(first).unwrap().is_none(),
            "a concurrent shared holder vetoes the upgrade"
        );
        let third = gate.shared().unwrap().unwrap();
        drop(second);
        let exclusive = gate.upgrade(third).unwrap().unwrap();
        assert!(
            gate.shared().unwrap().is_none(),
            "exclusive gate blocks shared opens"
        );

        let foreign_root = test_tempdir("harbor gate foreign ");
        let foreign_directory = Directory::open(foreign_root.path()).unwrap();
        let foreign_gate = Gate::new(&foreign_directory, FIXTURE_TARGET);
        let foreign_shared = foreign_gate.shared().unwrap().unwrap();
        let error = unexpected(
            gate.upgrade(foreign_shared),
            "a shared reservation from another gate must be rejected",
        );
        assert!(
            matches!(error, WinUpdateError::UnsafePath { .. }),
            "{error:?}"
        );
        assert!(gate.shared().unwrap().is_none());
        drop(exclusive);
        wait_gate_shared(&directory, FIXTURE_TARGET);
    }

    #[test]
    fn normal_startup_classification_allows_unsupported_locations_and_blocks_unknown_state() {
        let unsupported = classify_normal_startup(Err(WinUpdateError::UnsafePath {
            path: PathBuf::from(r"C:\compat\Browser Harbor.exe"),
        }));
        assert!(matches!(unsupported, NormalStartup::UpdateUnavailable));

        let elevated = classify_normal_startup(Err(WinUpdateError::Unavailable("elevated")));
        assert!(matches!(elevated, NormalStartup::UpdateUnavailable));

        let blocked_path = PathBuf::from(r"C:\Tools\.browser-harbor-update-test");
        let blocked = classify_normal_startup(Err(WinUpdateError::InvalidState {
            path: blocked_path.clone(),
        }));
        match blocked {
            NormalStartup::RecoveryRequired(notice) => {
                assert!(
                    notice
                        .message()
                        .contains(&blocked_path.display().to_string())
                );
            }
            other => panic!("expected recovery required, got {other:?}"),
        }

        let focus = classify_normal_startup(Ok(StartupDisposition::HandledTermination));
        assert!(matches!(focus, NormalStartup::FocusExisting));

        let root = test_tempdir("harbor normal startup ");
        let occupancy = fixture_startup_occupancy(root.path()).unwrap();
        let occupied = classify_normal_startup(Ok(StartupDisposition::Normal {
            occupancy: Box::new(occupancy),
            notice: None,
        }));
        match occupied {
            NormalStartup::Occupied(occupancy) => {
                assert_eq!(occupancy.state(), OccupancyState::Shared);
            }
            other => panic!("expected occupied startup, got {other:?}"),
        }
        let occupancy = fixture_startup_occupancy(root.path()).unwrap();
        let notified = classify_normal_startup(Ok(StartupDisposition::Normal {
            occupancy: Box::new(occupancy),
            notice: Some("notice".to_owned()),
        }));
        match notified {
            NormalStartup::OccupiedWithNotice(occupancy, notice) => {
                assert_eq!(occupancy.state(), OccupancyState::Shared);
                assert_eq!(notice, "notice");
            }
            other => panic!("expected occupied startup with notice, got {other:?}"),
        }
        let busy = classify_normal_startup(Ok(StartupDisposition::UpdateInProgress(
            UpdateInProgressNotice,
        )));
        match busy {
            NormalStartup::UpdateInProgress(notice) => {
                assert!(notice.message().contains("更新正在验证或未完成"));
            }
            other => panic!("expected update in progress, got {other:?}"),
        }
    }

    #[test]
    fn unresolved_transaction_directory_fails_closed_before_normal_start() {
        let base = test_base();
        let root = tempfile::Builder::new()
            .prefix("harbor transaction state ")
            .tempdir_in(base)
            .unwrap();
        let staging = root.path().join(format!(
            ".browser-harbor-update-{}",
            Gate::key(FIXTURE_TARGET_NAME)
        ));
        let target = root.path().join(FIXTURE_TARGET_NAME);
        fs::write(&target, b"MZ fixture old Browser Harbor image").unwrap();
        let user = User::fixture_current().unwrap();
        user.create_private_directory(&staging).unwrap();
        let directory = Directory::open(root.path()).unwrap();
        let context = startup::StartupContext {
            path: &target,
            name: FIXTURE_TARGET_NAME,
            directory: &directory,
            user: &user,
        };
        match startup::classify_with_shared_gate(&context) {
            startup::SharedGateOutcome::Normal { notice } => assert!(notice.is_none()),
            startup::SharedGateOutcome::RecoveryRequired(notice) => {
                panic!(
                    "empty staging directory must classify normally: {}",
                    notice.message()
                )
            }
        }

        // An unknown file in the transaction directory fails closed instead of starting.
        fs::write(staging.join("unknown.bin"), b"unknown").unwrap();
        match startup::classify_with_shared_gate(&context) {
            startup::SharedGateOutcome::RecoveryRequired(notice) => {
                assert!(notice.message().contains(&staging.display().to_string()));
            }
            startup::SharedGateOutcome::Normal { notice } => {
                panic!("unknown transaction state must fail closed, got {notice:?}")
            }
        }
    }

    #[test]
    fn fixture_startup_occupancy_and_layout_are_isolated_and_releasable() {
        let root = test_tempdir("harbor fixture startup ");
        let mut occupancy = fixture_startup_occupancy(root.path()).unwrap();
        assert_eq!(occupancy.state(), OccupancyState::Shared);
        let layout = fixture_layout(root.path()).unwrap();
        assert!(layout.staging_path.is_dir());
        assert!(layout.staging_path.starts_with(root.path()));
        occupancy.fixture_release_gate();
        assert_eq!(occupancy.state(), OccupancyState::Released);
    }
}
