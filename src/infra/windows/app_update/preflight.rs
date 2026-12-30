//! Dormant, config-only updater preflight. The kernel transport is private per launch,
//! not mutual process authentication or authority to replace, commit, or open the GUI.

use std::{
    ffi::OsString,
    fs::File,
    mem::size_of,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
    time::{Duration, Instant},
};

use rand_core::{OsRng, RngCore};
use thiserror::Error;
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::FILE_SHARE_READ,
    System::{
        Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory},
        Memory::{
            CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
            MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
        },
        Threading::{
            CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, GetProcessId, PROCESS_INFORMATION,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
            STARTUPINFOEXW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

use crate::{
    config::{ConfigError, load_for_update_trial},
    domain::settings::Settings,
    infra::{
        storage::AppStorage,
        windows::single_instance::{SingleInstance, SingleInstanceError},
    },
};

use super::{
    WinUpdateError,
    image::{self, Directory, Image},
    peer::{Attributes, inherit, spawn_environment},
};

const FRAME_LEN: usize = 36;
const PIPELINE_VERSION: u8 = 1;
const REQUEST: u8 = 1;
const MAX_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub(super) enum PreflightError {
    #[error("no private preflight transport was provided")]
    MissingTransport,
    #[error("invalid private preflight transport")]
    InvalidTransport,
    #[error("preflight peer exited before completing the exchange")]
    PeerExited,
    #[error("preflight channel already closed")]
    Closed,
    #[error("preflight deadline elapsed")]
    Timeout,
    #[error("preflight frame does not match the launch")]
    InvalidFrame,
    #[error("cannot obtain a private preflight challenge")]
    Random,
    #[error(transparent)]
    Windows(#[from] WinUpdateError),
    #[error("cannot check trial single-instance scope")]
    Instance(#[from] SingleInstanceError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Role {
    Trial = 1,
    #[cfg(test)]
    Helper = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Report {
    ConfigReadable = 2,
    ConfigRejected = 3,
    InstanceOccupied = 4,
    InstanceUnavailable = 5,
}

impl Report {
    fn decode(code: u8) -> Result<Self, PreflightError> {
        match code {
            2 => Ok(Self::ConfigReadable),
            3 => Ok(Self::ConfigRejected),
            4 => Ok(Self::InstanceOccupied),
            5 => Ok(Self::InstanceUnavailable),
            _ => Err(PreflightError::InvalidFrame),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Frame {
    pub(super) role: Role,
    pub(super) transaction: [u8; 16],
    pub(super) challenge: [u8; 16],
}

impl Frame {
    fn encode(self, message: u8) -> [u8; FRAME_LEN] {
        let mut bytes = [0; FRAME_LEN];
        bytes[..4].copy_from_slice(&[b'B', PIPELINE_VERSION, message, self.role as u8]);
        bytes[4..20].copy_from_slice(&self.transaction);
        bytes[20..].copy_from_slice(&self.challenge);
        bytes
    }

    pub(super) fn request(
        bytes: [u8; FRAME_LEN],
        expected_role: Role,
    ) -> Result<Self, PreflightError> {
        let role = match bytes[3] {
            1 => Role::Trial,
            #[cfg(test)]
            2 => Role::Helper,
            _ => return Err(PreflightError::InvalidFrame),
        };
        if role != expected_role {
            return Err(PreflightError::InvalidFrame);
        }
        let mut transaction = [0; 16];
        transaction.copy_from_slice(&bytes[4..20]);
        let mut challenge = [0; 16];
        challenge.copy_from_slice(&bytes[20..]);
        let frame = Self {
            role,
            transaction,
            challenge,
        };
        if bytes != frame.encode(REQUEST) {
            return Err(PreflightError::InvalidFrame);
        }
        Ok(frame)
    }

    fn acknowledgement(self, bytes: [u8; FRAME_LEN]) -> Result<Report, PreflightError> {
        let report = Report::decode(bytes[2])?;
        if bytes != self.encode(report as u8) {
            return Err(PreflightError::InvalidFrame);
        }
        Ok(report)
    }
}

/// Unnamed page-file section: no discoverable name, file, streaming I/O or unbounded parsing.
fn section() -> Result<OwnedHandle, WinUpdateError> {
    // SAFETY: anonymous pagefile-backed, fixed-size section, no shared name or inherited handle.
    let raw = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            ptr::null(),
            PAGE_READWRITE,
            0,
            FRAME_LEN as u32,
            ptr::null(),
        )
    };
    owned(raw, "CreateFileMappingW for preflight")
}

fn event() -> Result<OwnedHandle, WinUpdateError> {
    // SAFETY: unnamed manual-reset event, initially unsignaled and not inheritable.
    let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    owned(raw, "CreateEventW for preflight")
}

fn owned(raw: HANDLE, operation: &'static str) -> Result<OwnedHandle, WinUpdateError> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(WinUpdateError::win32(operation));
    }
    // SAFETY: callers pass only a newly created handle owned by this process.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn signal(handle: &OwnedHandle) -> Result<(), WinUpdateError> {
    // SAFETY: SetEvent validates the owned handle and requires EVENT_MODIFY_STATE.
    if unsafe { SetEvent(handle.as_raw_handle()) } == 0 {
        return Err(WinUpdateError::win32("SetEvent for preflight"));
    }
    Ok(())
}

struct View(MEMORY_MAPPED_VIEW_ADDRESS);

impl View {
    fn map(section: &OwnedHandle, access: u32) -> Result<Self, PreflightError> {
        // SAFETY: the handle remains owned during the call. Win32 checks section type, its
        // size, and the requested view rights. This maps only the single fixed-size frame.
        let view = unsafe { MapViewOfFile(section.as_raw_handle(), access, 0, 0, FRAME_LEN) };
        if view.Value.is_null() {
            return Err(WinUpdateError::win32("MapViewOfFile for preflight").into());
        }
        Ok(Self(view))
    }

    fn read_frame(section: &OwnedHandle) -> Result<[u8; FRAME_LEN], PreflightError> {
        let view = Self::map(section, FILE_MAP_READ)?;
        let mut bytes = [0; FRAME_LEN];
        let mut copied = 0;
        // SAFETY: Win32 performs an access-checked copy from a bounded view in *this* process
        // to the initialized, writable local array. Both buffers and `copied` live through
        // the call. No Rust access to mapped bytes assumes a coherent or immutable view.
        let result = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                view.0.Value,
                bytes.as_mut_ptr().cast(),
                FRAME_LEN,
                &mut copied,
            )
        };
        check_transfer(result, copied, "ReadProcessMemory for local preflight view")?;
        Ok(bytes)
    }

    fn write_frame(section: &OwnedHandle, bytes: [u8; FRAME_LEN]) -> Result<(), PreflightError> {
        let view = Self::map(section, FILE_MAP_WRITE)?;
        let mut copied = 0;
        // SAFETY: the source is the initialized local array and the destination is a live
        // write-capable view in *this* process. Win32 validates and copies at most FRAME_LEN
        // bytes. An external reader/writer cannot race a Rust access to the mapped bytes.
        let result = unsafe {
            WriteProcessMemory(
                GetCurrentProcess(),
                view.0.Value,
                bytes.as_ptr().cast(),
                FRAME_LEN,
                &mut copied,
            )
        };
        check_transfer(
            result,
            copied,
            "WriteProcessMemory for local preflight view",
        )
    }
}

fn check_transfer(
    result: i32,
    copied: usize,
    operation: &'static str,
) -> Result<(), PreflightError> {
    if result == 0 {
        return Err(WinUpdateError::win32(operation).into());
    }
    if copied != FRAME_LEN {
        return Err(PreflightError::InvalidTransport);
    }
    Ok(())
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: successful MapViewOfFile supplied this view, which we release once.
        unsafe { UnmapViewOfFile(self.0) };
    }
}

fn live(process: &OwnedHandle) -> Result<(), PreflightError> {
    // SAFETY: the process handle is owned; the query validates process type and query rights.
    if unsafe { GetProcessId(process.as_raw_handle()) } == 0 {
        return Err(PreflightError::InvalidTransport);
    }
    // SAFETY: valid process handle; zero timeout never blocks.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
        WAIT_TIMEOUT => Ok(()),
        WAIT_OBJECT_0 => Err(PreflightError::PeerExited),
        _ => Err(WinUpdateError::win32("wait on preflight process").into()),
    }
}

/// Private kernel events paired with the directional fixed-size sections. The section
/// handles are type/access-checked by mapping; actual event use is validated by Win32.
/// Fixture slot import does not prove a parent identity or event provenance to the child.
fn wait_signal(
    process: &OwnedHandle,
    event: &OwnedHandle,
    deadline: Instant,
) -> Result<(), PreflightError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(PreflightError::Timeout);
    }
    // Finite, capped at MAX_WAIT, and round up rather than truncating short positive waits.
    let ms = remaining
        .as_micros()
        .div_ceil(1_000)
        .clamp(1, MAX_WAIT.as_millis()) as u32;
    let handles = [process.as_raw_handle(), event.as_raw_handle()];
    // SAFETY: both handles are owned for the wait; process/event wait rights were granted
    // by the creator. Exit at the lower index wins if both are signaled.
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) } {
        WAIT_OBJECT_0 => Err(PreflightError::PeerExited),
        result if result == WAIT_OBJECT_0 + 1 && Instant::now() < deadline => live(process),
        result if result == WAIT_TIMEOUT || result == WAIT_OBJECT_0 + 1 => {
            Err(PreflightError::Timeout)
        }
        _ => Err(WinUpdateError::win32("wait on preflight signal").into()),
    }
}

fn deadline(timeout: Duration) -> Instant {
    Instant::now() + timeout.min(MAX_WAIT)
}

/// File verification and pinning are separate from, and precede, launch. Only exact image
/// identities obtained from a reviewed caller may be used, not a raw executable path.
pub(super) struct PinnedImage<'a> {
    directory: &'a Directory,
    path: PathBuf,
    image: Image,
    _locked: File,
}

impl<'a> PinnedImage<'a> {
    pub(super) fn open(
        directory: &'a Directory,
        name: &str,
        expected: Image,
    ) -> Result<Self, PreflightError> {
        Self::checked(directory, name, expected, image::identify)
    }

    fn checked(
        directory: &'a Directory,
        name: &str,
        expected: Image,
        identify: fn(&mut File, &Path) -> Result<Image, WinUpdateError>,
    ) -> Result<Self, PreflightError> {
        directory.recheck()?;
        if !image::valid_name(name) || !name.to_ascii_lowercase().ends_with(".exe") {
            return Err(PreflightError::InvalidTransport);
        }
        let path = directory.path().join(name);
        let mut locked = image::open(&path, FILE_SHARE_READ, false)?;
        let image = identify(&mut locked, &path)?;
        if image != expected || expected.id.volume != directory.id().volume {
            return Err(WinUpdateError::unsafe_path(&path).into());
        }
        Ok(Self {
            directory,
            path,
            image,
            _locked: locked,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn directory(&self) -> &Directory {
        self.directory
    }

    pub(super) fn image(&self) -> Image {
        self.image
    }

    pub(super) fn check_launched(&self, process: &OwnedHandle) -> Result<(), PreflightError> {
        let mut path = vec![0u16; 32_768];
        let mut len = path.len() as u32;
        // SAFETY: exact returned child handle and a writable UTF-16 buffer of the given length.
        if unsafe {
            QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
        } == 0
        {
            return Err(WinUpdateError::win32("QueryFullProcessImageNameW for preflight").into());
        }
        let observed = path
            .get(..len as usize)
            .ok_or(PreflightError::InvalidTransport)?;
        let observed = image::disk_path(Path::new(&OsString::from_wide(observed)))?;
        if observed != self.path {
            return Err(WinUpdateError::unsafe_path(&observed).into());
        }
        Ok(())
    }
}

/// Parent owns the exact process handle and consumes at most one acknowledgement. There is
/// no transition to an old-process, startup, commit or recovery capability.
pub(super) struct ParentEnd {
    child: OwnedHandle,
    response: OwnedHandle,
    acknowledged: OwnedHandle,
    release: Option<OwnedHandle>,
    expected: Frame,
    launched: Instant,
}

impl ParentEnd {
    fn launch_inner(
        pinned: PinnedImage<'_>,
        transaction: [u8; 16],
        launch: Launch<'_>,
    ) -> Result<Self, PreflightError> {
        pinned.directory.recheck()?;
        let request = section()?;
        let request_published = event()?;
        let response = section()?;
        let acknowledged = event()?;
        let release = event()?;
        let mut challenge = [0; 16];
        OsRng
            .try_fill_bytes(&mut challenge)
            .map_err(|_| PreflightError::Random)?;
        let expected = Frame {
            role: Role::Trial,
            transaction,
            challenge,
        };
        // Publish once before launch. The event is a protocol boundary, not a memory-safety
        // precondition for the byte transfer.
        View::write_frame(&request, expected.encode(REQUEST))?;
        signal(&request_published)?;

        // Only the directional view rights and the necessary event operations are inherited.
        // Each writer publishes before the receiver's wait; no reader sees a mutable section.
        // Neither side gets unnecessary process rights (no terminate or VM access).
        let child_ends = [
            inherit(request.as_raw_handle(), Some(FILE_MAP_READ))?,
            inherit(request_published.as_raw_handle(), Some(PROCESS_SYNCHRONIZE))?,
            inherit(response.as_raw_handle(), Some(FILE_MAP_WRITE))?,
            inherit(acknowledged.as_raw_handle(), Some(EVENT_MODIFY_STATE))?,
            inherit(release.as_raw_handle(), Some(PROCESS_SYNCHRONIZE))?,
            // SAFETY: duplicate the current process pseudo handle into a real wait/query handle.
            inherit(
                unsafe { GetCurrentProcess() },
                Some(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION),
            )?,
        ];
        let all = child_ends.each_ref().map(AsRawHandle::as_raw_handle);
        let (handles, arguments, environment) = launch.parameters(&all);
        let mut attributes = Attributes::new(handles)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.as_mut_ptr();
        let mut process = PROCESS_INFORMATION::default();
        use std::os::windows::ffi::OsStrExt;
        let mut command = vec![b'"' as u16];
        command.extend(pinned.path.as_os_str().encode_wide());
        command.push(b'"' as u16);
        command.extend(arguments.encode_utf16());
        command.push(0);
        let launched = Instant::now();
        spawn_environment(
            &pinned.path,
            &mut command,
            pinned.directory.path(),
            &startup,
            environment.as_deref(),
            &mut process,
        )?;
        let child = owned(process.hProcess, "CreateProcessW child process handle")?;
        let _thread = owned(process.hThread, "CreateProcessW child thread handle")?;
        let end = Self {
            child,
            response,
            acknowledged,
            release: Some(release),
            expected,
            launched,
        };
        pinned.check_launched(&end.child)?;
        Ok(end)
    }

    pub(super) fn report(&mut self, timeout: Duration) -> Result<Report, PreflightError> {
        if self.release.is_none() {
            return Err(PreflightError::Closed);
        }
        let until = deadline(timeout).min(self.launched + MAX_WAIT);
        if Instant::now() >= until {
            if let Some(release) = self.release.take() {
                let _ = signal(&release);
            }
            return Err(PreflightError::Timeout);
        }
        let report = wait_signal(&self.child, &self.acknowledged, until)
            .and_then(|()| {
                self.expected
                    .acknowledgement(View::read_frame(&self.response)?)
            })
            .and_then(|report| {
                live(&self.child)?;
                if Instant::now() >= until {
                    return Err(PreflightError::Timeout);
                }
                Ok(report)
            });
        let released = if let Some(release) = self.release.take() {
            // Non-authoritative: only tells the child it may leave its read-only exit wait.
            signal(&release)
        } else {
            Ok(())
        };
        report.and_then(|report| released.map(|()| report).map_err(Into::into))
    }

    #[cfg(test)]
    pub(super) fn launch_fixture(
        pinned: PinnedImage<'_>,
        transaction: [u8; 16],
        child_test: &str,
        channel: bool,
    ) -> Result<Self, PreflightError> {
        Self::launch_inner(
            pinned,
            transaction,
            Launch::Fixture {
                child_test,
                channel,
            },
        )
    }

    #[cfg(test)]
    pub(super) fn reap(&self, timeout: Duration) -> Result<Option<u32>, PreflightError> {
        let ms = timeout.min(MAX_WAIT).as_millis() as u32;
        // SAFETY: the exact child handle was returned by CreateProcessW and remains owned.
        match unsafe { WaitForSingleObject(self.child.as_raw_handle(), ms) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: the same live owned handle, with process query rights and valid output.
                if unsafe {
                    windows_sys::Win32::System::Threading::GetExitCodeProcess(
                        self.child.as_raw_handle(),
                        &mut code,
                    )
                } == 0
                {
                    return Err(
                        WinUpdateError::win32("GetExitCodeProcess for preflight fixture").into(),
                    );
                }
                Ok(Some(code))
            }
            _ => Err(WinUpdateError::win32("wait for preflight fixture exit").into()),
        }
    }
}

impl Drop for ParentEnd {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = signal(&release);
        }
    }
}

enum Launch<'a> {
    /// No production constructor or reserved CLI/mode exists in this slice. Only the
    /// integration fixture below can select a fixed test harness and handle locators.
    #[cfg(test)]
    Fixture { child_test: &'a str, channel: bool },
    #[cfg(not(test))]
    Unavailable(std::convert::Infallible, std::marker::PhantomData<&'a ()>),
}

impl Launch<'_> {
    fn parameters(self, handles: &[HANDLE]) -> (&[HANDLE], String, Option<Vec<u16>>) {
        match self {
            #[cfg(test)]
            Self::Fixture {
                child_test,
                channel,
            } => {
                let mut environment = String::new();
                if channel {
                    environment.push_str(FIXTURE_LOCATORS);
                    environment.push('=');
                    for (index, handle) in handles.iter().enumerate() {
                        if index > 0 {
                            environment.push(' ');
                        }
                        environment.push_str(&(*handle as usize).to_string());
                    }
                    environment.push('\0');
                }
                if let Some(root) = std::env::var_os("SystemRoot") {
                    environment.push_str("SystemRoot=");
                    environment.push_str(&root.to_string_lossy());
                    environment.push('\0');
                }
                environment.push('\0');
                let environment: Vec<u16> = environment.encode_utf16().collect();
                // The negative fixture has no usable locator environment or transport.
                let inherited = if channel { handles } else { &handles[5..] };
                (
                    inherited,
                    format!(" --exact preflight_fixtures::{child_test} --quiet"),
                    Some(environment),
                )
            }
            #[cfg(not(test))]
            Self::Unavailable(never, _) => {
                let _ = handles;
                match never {}
            }
        }
    }
}

#[cfg(test)]
pub(super) const FIXTURE_LOCATORS: &str = "BH_FIXTURE_PREFLIGHT_LOCATORS";

/// Owned handles delivered by a trusted launch adapter, not a mode flag. Production has no
/// importer/adapter: the raw locator fixture is compiled only in tests.
pub(super) struct ChildEnd {
    request: OwnedHandle,
    request_published: OwnedHandle,
    response: OwnedHandle,
    acknowledged: OwnedHandle,
    release: OwnedHandle,
    parent: OwnedHandle,
}

impl ChildEnd {
    pub(super) fn admit(
        self,
        role: Role,
        transaction: [u8; 16],
    ) -> Result<Session, PreflightError> {
        live(&self.parent)?;
        wait_signal(&self.parent, &self.request_published, deadline(MAX_WAIT))?;
        let frame = Frame::request(View::read_frame(&self.request)?, role)?;
        if frame.transaction != transaction {
            return Err(PreflightError::InvalidFrame);
        }
        live(&self.parent)?;
        Ok(Session {
            channel: self,
            frame,
        })
    }

    /// Fixture locators identify candidate handles, not their provenance or publisher.
    /// Win32 validates operations on the duplicates; mismatched input can fail but cannot
    /// invalidate the safety contract of the frame transfer.
    #[cfg(test)]
    pub(super) fn import_fixture(value: Option<&std::ffi::OsStr>) -> Result<Self, PreflightError> {
        use windows_sys::Win32::Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, GetHandleInformation, HANDLE_FLAG_INHERIT,
        };
        let text = value
            .and_then(std::ffi::OsStr::to_str)
            .ok_or(PreflightError::MissingTransport)?;
        if text.len() > 6 * 21 {
            return Err(PreflightError::InvalidTransport);
        }
        let values: Vec<usize> = text
            .split_ascii_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| PreflightError::InvalidTransport)?;
        let raw: [usize; 6] = values
            .try_into()
            .map_err(|_| PreflightError::InvalidTransport)?;
        for (index, &value) in raw.iter().enumerate() {
            if value == 0 || value > i32::MAX as usize || raw[..index].contains(&value) {
                return Err(PreflightError::InvalidTransport);
            }
        }
        let duplicate = |value: usize| -> Result<OwnedHandle, PreflightError> {
            let mut flags = 0;
            // SAFETY: query a slot in the current process without taking ownership.
            if unsafe { GetHandleInformation(value as HANDLE, &mut flags) } == 0
                || flags & HANDLE_FLAG_INHERIT == 0
            {
                return Err(PreflightError::InvalidTransport);
            }
            let mut dup = ptr::null_mut();
            // SAFETY: duplicate a validated fixture slot into a non-inheritable owned handle
            // without adding rights. Never close or borrow a raw numeric slot as an OwnedHandle.
            let current = unsafe { GetCurrentProcess() };
            if unsafe {
                DuplicateHandle(
                    current,
                    value as HANDLE,
                    current,
                    &mut dup,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            } == 0
            {
                return Err(WinUpdateError::win32("duplicate fixture preflight slot").into());
            }
            owned(dup, "duplicated fixture preflight slot").map_err(Into::into)
        };
        let [
            request,
            request_published,
            response,
            acknowledged,
            release,
            parent,
        ] = raw;
        let end = Self {
            request: duplicate(request)?,
            request_published: duplicate(request_published)?,
            response: duplicate(response)?,
            acknowledged: duplicate(acknowledged)?,
            release: duplicate(release)?,
            parent: duplicate(parent)?,
        };
        live(&end.parent)?;
        Ok(end)
    }

    #[cfg(test)]
    pub(super) fn fixture_reply(
        self,
        transaction: [u8; 16],
        change: impl FnOnce(Frame) -> Frame,
        timeout: Duration,
    ) -> Result<(), PreflightError> {
        let session = self.admit(Role::Trial, transaction)?;
        let frame = change(session.frame);
        session
            .channel
            .reply(frame, Report::ConfigReadable, timeout)
    }

    fn reply(self, frame: Frame, report: Report, timeout: Duration) -> Result<(), PreflightError> {
        let until = deadline(timeout);
        live(&self.parent)?;
        // The consumed child endpoint replies once; signal only after a complete transfer.
        View::write_frame(&self.response, frame.encode(report as u8))?;
        signal(&self.acknowledged)?;
        wait_signal(&self.parent, &self.release, until)?;
        Ok(())
    }
}

/// One admitted config-only operation, consumed on exit; the caller gets no write object.
pub(super) struct Session {
    channel: ChildEnd,
    frame: Frame,
}

impl Session {
    pub(super) fn run_config_preflight(
        self,
        storage: &AppStorage,
        mutex: &str,
        timeout: Duration,
    ) -> Result<Option<Result<Settings, ConfigError>>, PreflightError> {
        live(&self.channel.parent)?;
        match SingleInstance::acquire(mutex) {
            Ok(Some(_held)) => {
                let config = load_for_update_trial(storage);
                let report = if config.is_ok() {
                    Report::ConfigReadable
                } else {
                    Report::ConfigRejected
                };
                self.channel.reply(self.frame, report, timeout)?;
                Ok(Some(config))
            }
            Ok(None) => {
                self.channel
                    .reply(self.frame, Report::InstanceOccupied, timeout)?;
                Ok(None)
            }
            Err(error) => {
                self.channel
                    .reply(self.frame, Report::InstanceUnavailable, timeout)?;
                Err(error.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;
    use windows_sys::Win32::System::Memory::{
        MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };

    #[test]
    fn fixture_locators_are_only_fallible_inputs_to_safe_import() {
        let importer: fn(Option<&std::ffi::OsStr>) -> Result<ChildEnd, PreflightError> =
            ChildEnd::import_fixture;
        assert!(matches!(
            importer(None),
            Err(PreflightError::MissingTransport)
        ));
        assert!(matches!(
            importer(Some(std::ffi::OsStr::new("1 2 2 4 5 6"))),
            Err(PreflightError::InvalidTransport)
        ));
    }

    fn protect(view: &View) -> u32 {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: the live view's base is a mapped address, and the output is a valid MIS.
        let len = unsafe {
            VirtualQuery(
                view.0.Value,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_eq!(len, size_of::<MEMORY_BASIC_INFORMATION>());
        info.Protect
    }

    #[test]
    fn frame_transfer_checks_windows_page_and_handle_access_in_both_directions() {
        let section = section().unwrap();
        let frame: [u8; FRAME_LEN] = std::array::from_fn(|index| index as u8);
        let read = inherit(section.as_raw_handle(), Some(FILE_MAP_READ)).unwrap();
        let write = inherit(section.as_raw_handle(), Some(FILE_MAP_WRITE)).unwrap();
        assert_eq!(
            protect(&View::map(&read, FILE_MAP_READ).unwrap()),
            PAGE_READONLY
        );
        assert_eq!(
            protect(&View::map(&write, FILE_MAP_WRITE).unwrap()),
            PAGE_READWRITE
        );
        assert!(View::write_frame(&read, [u8::MAX; FRAME_LEN]).is_err());
        assert!(View::read_frame(&event().unwrap()).is_err());
        assert!(View::write_frame(&event().unwrap(), [u8::MAX; FRAME_LEN]).is_err());
        View::write_frame(&write, frame).unwrap();
        assert_eq!(View::read_frame(&read).unwrap(), frame);
    }

    #[test]
    fn incomplete_copy_cannot_publish_or_produce_a_frame() {
        // A short count is rejected even if the Win32 operation reported success.
        assert!(matches!(
            check_transfer(1, FRAME_LEN - 1, "fixture short transfer"),
            Err(PreflightError::InvalidTransport)
        ));
    }
}
