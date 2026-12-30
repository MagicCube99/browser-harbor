//! Dormant authenticated bootstrap transport and locator admission.
//!
//! Command-line arguments carry only numeric handle locators after a fixed marker. Every
//! authority-bearing value (role, transaction, nonce, target image identities, signed feed)
//! lives in anonymous, non-inheritable pagefile sections and unnamed manual-reset events.
//! Inherited locators are re-opened as fresh non-inheritable handles without taking rights
//! from the raw slot. Nothing here launches a process or decides to replace or commit.

use std::{
    ffi::OsString,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::os::windows::io::IntoRawHandle;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ACCESS_DENIED,
        GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_FAILED,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK, FILE_TYPE_UNKNOWN, GetFileInformationByHandle,
        GetFileType, SYNCHRONIZE, SetEndOfFile,
    },
    System::{
        Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory},
        Memory::{
            CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
            MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
        },
        Threading::{
            CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, GetExitCodeProcess, GetProcessId,
            PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            ResetEvent, STARTUPINFOEXW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

use super::{
    WinUpdateError,
    gate::{ChildHandle, Exclusive},
    image::{Image, wide},
    peer::{Attributes, Child, inherit, spawn_environment},
    preflight::{PinnedImage, PreflightError},
};

/// Exact command-line marker introducing a bootstrap locator list.
pub(super) const BOOTSTRAP_MARKER: &str = "--browser-harbor-update-bootstrap-v1";
/// Fixed byte length of the control section.
pub(super) const CONTROL_LEN: usize = 8_192;
/// Fixed byte length of the feed section and upper bound for `Control::feed_len`.
pub(super) const FEED_LEN: usize = 32_768;
/// Fixed byte length of the status/reply section and frame.
pub(super) const STATUS_LEN: usize = 64;
/// Version of the binary status/reply frame.
pub(super) const PROTOCOL_VERSION: u8 = 1;
/// Schema version of the control JSON document.
pub(super) const CONTROL_SCHEMA: u32 = 1;
/// Number of handle locator slots expected for the Helper role.
pub(super) const HELPER_SLOTS: usize = 8;
/// Number of handle locator slots expected for the Trial role.
pub(super) const TRIAL_SLOTS: usize = 6;
/// Little-endian `u32` length prefix size for the control JSON payload.
const LENGTH_PREFIX_LEN: usize = 4;
const FRAME_MAGIC: [u8; 4] = *b"BHUF";
const MAX_HANDLE_SLOT: usize = i32::MAX as usize;

#[derive(Debug, Error)]
pub(super) enum BootstrapError {
    #[error("bootstrap arguments are missing the required marker")]
    InvalidMarker,
    #[error("bootstrap argument is not valid Unicode")]
    NonUtf8Argument,
    #[error("bootstrap argument count does not match a helper or trial role")]
    ArgumentCount,
    #[error("bootstrap slot is not a canonical positive decimal locator")]
    InvalidSlot,
    #[error("bootstrap slot locator overflows the handle range")]
    SlotOverflow,
    #[error("bootstrap slot locator is zero or exceeds the supported handle range")]
    SlotValue,
    #[error("bootstrap slot locator appears more than once")]
    DuplicateSlot,
    #[error("bootstrap slot handle is not inheritable")]
    SlotNotInheritable,
    #[error("control JSON is invalid")]
    ControlJson(#[from] serde_json::Error),
    #[error("control section length framing is invalid")]
    ControlLength,
    #[error("control section has nonzero bytes outside the canonical framing")]
    ControlTrailing,
    #[error("control section does not use the canonical encoding")]
    NonCanonicalControl,
    #[error("control schema version is not supported")]
    UnsupportedSchema,
    #[error("control target is empty or contains a NUL")]
    InvalidTarget,
    #[error("control feed length exceeds the protocol bound")]
    FeedLength,
    #[error("trial control must have a zero feed length")]
    TrialFeedLength,
    #[error("status frame magic is invalid")]
    FrameMagic,
    #[error("status frame protocol version is invalid")]
    FrameProtocol,
    #[error("status frame role is invalid")]
    FrameRole,
    #[error("status frame kind is invalid")]
    FrameKind,
    #[error("status frame kind is not valid for its role")]
    FrameRoleKind,
    #[error("status frame code is inconsistent with its kind")]
    FrameCode,
    #[error("status frame sequence is invalid")]
    FrameSequence,
    #[error("status frame reserved bytes are nonzero")]
    FrameReserved,
    #[error("status frame length does not match the fixed bound")]
    FrameLength,
    #[error("section payload length does not match its fixed bound")]
    SectionBounds,
    #[error("section transfer copied a different byte count than required")]
    ShortTransfer,
    #[error("bootstrap deadline elapsed")]
    Timeout,
    #[error("bootstrap slot list does not match the expected role")]
    WrongRole,
    #[error("status frame does not match the launched handshake")]
    FrameMismatch,
    #[error("control document role does not match the bootstrap role")]
    ControlRole,
    #[error("bootstrap slot does not support the required operation or kind")]
    SlotAccess,
    #[error("bootstrap slot has access beyond the least-privilege contract")]
    SlotExcess,
    #[error(transparent)]
    Preflight(#[from] PreflightError),
    #[error(transparent)]
    Windows(#[from] WinUpdateError),
}

/// Bootstrap role carried by the control document and every status frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[repr(u8)]
pub(super) enum Role {
    Helper = 1,
    Trial = 2,
}

impl Role {
    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Helper),
            2 => Some(Self::Trial),
            _ => None,
        }
    }

    fn allows(self, kind: Kind) -> bool {
        matches!(
            (self, kind),
            (Self::Helper, Kind::BootAccepted | Kind::BootRejected)
                | (
                    Self::Trial,
                    Kind::TrialReady | Kind::TrialRejected | Kind::TrialFailed
                )
        )
    }
}

/// Exact status/reply kinds. Helper and Trial kinds are not interchangeable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Kind {
    BootAccepted = 1,
    BootRejected = 2,
    TrialReady = 3,
    TrialRejected = 4,
    TrialFailed = 5,
}

impl Kind {
    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::BootAccepted),
            2 => Some(Self::BootRejected),
            3 => Some(Self::TrialReady),
            4 => Some(Self::TrialRejected),
            5 => Some(Self::TrialFailed),
            _ => None,
        }
    }

    fn is_success(self) -> bool {
        matches!(self, Self::BootAccepted | Self::TrialReady)
    }
}

/// Strict boot control document. JSON bytes live length-prefixed in the fixed control section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Control {
    pub(super) schema: u32,
    pub(super) role: Role,
    pub(super) transaction: [u8; 16],
    pub(super) nonce: [u8; 16],
    pub(super) target: String,
    pub(super) old: Image,
    pub(super) new: Image,
    pub(super) feed_len: u32,
}

impl Control {
    fn validate(&self) -> Result<(), BootstrapError> {
        if self.schema != CONTROL_SCHEMA {
            return Err(BootstrapError::UnsupportedSchema);
        }
        if self.target.is_empty() || self.target.contains('\0') {
            return Err(BootstrapError::InvalidTarget);
        }
        if self.feed_len as usize > FEED_LEN {
            return Err(BootstrapError::FeedLength);
        }
        if self.role == Role::Trial && self.feed_len != 0 {
            return Err(BootstrapError::TrialFeedLength);
        }
        Ok(())
    }

    /// Serialize into the canonical framing: little-endian u32 length prefix, JSON payload,
    /// zero padding to the fixed control section length.
    pub(super) fn encode(&self) -> Result<[u8; CONTROL_LEN], BootstrapError> {
        self.validate()?;
        let json = serde_json::to_vec(self)?;
        if json.is_empty() || json.len() > CONTROL_LEN - LENGTH_PREFIX_LEN {
            return Err(BootstrapError::ControlLength);
        }
        let len = u32::try_from(json.len()).map_err(|_| BootstrapError::ControlLength)?;
        let mut bytes = [0u8; CONTROL_LEN];
        bytes[..LENGTH_PREFIX_LEN].copy_from_slice(&len.to_le_bytes());
        bytes[LENGTH_PREFIX_LEN..LENGTH_PREFIX_LEN + json.len()].copy_from_slice(&json);
        Ok(bytes)
    }

    /// Decode only the exact fixed-size canonical encoding. Unknown or missing fields, bad
    /// schema/role, zero or oversized lengths, non-UTF8 payloads, nonzero trailing bytes and
    /// out-of-range feed lengths are rejected.
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, BootstrapError> {
        if bytes.len() != CONTROL_LEN {
            return Err(BootstrapError::ControlLength);
        }
        let mut prefix = [0u8; LENGTH_PREFIX_LEN];
        prefix.copy_from_slice(&bytes[..LENGTH_PREFIX_LEN]);
        let len = u32::from_le_bytes(prefix) as usize;
        if len == 0 || len > CONTROL_LEN - LENGTH_PREFIX_LEN {
            return Err(BootstrapError::ControlLength);
        }
        let end = LENGTH_PREFIX_LEN + len;
        if bytes[end..].iter().any(|&byte| byte != 0) {
            return Err(BootstrapError::ControlTrailing);
        }
        let control: Self = serde_json::from_slice(&bytes[LENGTH_PREFIX_LEN..end])?;
        control.validate()?;
        if control.encode()?.as_slice() != bytes {
            return Err(BootstrapError::NonCanonicalControl);
        }
        Ok(control)
    }
}

/// Strict fixed 64-byte status/reply frame.
///
/// Layout: magic `BHUF`, protocol, role, kind, code, transaction[16], nonce[16], sequence
/// u32 LE, 20 reserved zero bytes. `code == 0` is reserved for success kinds
/// (`BootAccepted`, `TrialReady`); reject/failed kinds must carry a nonzero code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatusFrame {
    pub(super) role: Role,
    pub(super) kind: Kind,
    pub(super) code: u8,
    pub(super) transaction: [u8; 16],
    pub(super) nonce: [u8; 16],
    pub(super) sequence: u32,
}

impl StatusFrame {
    fn validate(&self) -> Result<(), BootstrapError> {
        if !self.role.allows(self.kind) {
            return Err(BootstrapError::FrameRoleKind);
        }
        if self.kind.is_success() != (self.code == 0) {
            return Err(BootstrapError::FrameCode);
        }
        if self.sequence == 0 {
            return Err(BootstrapError::FrameSequence);
        }
        Ok(())
    }

    pub(super) fn encode(&self) -> Result<[u8; STATUS_LEN], BootstrapError> {
        self.validate()?;
        let mut bytes = [0u8; STATUS_LEN];
        bytes[..4].copy_from_slice(&FRAME_MAGIC);
        bytes[4] = PROTOCOL_VERSION;
        bytes[5] = self.role as u8;
        bytes[6] = self.kind as u8;
        bytes[7] = self.code;
        bytes[8..24].copy_from_slice(&self.transaction);
        bytes[24..40].copy_from_slice(&self.nonce);
        bytes[40..44].copy_from_slice(&self.sequence.to_le_bytes());
        Ok(bytes)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, BootstrapError> {
        if bytes.len() != STATUS_LEN {
            return Err(BootstrapError::FrameLength);
        }
        if bytes[..4] != FRAME_MAGIC {
            return Err(BootstrapError::FrameMagic);
        }
        if bytes[4] != PROTOCOL_VERSION {
            return Err(BootstrapError::FrameProtocol);
        }
        let role = Role::from_code(bytes[5]).ok_or(BootstrapError::FrameRole)?;
        let kind = Kind::from_code(bytes[6]).ok_or(BootstrapError::FrameKind)?;
        let mut transaction = [0u8; 16];
        transaction.copy_from_slice(&bytes[8..24]);
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&bytes[24..40]);
        let mut sequence_bytes = [0u8; 4];
        sequence_bytes.copy_from_slice(&bytes[40..44]);
        let sequence = u32::from_le_bytes(sequence_bytes);
        if sequence == 0 {
            return Err(BootstrapError::FrameSequence);
        }
        if bytes[44..].iter().any(|&byte| byte != 0) {
            return Err(BootstrapError::FrameReserved);
        }
        let frame = Self {
            role,
            kind,
            code: bytes[7],
            transaction,
            nonce,
            sequence,
        };
        frame.validate()?;
        if frame.encode()?.as_slice() != bytes {
            return Err(BootstrapError::FrameReserved);
        }
        Ok(frame)
    }
}

/// Fixed-size anonymous pagefile section kinds and their exact byte bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SectionKind {
    Control,
    Feed,
    Status,
}

impl SectionKind {
    pub(super) const fn len(self) -> usize {
        match self {
            Self::Control => CONTROL_LEN,
            Self::Feed => FEED_LEN,
            Self::Status => STATUS_LEN,
        }
    }
}

/// Owned unnamed pagefile-backed section. Creation is non-inheritable; inheritable copies
/// are only made by the launch attribute allowlist.
pub(super) struct Section {
    handle: OwnedHandle,
    kind: SectionKind,
}

impl Section {
    pub(super) fn create(kind: SectionKind) -> Result<Self, BootstrapError> {
        let attributes = non_inheritable_security();
        // SAFETY: anonymous pagefile-backed fixed-size section with explicit non-inheritable
        // security attributes and no shared name.
        let raw = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &attributes,
                PAGE_READWRITE,
                0,
                kind.len() as u32,
                ptr::null(),
            )
        };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            return Err(WinUpdateError::win32("CreateFileMappingW for bootstrap section").into());
        }
        // SAFETY: CreateFileMappingW supplied a new owned handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(Self { handle, kind })
    }

    pub(super) fn from_owned(handle: OwnedHandle, kind: SectionKind) -> Self {
        Self { handle, kind }
    }

    pub(super) fn handle(&self) -> &OwnedHandle {
        &self.handle
    }

    pub(super) fn kind(&self) -> SectionKind {
        self.kind
    }

    /// Copy the whole section into a local array of its exact bound. Access checks are
    /// enforced by mapping; a shorter or longer section yields an error rather than a
    /// partial read.
    pub(super) fn read<const N: usize>(&self) -> Result<[u8; N], BootstrapError> {
        if N != self.kind.len() {
            return Err(BootstrapError::SectionBounds);
        }
        let view = View::map(&self.handle, FILE_MAP_READ, N)?;
        let mut bytes = [0u8; N];
        let mut copied = 0;
        // SAFETY: Win32 performs an access-checked copy from a bounded view in *this* process
        // to the initialized, writable local array. Both buffers and `copied` live through
        // the call. No Rust access to mapped bytes assumes a coherent or immutable view.
        let result = unsafe {
            ReadProcessMemory(
                GetCurrentProcess(),
                view.0.Value,
                bytes.as_mut_ptr().cast(),
                N,
                &mut copied,
            )
        };
        check_transfer(result, copied, N, "ReadProcessMemory for bootstrap section")?;
        Ok(bytes)
    }

    /// Copy a local payload of the exact section bound into the section. Any other length is
    /// rejected before mapping.
    pub(super) fn write(&self, bytes: &[u8]) -> Result<(), BootstrapError> {
        if bytes.len() != self.kind.len() {
            return Err(BootstrapError::SectionBounds);
        }
        let view = View::map(&self.handle, FILE_MAP_WRITE, bytes.len())?;
        let mut copied = 0;
        // SAFETY: the source is the initialized local slice and the destination is a live
        // write-capable view in *this* process. Win32 validates and copies at most
        // `bytes.len()` bytes. An external reader/writer cannot race a Rust access to mapped
        // bytes.
        let result = unsafe {
            WriteProcessMemory(
                GetCurrentProcess(),
                view.0.Value,
                bytes.as_ptr().cast(),
                bytes.len(),
                &mut copied,
            )
        };
        check_transfer(
            result,
            copied,
            bytes.len(),
            "WriteProcessMemory for bootstrap section",
        )
    }
}

fn non_inheritable_security() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 0,
    }
}

struct View(MEMORY_MAPPED_VIEW_ADDRESS);

impl View {
    fn map(handle: &OwnedHandle, access: u32, len: usize) -> Result<Self, BootstrapError> {
        // SAFETY: the handle remains owned during the call. Win32 checks section type, its
        // size and the requested view rights. The mapping is limited to the fixed bound.
        let view = unsafe { MapViewOfFile(handle.as_raw_handle(), access, 0, 0, len) };
        if view.Value.is_null() {
            return Err(WinUpdateError::win32("MapViewOfFile for bootstrap section").into());
        }
        Ok(Self(view))
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: successful MapViewOfFile supplied this view, which we release once.
        unsafe { UnmapViewOfFile(self.0) };
    }
}

fn check_transfer(
    result: i32,
    copied: usize,
    expected: usize,
    operation: &'static str,
) -> Result<(), BootstrapError> {
    if result == 0 {
        return Err(WinUpdateError::win32(operation).into());
    }
    if copied != expected {
        return Err(BootstrapError::ShortTransfer);
    }
    Ok(())
}

/// Owned unnamed manual-reset event, initially unsignaled and non-inheritable.
pub(super) struct Event(OwnedHandle);

impl Event {
    pub(super) fn create() -> Result<Self, BootstrapError> {
        let attributes = non_inheritable_security();
        // SAFETY: unnamed manual-reset event, initially unsignaled, explicit non-inheritable
        // security attributes.
        let raw = unsafe { CreateEventW(&attributes, 1, 0, ptr::null()) };
        if raw.is_null() {
            return Err(WinUpdateError::win32("CreateEventW for bootstrap event").into());
        }
        // SAFETY: CreateEventW supplied a new owned handle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(raw) }))
    }

    pub(super) fn from_owned(handle: OwnedHandle) -> Self {
        Self(handle)
    }

    pub(super) fn handle(&self) -> &OwnedHandle {
        &self.0
    }

    pub(super) fn signal(&self) -> Result<(), BootstrapError> {
        // SAFETY: SetEvent validates the owned handle and requires EVENT_MODIFY_STATE.
        if unsafe { SetEvent(self.0.as_raw_handle()) } == 0 {
            return Err(WinUpdateError::win32("SetEvent for bootstrap event").into());
        }
        Ok(())
    }

    /// Wait for the owned event up to an absolute deadline. The timeout is always finite and
    /// never uses the `INFINITE` sentinel.
    pub(super) fn wait(&self, deadline: Instant) -> Result<(), BootstrapError> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BootstrapError::Timeout);
        }
        let ms = remaining
            .as_micros()
            .div_ceil(1_000)
            .min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: live owned event handle; timeout is finite and round-up avoids truncating a
        // short positive wait to zero.
        match unsafe { WaitForSingleObject(self.0.as_raw_handle(), ms) } {
            WAIT_OBJECT_0 if Instant::now() < deadline => Ok(()),
            WAIT_OBJECT_0 | WAIT_TIMEOUT => Err(BootstrapError::Timeout),
            _ => Err(WinUpdateError::win32("WaitForSingleObject for bootstrap event").into()),
        }
    }
}

/// Admit one inherited handle locator. The raw numeric slot is only queried and duplicated:
/// it is never closed or wrapped as an owned handle. The result is a fresh non-inheritable
/// handle with the same access rights as the supplied handle.
pub(super) fn admit_inherited_slot(raw: usize) -> Result<OwnedHandle, BootstrapError> {
    if raw == 0 || raw > MAX_HANDLE_SLOT {
        return Err(BootstrapError::SlotValue);
    }
    let mut flags = 0u32;
    // SAFETY: query flags for a slot in the current process without taking ownership.
    if unsafe { GetHandleInformation(raw as HANDLE, &mut flags) } == 0 {
        return Err(WinUpdateError::win32("GetHandleInformation for bootstrap slot").into());
    }
    if flags & HANDLE_FLAG_INHERIT == 0 {
        return Err(BootstrapError::SlotNotInheritable);
    }
    let mut duplicated = ptr::null_mut();
    // SAFETY: the slot was verified inheritable and valid in this process. DuplicateHandle
    // copies it with identical access into a non-inheritable handle owned by this process.
    // The raw slot itself is neither closed nor wrapped.
    let current = unsafe { GetCurrentProcess() };
    if unsafe {
        DuplicateHandle(
            current,
            raw as HANDLE,
            current,
            &mut duplicated,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(WinUpdateError::win32("DuplicateHandle for bootstrap slot").into());
    }
    if duplicated.is_null() {
        return Err(BootstrapError::SlotValue);
    }
    // SAFETY: DuplicateHandle returned a new owned handle in this process.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicated) })
}

fn admit_all<const N: usize>(slots: &[usize; N]) -> Result<[OwnedHandle; N], BootstrapError> {
    let mut handles = Vec::with_capacity(N);
    for &slot in slots {
        let handle = admit_inherited_slot(slot)?;
        // SAFETY: admit_inherited_slot verified that this numeric slot is a live handle in
        // this process with HANDLE_FLAG_INHERIT. It was duplicated to a non-inheritable owned
        // handle above, so closing the raw slot now prevents any grandchild from inheriting
        // it. Slots that fail admission are never closed: they may be unrelated non-inheritable
        // handles belonging to this process.
        if unsafe { CloseHandle(slot as HANDLE) } == 0 {
            return Err(WinUpdateError::win32("CloseHandle for bootstrap slot").into());
        }
        handles.push(handle);
    }
    handles
        .try_into()
        .map_err(|_| BootstrapError::ArgumentCount)
}

fn admit_control_section(handle: OwnedHandle, role: Role) -> Result<Control, BootstrapError> {
    let section = Section::from_owned(handle, SectionKind::Control);
    let bytes = section
        .read::<CONTROL_LEN>()
        .map_err(|_| BootstrapError::SlotAccess)?;
    if View::map(section.handle(), FILE_MAP_WRITE, CONTROL_LEN).is_ok() {
        return Err(BootstrapError::SlotExcess);
    }
    let control = Control::decode(&bytes)?;
    if control.role != role {
        return Err(BootstrapError::ControlRole);
    }
    Ok(control)
}

fn admit_read_section(handle: OwnedHandle, kind: SectionKind) -> Result<Section, BootstrapError> {
    let section = Section::from_owned(handle, kind);
    let readable = match kind {
        SectionKind::Control => section.read::<CONTROL_LEN>().map(|_| ()),
        SectionKind::Feed => section.read::<FEED_LEN>().map(|_| ()),
        SectionKind::Status => section.read::<STATUS_LEN>().map(|_| ()),
    };
    readable.map_err(|_| BootstrapError::SlotAccess)?;
    if View::map(section.handle(), FILE_MAP_WRITE, kind.len()).is_ok() {
        return Err(BootstrapError::SlotExcess);
    }
    Ok(section)
}

fn admit_status_section(handle: OwnedHandle) -> Result<Section, BootstrapError> {
    let section = Section::from_owned(handle, SectionKind::Status);
    // Writing zeros proves the slot is a writable status/reply section; writing an all-zero
    // frame is indistinguishable from the initial section contents.
    section
        .write(&[0u8; STATUS_LEN])
        .map_err(|_| BootstrapError::SlotAccess)?;
    if View::map(section.handle(), FILE_MAP_READ, STATUS_LEN).is_ok() {
        return Err(BootstrapError::SlotExcess);
    }
    Ok(section)
}

fn admit_signal_event(handle: OwnedHandle) -> Result<SignalEvent, BootstrapError> {
    let event = Event::from_owned(handle);
    let raw = event.handle().as_raw_handle();
    // SAFETY: live owned event handle. ResetEvent checks EVENT_MODIFY_STATE and event type,
    // leaving an initially-unsignaled readiness event unsignaled.
    if unsafe { ResetEvent(raw) } == 0 {
        return Err(BootstrapError::SlotAccess);
    }
    // SAFETY: live owned handle; zero timeout never blocks. A signal-only handle lacks
    // SYNCHRONIZE, so waiting must fail with access denied rather than observe the event.
    if unsafe { WaitForSingleObject(raw, 0) } != WAIT_FAILED {
        return Err(BootstrapError::SlotExcess);
    }
    if io::Error::last_os_error().raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
        return Err(BootstrapError::SlotAccess);
    }
    Ok(SignalEvent(event))
}

fn admit_wait_event(handle: OwnedHandle) -> Result<WaitEvent, BootstrapError> {
    let event = Event::from_owned(handle);
    let raw = event.handle().as_raw_handle();
    // SAFETY: live owned handle; GetFileType reports whether it is a file-like handle.
    if unsafe { GetFileType(raw) } != FILE_TYPE_UNKNOWN {
        return Err(BootstrapError::SlotAccess);
    }
    // SAFETY: live owned handle; GetProcessId returns 0 for non-process handles.
    if unsafe { GetProcessId(raw) } != 0 {
        return Err(BootstrapError::SlotAccess);
    }
    // SAFETY: live owned handle; zero timeout never blocks. Wait-only events must still be
    // unsignaled when the child starts; signaled non-event objects and non-waitable handles
    // are both rejected.
    if unsafe { WaitForSingleObject(raw, 0) } != WAIT_TIMEOUT {
        return Err(BootstrapError::SlotAccess);
    }
    // Calling ResetEvent without EVENT_MODIFY_STATE fails with access denied and changes
    // nothing; success means the wait-only slot also carries modify rights.
    // SAFETY: live owned handle; on failure the event state is unchanged.
    if unsafe { ResetEvent(raw) } != 0 {
        return Err(BootstrapError::SlotExcess);
    }
    if io::Error::last_os_error().raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
        return Err(BootstrapError::SlotAccess);
    }
    Ok(WaitEvent(event))
}

fn admit_process(handle: OwnedHandle) -> Result<ProcessHandle, BootstrapError> {
    let raw = handle.as_raw_handle();
    // SAFETY: live owned handle; GetProcessId checks object kind and query rights.
    if unsafe { GetProcessId(raw) } == 0 {
        return Err(BootstrapError::SlotAccess);
    }
    // SAFETY: live owned process handle; zero timeout never blocks.
    let waited = unsafe { WaitForSingleObject(raw, 0) };
    if waited != WAIT_TIMEOUT && waited != WAIT_OBJECT_0 {
        return Err(BootstrapError::SlotAccess);
    }
    let mut code = 0u32;
    // SAFETY: live owned process handle with query rights and valid output pointer.
    if unsafe { GetExitCodeProcess(raw, &mut code) } == 0 {
        return Err(BootstrapError::SlotAccess);
    }
    Ok(ProcessHandle(handle))
}

fn admit_gate(handle: OwnedHandle) -> Result<ChildHandle, BootstrapError> {
    let raw = handle.as_raw_handle();
    // SAFETY: live owned handle; GetFileType reports the object kind without I/O.
    if unsafe { GetFileType(raw) } != FILE_TYPE_DISK {
        return Err(BootstrapError::SlotAccess);
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: live handle with FILE_READ_ATTRIBUTES (enforced by the call) and valid output.
    if unsafe { GetFileInformationByHandle(raw, &mut info) } == 0 {
        return Err(BootstrapError::SlotAccess);
    }
    // SAFETY: live owned file handle; zero timeout never blocks. The gate handle must retain
    // SYNCHRONIZE.
    let waited = unsafe { WaitForSingleObject(raw, 0) };
    if waited != WAIT_TIMEOUT && waited != WAIT_OBJECT_0 {
        return Err(BootstrapError::SlotAccess);
    }
    // SetEndOfFile requires FILE_WRITE_DATA. The gate lock file is already empty, so a
    // correctly restricted handle fails with access denied without changing it; success means
    // the child slot carries file-write rights it must not have.
    // SAFETY: live owned handle; on failure no data or file length is modified.
    if unsafe { SetEndOfFile(raw) } != 0 {
        return Err(BootstrapError::SlotExcess);
    }
    if io::Error::last_os_error().raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
        return Err(BootstrapError::SlotAccess);
    }
    Ok(ChildHandle::from_admitted(handle))
}

/// Owned event endpoint that may only signal. Bootstrap admission verifies it carries
/// EVENT_MODIFY_STATE and not SYNCHRONIZE.
pub(super) struct SignalEvent(Event);

impl SignalEvent {
    pub(super) fn signal(&self) -> Result<(), BootstrapError> {
        self.0.signal()
    }
}

/// Owned event endpoint that may only wait. Bootstrap admission verifies it carries
/// SYNCHRONIZE and no EVENT_MODIFY_STATE and is initially unsignaled.
pub(super) struct WaitEvent(Event);

impl WaitEvent {
    pub(super) fn wait(&self, deadline: Instant) -> Result<(), BootstrapError> {
        self.0.wait(deadline)
    }

    pub(super) fn raw_handle(&self) -> HANDLE {
        self.0.handle().as_raw_handle()
    }

    /// Observe the current manual-reset state without blocking or modifying it. A wait-only
    /// handle still carries SYNCHRONIZE, so zero-timeout waiting is an exact state query.
    pub(super) fn signaled(&self) -> Result<bool, BootstrapError> {
        // SAFETY: live owned wait-only event handle; zero timeout never blocks and manual-reset
        // events are never consumed by waiting.
        match unsafe { WaitForSingleObject(self.raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(WinUpdateError::win32("WaitForSingleObject for bootstrap event state").into()),
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(handle: OwnedHandle) -> Self {
        Self(Event::from_owned(handle))
    }
}

/// Owned wait/limited-query process handle admitted from a bootstrap slot.
pub(super) struct ProcessHandle(OwnedHandle);

impl ProcessHandle {
    pub(super) fn raw_handle(&self) -> HANDLE {
        self.0.as_raw_handle()
    }

    pub(super) fn pid(&self) -> Result<u32, BootstrapError> {
        // SAFETY: owned process handle admitted with limited query rights.
        let pid = unsafe { GetProcessId(self.raw_handle()) };
        if pid == 0 {
            return Err(WinUpdateError::win32("GetProcessId for bootstrap process slot").into());
        }
        Ok(pid)
    }

    #[cfg(test)]
    pub(super) fn fixture(handle: OwnedHandle) -> Self {
        Self(handle)
    }
}

pub(super) struct HelperChild {
    pub(super) control: Control,
    pub(super) feed: Section,
    pub(super) reply: Section,
    pub(super) helper_ready: SignalEvent,
    pub(super) old_frozen: WaitEvent,
    pub(super) old_abort: WaitEvent,
    pub(super) old_process: ProcessHandle,
    pub(super) gate: ChildHandle,
}

pub(super) struct TrialChild {
    pub(super) control: Control,
    pub(super) status: Section,
    pub(super) trial_status: SignalEvent,
    pub(super) commit_receipt: WaitEvent,
    pub(super) helper_process: ProcessHandle,
    pub(super) gate: ChildHandle,
}

/// Child-side helper admission: parse the exact locator list, duplicate every inherited slot
/// to a non-inheritable handle and close the raw inherited slots, then verify each slot's
/// object operations and least-privilege direction. Path, parent and image identity checks are
/// separate admission steps.
pub(super) fn admit_helper<I>(args: I) -> Result<HelperChild, BootstrapError>
where
    I: IntoIterator<Item = OsString>,
{
    let slots = match Slots::parse(args)? {
        Slots::Helper(slots) => slots,
        Slots::Trial(_) => return Err(BootstrapError::WrongRole),
    };
    let [
        control,
        feed,
        reply,
        helper_ready,
        old_frozen,
        old_abort,
        old_process,
        gate,
    ] = admit_all(&slots)?;
    let control = admit_control_section(control, Role::Helper)?;
    let feed = admit_read_section(feed, SectionKind::Feed)?;
    let reply = admit_status_section(reply)?;
    let helper_ready = admit_signal_event(helper_ready)?;
    let old_frozen = admit_wait_event(old_frozen)?;
    let old_abort = admit_wait_event(old_abort)?;
    let old_process = admit_process(old_process)?;
    let gate = admit_gate(gate)?;
    Ok(HelperChild {
        control,
        feed,
        reply,
        helper_ready,
        old_frozen,
        old_abort,
        old_process,
        gate,
    })
}

/// Child-side trial admission with the same slot duplication, raw-slot closure and
/// least-privilege operation checks as helper admission.
pub(super) fn admit_trial<I>(args: I) -> Result<TrialChild, BootstrapError>
where
    I: IntoIterator<Item = OsString>,
{
    let slots = match Slots::parse(args)? {
        Slots::Trial(slots) => slots,
        Slots::Helper(_) => return Err(BootstrapError::WrongRole),
    };
    let [
        control,
        status,
        trial_status,
        commit_receipt,
        helper_process,
        gate,
    ] = admit_all(&slots)?;
    let control = admit_control_section(control, Role::Trial)?;
    let status = admit_status_section(status)?;
    let trial_status = admit_signal_event(trial_status)?;
    let commit_receipt = admit_wait_event(commit_receipt)?;
    let helper_process = admit_process(helper_process)?;
    let gate = admit_gate(gate)?;
    Ok(TrialChild {
        control,
        status,
        trial_status,
        commit_receipt,
        helper_process,
        gate,
    })
}

/// Parent-owned helper channel objects. Every object is created non-inheritable; the child
/// receives only the restricted inheritable duplicates derived at launch.
pub(super) struct HelperChannels {
    control: Section,
    feed: Section,
    reply: Section,
    helper_ready: Event,
    old_frozen: Event,
    old_abort: Event,
}

impl HelperChannels {
    pub(super) fn create() -> Result<Self, BootstrapError> {
        Ok(Self {
            control: Section::create(SectionKind::Control)?,
            feed: Section::create(SectionKind::Feed)?,
            reply: Section::create(SectionKind::Status)?,
            helper_ready: Event::create()?,
            old_frozen: Event::create()?,
            old_abort: Event::create()?,
        })
    }

    /// Publish the canonical control document and its zero-padded feed before launch.
    pub(super) fn publish(&self, control: &Control, feed: &[u8]) -> Result<(), BootstrapError> {
        if control.role != Role::Helper {
            return Err(BootstrapError::ControlRole);
        }
        let bytes = control.encode()?;
        if feed.len() != control.feed_len as usize {
            return Err(BootstrapError::FeedLength);
        }
        let mut padded = [0u8; FEED_LEN];
        padded[..feed.len()].copy_from_slice(feed);
        self.control.write(&bytes)?;
        self.feed.write(&padded)
    }

    pub(super) fn reply(&self) -> &Section {
        &self.reply
    }

    pub(super) fn helper_ready(&self) -> &Event {
        &self.helper_ready
    }

    pub(super) fn old_frozen(&self) -> &Event {
        &self.old_frozen
    }

    pub(super) fn old_abort(&self) -> &Event {
        &self.old_abort
    }

    /// Derive the exact helper child slot handles: control read, feed read, reply write,
    /// helper_ready signal, old_frozen wait, old_abort wait, old-process wait/query, gate.
    pub(super) fn export(&self, gate: &Exclusive) -> Result<HelperExport, BootstrapError> {
        let handles = [
            inherit(self.control.handle().as_raw_handle(), Some(FILE_MAP_READ))?,
            inherit(self.feed.handle().as_raw_handle(), Some(FILE_MAP_READ))?,
            inherit(self.reply.handle().as_raw_handle(), Some(FILE_MAP_WRITE))?,
            inherit(
                self.helper_ready.handle().as_raw_handle(),
                Some(EVENT_MODIFY_STATE),
            )?,
            inherit(self.old_frozen.handle().as_raw_handle(), Some(SYNCHRONIZE))?,
            inherit(self.old_abort.handle().as_raw_handle(), Some(SYNCHRONIZE))?,
            // SAFETY: GetCurrentProcess returns a pseudo handle valid in this process; the
            // duplicate is a real wait/query handle for the initiating old process.
            inherit(
                unsafe { GetCurrentProcess() },
                Some(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION),
            )?,
            gate.child_handle(true)?,
        ];
        Ok(HelperExport { handles })
    }

    pub(super) fn launch_helper(
        self,
        pinned: &PinnedImage<'_>,
        gate: &Exclusive,
    ) -> Result<HelperHandoff, BootstrapError> {
        let export = self.export(gate)?;
        let process =
            launch_role(pinned, &export.handles, HELPER_SLOTS).map_err(|error| match error {
                RoleLaunchError::BeforeSpawn(error) => error,
                RoleLaunchError::Spawned { error, .. } => error,
            })?;
        Ok(HelperHandoff {
            process,
            channels: self,
        })
    }
}

pub(super) struct HelperExport {
    handles: [OwnedHandle; HELPER_SLOTS],
}

impl HelperExport {
    #[cfg(test)]
    pub(super) fn into_raw_slots(self) -> [usize; HELPER_SLOTS] {
        self.handles.map(|handle| handle.into_raw_handle() as usize)
    }
}

pub(super) struct HelperHandoff {
    pub(super) process: Child,
    pub(super) channels: HelperChannels,
}

/// Observed helper progress before the parent reads the reply frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HelperProgress {
    Ready,
    Exited(u32),
}

/// Wait for either helper readiness or helper exit up to a finite deadline. Process exit is
/// at the lower wait index so it is preferred when both objects become signaled together.
/// The helper is never terminated or waited on beyond the deadline.
pub(super) fn wait_helper_progress(
    process: &Child,
    ready: &Event,
    deadline: Instant,
) -> Result<HelperProgress, BootstrapError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(BootstrapError::Timeout);
    }
    let ms = remaining
        .as_micros()
        .div_ceil(1_000)
        .min(u128::from(u32::MAX - 1)) as u32;
    let handles = [
        process.handle().as_raw_handle(),
        ready.handle().as_raw_handle(),
    ];
    // SAFETY: both handles are live and owned for the duration of the wait. The process
    // handle was narrowed with SYNCHRONIZE and the readiness event is manual-reset. Exit is
    // index 0 so it wins over a simultaneous readiness signal.
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) } {
        WAIT_OBJECT_0 => match process.wait(std::time::Duration::ZERO)? {
            Some(code) => Ok(HelperProgress::Exited(code)),
            None => Err(BootstrapError::Windows(WinUpdateError::Unavailable(
                "helper process wait state is inconsistent",
            ))),
        },
        result if result == WAIT_OBJECT_0 + 1 && Instant::now() < deadline => {
            match process.wait(std::time::Duration::ZERO)? {
                Some(code) => Ok(HelperProgress::Exited(code)),
                None => Ok(HelperProgress::Ready),
            }
        }
        result if result == WAIT_OBJECT_0 + 1 || result == WAIT_TIMEOUT => {
            Err(BootstrapError::Timeout)
        }
        _ => Err(BootstrapError::Windows(WinUpdateError::win32(
            "WaitForMultipleObjects for helper bootstrap",
        ))),
    }
}

/// Read the parent's reply section after the readiness event and accept it only when the
/// exact canonical frame decodes for the Helper role and matches the launched transaction
/// and nonce. Kind/role/code consistency and reserved bytes are enforced by `decode`.
pub(super) fn read_helper_reply(
    reply: &Section,
    transaction: [u8; 16],
    nonce: [u8; 16],
) -> Result<StatusFrame, BootstrapError> {
    let bytes = reply.read::<STATUS_LEN>()?;
    let frame = StatusFrame::decode(&bytes)?;
    if frame.role != Role::Helper || frame.transaction != transaction || frame.nonce != nonce {
        return Err(BootstrapError::FrameMismatch);
    }
    Ok(frame)
}

/// Wait for either the trial status event (checked before the deadline) or trial process exit
/// up to a finite absolute deadline. Process exit is at the lower wait index so a
/// simultaneous exit wins over a late or valid status frame. No process is terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrialProgress {
    Status,
    Exited(u32),
    Timeout,
}

pub(super) fn wait_trial_progress(
    process: &Child,
    status: &Event,
    deadline: Instant,
) -> Result<TrialProgress, BootstrapError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok(TrialProgress::Timeout);
    }
    let ms = remaining
        .as_micros()
        .div_ceil(1_000)
        .min(u128::from(u32::MAX - 1)) as u32;
    let handles = [
        process.handle().as_raw_handle(),
        status.handle().as_raw_handle(),
    ];
    // SAFETY: both handles are live and owned for the duration of the wait. The process handle
    // was narrowed with SYNCHRONIZE and the status event is manual-reset. Exit is index 0 so
    // it wins over a simultaneous status signal.
    match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) } {
        WAIT_OBJECT_0 => match process.wait(Duration::ZERO)? {
            Some(code) => Ok(TrialProgress::Exited(code)),
            None => Err(BootstrapError::Windows(WinUpdateError::Unavailable(
                "trial process wait state is inconsistent",
            ))),
        },
        result if result == WAIT_OBJECT_0 + 1 => {
            if Instant::now() >= deadline {
                return Ok(TrialProgress::Timeout);
            }
            match process.wait(Duration::ZERO)? {
                Some(code) => Ok(TrialProgress::Exited(code)),
                None => Ok(TrialProgress::Status),
            }
        }
        WAIT_TIMEOUT => Ok(TrialProgress::Timeout),
        _ => Err(BootstrapError::Windows(WinUpdateError::win32(
            "WaitForMultipleObjects for trial status",
        ))),
    }
}

/// Read and validate a trial status frame after its event signaled. The frame must decode
/// canonically, belong to the Trial role, match the transaction and nonce, and be the first
/// sequence frame. Kind/code consistency is enforced by `StatusFrame::decode`.
pub(super) fn read_trial_status(
    status: &Section,
    transaction: [u8; 16],
    nonce: [u8; 16],
) -> Result<StatusFrame, BootstrapError> {
    let bytes = status.read::<STATUS_LEN>()?;
    let frame = StatusFrame::decode(&bytes)?;
    if frame.role != Role::Trial
        || frame.transaction != transaction
        || frame.nonce != nonce
        || frame.sequence != 1
    {
        return Err(BootstrapError::FrameMismatch);
    }
    Ok(frame)
}

/// Parent-owned trial channel objects created by the helper process.
pub(super) struct TrialChannels {
    control: Section,
    status: Section,
    trial_status: Event,
    commit_receipt: Event,
}

impl TrialChannels {
    pub(super) fn create() -> Result<Self, BootstrapError> {
        Ok(Self {
            control: Section::create(SectionKind::Control)?,
            status: Section::create(SectionKind::Status)?,
            trial_status: Event::create()?,
            commit_receipt: Event::create()?,
        })
    }

    pub(super) fn publish(&self, control: &Control) -> Result<(), BootstrapError> {
        if control.role != Role::Trial {
            return Err(BootstrapError::ControlRole);
        }
        self.control.write(&control.encode()?)
    }

    pub(super) fn status(&self) -> &Section {
        &self.status
    }

    pub(super) fn trial_status(&self) -> &Event {
        &self.trial_status
    }

    pub(super) fn commit_receipt(&self) -> &Event {
        &self.commit_receipt
    }

    /// Derive the exact trial child slot handles: control read, status write, trial_status
    /// signal, commit_receipt wait, helper-process wait/query, gate.
    pub(super) fn export(&self, gate: &Exclusive) -> Result<TrialExport, BootstrapError> {
        let handles = [
            inherit(self.control.handle().as_raw_handle(), Some(FILE_MAP_READ))?,
            inherit(self.status.handle().as_raw_handle(), Some(FILE_MAP_WRITE))?,
            inherit(
                self.trial_status.handle().as_raw_handle(),
                Some(EVENT_MODIFY_STATE),
            )?,
            inherit(
                self.commit_receipt.handle().as_raw_handle(),
                Some(SYNCHRONIZE),
            )?,
            // SAFETY: GetCurrentProcess returns a pseudo handle valid in this process; the
            // duplicate is a real wait/query handle for the helper process.
            inherit(
                unsafe { GetCurrentProcess() },
                Some(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION),
            )?,
            gate.child_handle(true)?,
        ];
        Ok(TrialExport { handles })
    }

    pub(super) fn launch_trial(
        self,
        pinned: &PinnedImage<'_>,
        gate: &Exclusive,
    ) -> Result<TrialHandoff, TrialLaunchError> {
        let export = self.export(gate).map_err(TrialLaunchError::BeforeSpawn)?;
        let launched = launch_role(pinned, &export.handles, TRIAL_SLOTS);
        self.finish_trial_launch(launched)
    }

    /// Test-only launch whose path validation fails after the process was spawned. The child
    /// must remain tracked by the caller so rollback can never treat it as unlaunched.
    #[cfg(test)]
    pub(super) fn launch_trial_failing_validation(
        self,
        pinned: &PinnedImage<'_>,
        gate: &Exclusive,
    ) -> Result<TrialHandoff, TrialLaunchError> {
        let export = self.export(gate).map_err(TrialLaunchError::BeforeSpawn)?;
        let launched = launch_role_with(pinned, &export.handles, TRIAL_SLOTS, |_| {
            Err(BootstrapError::WrongRole)
        });
        self.finish_trial_launch(launched)
    }

    fn finish_trial_launch(
        self,
        launched: Result<Child, RoleLaunchError>,
    ) -> Result<TrialHandoff, TrialLaunchError> {
        match launched {
            Ok(process) => Ok(TrialHandoff {
                process,
                channels: self,
            }),
            Err(RoleLaunchError::BeforeSpawn(error)) => Err(TrialLaunchError::BeforeSpawn(error)),
            Err(RoleLaunchError::Spawned { child, error }) => Err(TrialLaunchError::Spawned {
                handoff: Box::new(TrialHandoff {
                    process: *child,
                    channels: self,
                }),
                error,
            }),
        }
    }
}

/// Failure to launch a trial. `Spawned` proves CreateProcessW created a process; callers must
/// retain the returned process and never roll back as though no trial existed.
pub(super) enum TrialLaunchError {
    BeforeSpawn(BootstrapError),
    Spawned {
        handoff: Box<TrialHandoff>,
        error: BootstrapError,
    },
}

impl std::fmt::Debug for TrialLaunchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeSpawn(error) => formatter.debug_tuple("BeforeSpawn").field(error).finish(),
            Self::Spawned { error, .. } => formatter
                .debug_struct("Spawned")
                .field("error", error)
                .finish(),
        }
    }
}

enum RoleLaunchError {
    BeforeSpawn(BootstrapError),
    Spawned {
        child: Box<Child>,
        error: BootstrapError,
    },
}

pub(super) struct TrialExport {
    handles: [OwnedHandle; TRIAL_SLOTS],
}

impl TrialExport {
    #[cfg(test)]
    pub(super) fn into_raw_slots(self) -> [usize; TRIAL_SLOTS] {
        self.handles.map(|handle| handle.into_raw_handle() as usize)
    }
}

pub(super) struct TrialHandoff {
    pub(super) process: Child,
    pub(super) channels: TrialChannels,
}

fn build_command(path: &Path, raw: &[HANDLE]) -> Vec<u16> {
    let mut command = String::from("\"");
    command.push_str(&path.to_string_lossy());
    command.push('"');
    command.push(' ');
    command.push_str(BOOTSTRAP_MARKER);
    for handle in raw {
        command.push(' ');
        command.push_str(&(*handle as usize).to_string());
    }
    wide(std::ffi::OsStr::new(&command))
}

/// Launch the already verified and pinned image with no shell and an explicit inherited handle
/// allowlist. The command line carries only the fixed marker and the decimal allowlist
/// locators in slot order; environment and argv cannot add authority.
fn launch_role(
    pinned: &PinnedImage<'_>,
    handles: &[OwnedHandle],
    expected_slots: usize,
) -> Result<Child, RoleLaunchError> {
    launch_role_with(pinned, handles, expected_slots, |child| {
        pinned
            .check_launched(child.handle())
            .map_err(BootstrapError::from)
    })
}

/// Spawn the child and run post-spawn validation. Any error after a successful
/// CreateProcessW returns the live child handle alongside the error.
fn launch_role_with(
    pinned: &PinnedImage<'_>,
    handles: &[OwnedHandle],
    expected_slots: usize,
    validate: impl FnOnce(&Child) -> Result<(), BootstrapError>,
) -> Result<Child, RoleLaunchError> {
    if handles.len() != expected_slots {
        return Err(RoleLaunchError::BeforeSpawn(BootstrapError::WrongRole));
    }
    let raw: Vec<HANDLE> = handles.iter().map(AsRawHandle::as_raw_handle).collect();
    let mut attributes =
        Attributes::new(&raw).map_err(|error| RoleLaunchError::BeforeSpawn(error.into()))?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.as_mut_ptr();
    let mut command = build_command(pinned.path(), &raw);
    let mut process = PROCESS_INFORMATION::default();
    spawn_environment(
        pinned.path(),
        &mut command,
        pinned.directory().path(),
        &startup,
        None,
        &mut process,
    )
    .map_err(|error| RoleLaunchError::BeforeSpawn(error.into()))?;
    let child = super::peer::child_from_process(process, pinned.image())
        .map_err(|error| RoleLaunchError::BeforeSpawn(error.into()))?;
    match validate(&child) {
        Ok(()) => Ok(child),
        Err(error) => Err(RoleLaunchError::Spawned {
            child: Box::new(child),
            error,
        }),
    }
}

/// Parsed command-line locator list. Values are only locators, never capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Slots {
    Helper([usize; HELPER_SLOTS]),
    Trial([usize; TRIAL_SLOTS]),
}

impl Slots {
    /// Parse `argv[1..]` (arguments after the program name). The first argument must be the
    /// exact marker; the rest must be exactly 8 (Helper) or 6 (Trial) distinct canonical
    /// positive decimal handle locators.
    pub(super) fn parse<I>(args: I) -> Result<Self, BootstrapError>
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut args = args.into_iter();
        let marker = args.next().ok_or(BootstrapError::InvalidMarker)?;
        if marker.to_str() != Some(BOOTSTRAP_MARKER) {
            return Err(BootstrapError::InvalidMarker);
        }
        let rest: Vec<OsString> = args.collect();
        if rest.len() != HELPER_SLOTS && rest.len() != TRIAL_SLOTS {
            return Err(BootstrapError::ArgumentCount);
        }
        let mut values = Vec::with_capacity(rest.len());
        for arg in rest {
            let value = parse_slot(arg)?;
            if values.contains(&value) {
                return Err(BootstrapError::DuplicateSlot);
            }
            values.push(value);
        }
        if values.len() == HELPER_SLOTS {
            let array: [usize; HELPER_SLOTS] = values
                .try_into()
                .map_err(|_| BootstrapError::ArgumentCount)?;
            Ok(Self::Helper(array))
        } else {
            let array: [usize; TRIAL_SLOTS] = values
                .try_into()
                .map_err(|_| BootstrapError::ArgumentCount)?;
            Ok(Self::Trial(array))
        }
    }

    pub(super) fn as_slice(&self) -> &[usize] {
        match self {
            Self::Helper(values) => values,
            Self::Trial(values) => values,
        }
    }
}

fn parse_slot(arg: OsString) -> Result<usize, BootstrapError> {
    let text = arg.to_str().ok_or(BootstrapError::NonUtf8Argument)?;
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BootstrapError::InvalidSlot);
    }
    if text.len() > 1 && text.starts_with('0') {
        return Err(BootstrapError::InvalidSlot);
    }
    let value: usize = text.parse().map_err(|_| BootstrapError::SlotOverflow)?;
    if value == 0 || value > MAX_HANDLE_SLOT {
        return Err(BootstrapError::SlotValue);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::super::{image::Id, peer::inherit};
    use super::*;
    use std::{os::windows::ffi::OsStringExt, time::Duration};

    fn image(seed: u8) -> Image {
        Image {
            id: Id {
                volume: u64::from(seed) + 1,
                file: [seed; 16],
            },
            len: u64::from(seed) * 1024,
            digest: [seed.wrapping_add(7); 32],
        }
    }

    fn sample_control(role: Role) -> Control {
        Control {
            schema: CONTROL_SCHEMA,
            role,
            transaction: [0x11; 16],
            nonce: super::super::image::random_bytes::<16>().unwrap(),
            target: r"C:\Users\test\Browser Harbor\BrowserHarbor.exe".to_owned(),
            old: image(3),
            new: image(4),
            feed_len: if role == Role::Trial { 0 } else { 4096 },
        }
    }

    fn frame_json(json: &[u8]) -> [u8; CONTROL_LEN] {
        let mut bytes = [0u8; CONTROL_LEN];
        bytes[..LENGTH_PREFIX_LEN].copy_from_slice(&(json.len() as u32).to_le_bytes());
        bytes[LENGTH_PREFIX_LEN..LENGTH_PREFIX_LEN + json.len()].copy_from_slice(json);
        bytes
    }

    fn sample_value(role: Role) -> serde_json::Value {
        serde_json::to_value(sample_control(role)).unwrap()
    }

    fn slots(args: &[&str]) -> Result<Slots, BootstrapError> {
        Slots::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn control_roundtrips_for_both_roles() {
        for role in [Role::Helper, Role::Trial] {
            let control = sample_control(role);
            let bytes = control.encode().unwrap();
            assert_eq!(bytes.len(), CONTROL_LEN);
            assert_eq!(Control::decode(&bytes).unwrap(), control);
        }
    }

    #[test]
    fn control_rejects_schema_role_and_shape_violations() {
        let mut value = sample_value(Role::Helper);
        value["schema"] = 2.into();
        assert!(matches!(
            Control::decode(&frame_json(&serde_json::to_vec(&value).unwrap())),
            Err(BootstrapError::UnsupportedSchema)
        ));

        let mut value = sample_value(Role::Helper);
        value["role"] = "Other".into();
        assert!(matches!(
            Control::decode(&frame_json(&serde_json::to_vec(&value).unwrap())),
            Err(BootstrapError::ControlJson(_))
        ));

        let mut value = sample_value(Role::Helper);
        value.as_object_mut().unwrap().remove("nonce");
        assert!(matches!(
            Control::decode(&frame_json(&serde_json::to_vec(&value).unwrap())),
            Err(BootstrapError::ControlJson(_))
        ));

        let mut value = sample_value(Role::Helper);
        value["extra"] = 1.into();
        assert!(matches!(
            Control::decode(&frame_json(&serde_json::to_vec(&value).unwrap())),
            Err(BootstrapError::ControlJson(_))
        ));
    }

    #[test]
    fn control_rejects_bad_framing_and_lengths() {
        let bytes = sample_control(Role::Helper).encode().unwrap();

        let mut zero = bytes;
        zero[..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            Control::decode(&zero),
            Err(BootstrapError::ControlLength)
        ));

        let mut oversize = bytes;
        oversize[..4]
            .copy_from_slice(&((CONTROL_LEN - LENGTH_PREFIX_LEN + 1) as u32).to_le_bytes());
        assert!(matches!(
            Control::decode(&oversize),
            Err(BootstrapError::ControlLength)
        ));

        let mut trailing = bytes;
        *trailing.last_mut().unwrap() = 1;
        assert!(matches!(
            Control::decode(&trailing),
            Err(BootstrapError::ControlTrailing)
        ));

        let mut short = bytes.to_vec();
        short.pop();
        assert!(matches!(
            Control::decode(&short),
            Err(BootstrapError::ControlLength)
        ));
        let mut extra = bytes.to_vec();
        extra.push(0);
        assert!(matches!(
            Control::decode(&extra),
            Err(BootstrapError::ControlLength)
        ));

        // Non-UTF8 JSON payload is rejected before any field is trusted.
        let bad_utf8 = frame_json(&[b'{', 0xFF, b'}']);
        assert!(matches!(
            Control::decode(&bad_utf8),
            Err(BootstrapError::ControlJson(_))
        ));
    }

    #[test]
    fn control_rejects_feed_bounds_role_rules_and_target() {
        let mut control = sample_control(Role::Helper);
        control.feed_len = FEED_LEN as u32 + 1;
        assert!(matches!(control.encode(), Err(BootstrapError::FeedLength)));

        let mut control = sample_control(Role::Trial);
        control.feed_len = 1;
        assert!(matches!(
            control.encode(),
            Err(BootstrapError::TrialFeedLength)
        ));

        let mut control = sample_control(Role::Helper);
        control.target.clear();
        assert!(matches!(
            control.encode(),
            Err(BootstrapError::InvalidTarget)
        ));
        control.target = "bad\0path".to_owned();
        assert!(matches!(
            control.encode(),
            Err(BootstrapError::InvalidTarget)
        ));

        // Oversized target exceeds the fixed control section.
        let mut control = sample_control(Role::Helper);
        control.target = "a".repeat(CONTROL_LEN);
        assert!(matches!(
            control.encode(),
            Err(BootstrapError::ControlLength)
        ));

        // Helper may legitimately carry no feed; the bound is inclusive at FEED_LEN.
        let mut control = sample_control(Role::Helper);
        control.feed_len = 0;
        let bytes = control.encode().unwrap();
        assert_eq!(Control::decode(&bytes).unwrap().feed_len, 0);
        control.feed_len = FEED_LEN as u32;
        let bytes = control.encode().unwrap();
        assert_eq!(Control::decode(&bytes).unwrap().feed_len, FEED_LEN as u32);
    }

    #[test]
    fn control_rejects_non_canonical_field_order() {
        let mut value = sample_value(Role::Helper);
        // Reverse insertion order by serializing a freshly built map with a different order.
        let mut object = serde_json::Map::new();
        let canonical = sample_control(Role::Helper);
        object.insert("feed_len".into(), canonical.feed_len.into());
        object.insert("new".into(), value["new"].take());
        object.insert("old".into(), value["old"].take());
        object.insert("target".into(), canonical.target.clone().into());
        object.insert("nonce".into(), value["nonce"].take());
        object.insert("transaction".into(), value["transaction"].take());
        object.insert("role".into(), "Helper".into());
        object.insert("schema".into(), 1.into());
        let json = serde_json::to_vec(&object).unwrap();
        assert!(matches!(
            Control::decode(&frame_json(&json)),
            Err(BootstrapError::NonCanonicalControl)
        ));
    }

    fn frame(role: Role, kind: Kind, code: u8) -> StatusFrame {
        StatusFrame {
            role,
            kind,
            code,
            transaction: [0x33; 16],
            nonce: super::super::image::random_bytes::<16>().unwrap(),
            sequence: 1,
        }
    }

    #[test]
    fn status_frame_roundtrips_all_valid_role_kinds() {
        let cases = [
            (Role::Helper, Kind::BootAccepted, 0),
            (Role::Helper, Kind::BootRejected, 1),
            (Role::Trial, Kind::TrialReady, 0),
            (Role::Trial, Kind::TrialRejected, 2),
            (Role::Trial, Kind::TrialFailed, 255),
        ];
        for (role, kind, code) in cases {
            let frame = frame(role, kind, code);
            let bytes = frame.encode().unwrap();
            assert_eq!(bytes.len(), STATUS_LEN);
            assert_eq!(&bytes[..4], b"BHUF");
            assert_eq!(bytes[4], PROTOCOL_VERSION);
            assert_eq!(StatusFrame::decode(&bytes).unwrap(), frame);
        }
    }

    #[test]
    fn status_frame_rejects_header_and_reserved_corruption() {
        let valid = frame(Role::Helper, Kind::BootAccepted, 0).encode().unwrap();

        let mut bad = valid;
        bad[0] = b'X';
        assert!(matches!(
            StatusFrame::decode(&bad),
            Err(BootstrapError::FrameMagic)
        ));

        let mut bad = valid;
        bad[4] = 2;
        assert!(matches!(
            StatusFrame::decode(&bad),
            Err(BootstrapError::FrameProtocol)
        ));

        let mut bad = valid;
        bad[5] = 0;
        assert!(matches!(
            StatusFrame::decode(&bad),
            Err(BootstrapError::FrameRole)
        ));
        bad[5] = 9;
        assert!(matches!(
            StatusFrame::decode(&bad),
            Err(BootstrapError::FrameRole)
        ));

        let mut bad = valid;
        bad[6] = 0;
        assert!(matches!(
            StatusFrame::decode(&bad),
            Err(BootstrapError::FrameKind)
        ));
        bad[6] = 9;
        assert!(matches!(
            StatusFrame::decode(&bad),
            Err(BootstrapError::FrameKind)
        ));

        let mut bad = valid;
        bad[44] = 1;
        assert!(matches!(
            StatusFrame::decode(&bad),
            Err(BootstrapError::FrameReserved)
        ));

        let mut zero_seq = valid;
        zero_seq[40..44].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            StatusFrame::decode(&zero_seq),
            Err(BootstrapError::FrameSequence)
        ));

        let short = &valid[..STATUS_LEN - 1];
        assert!(matches!(
            StatusFrame::decode(short),
            Err(BootstrapError::FrameLength)
        ));
        let mut extra = valid.to_vec();
        extra.push(0);
        assert!(matches!(
            StatusFrame::decode(&extra),
            Err(BootstrapError::FrameLength)
        ));
    }

    #[test]
    fn status_frame_rejects_cross_role_kinds_and_inconsistent_codes() {
        // Helper roles cannot emit Trial kinds and vice versa.
        for (role, kind) in [
            (Role::Helper, Kind::TrialReady),
            (Role::Helper, Kind::TrialRejected),
            (Role::Helper, Kind::TrialFailed),
            (Role::Trial, Kind::BootAccepted),
            (Role::Trial, Kind::BootRejected),
        ] {
            assert!(matches!(
                frame(role, kind, 1).encode(),
                Err(BootstrapError::FrameRoleKind)
            ));
            let mut bytes = frame(Role::Helper, Kind::BootAccepted, 0).encode().unwrap();
            bytes[5] = role as u8;
            bytes[6] = kind as u8;
            bytes[7] = 1;
            assert!(matches!(
                StatusFrame::decode(&bytes),
                Err(BootstrapError::FrameRoleKind)
            ));
        }

        for (kind, code) in [
            (Kind::BootAccepted, 1),
            (Kind::TrialReady, 1),
            (Kind::BootRejected, 0),
            (Kind::TrialRejected, 0),
            (Kind::TrialFailed, 0),
        ] {
            let role = if matches!(kind, Kind::BootAccepted | Kind::BootRejected) {
                Role::Helper
            } else {
                Role::Trial
            };
            assert!(matches!(
                frame(role, kind, code).encode(),
                Err(BootstrapError::FrameCode)
            ));
        }

        assert!(matches!(
            frame(Role::Helper, Kind::BootAccepted, 0)
                .with_sequence(0)
                .encode(),
            Err(BootstrapError::FrameSequence)
        ));
    }

    impl StatusFrame {
        fn with_sequence(mut self, sequence: u32) -> Self {
            self.sequence = sequence;
            self
        }
    }

    #[test]
    fn argv_parser_accepts_exact_helper_and_trial_locator_lists() {
        let helper = slots(&[
            BOOTSTRAP_MARKER,
            "4",
            "8",
            "12",
            "16",
            "20",
            "24",
            "28",
            "32",
        ])
        .unwrap();
        assert_eq!(helper, Slots::Helper([4, 8, 12, 16, 20, 24, 28, 32]));
        assert_eq!(helper.as_slice().len(), HELPER_SLOTS);

        let trial = slots(&[BOOTSTRAP_MARKER, "40", "44", "48", "52", "56", "60"]).unwrap();
        assert_eq!(trial, Slots::Trial([40, 44, 48, 52, 56, 60]));

        let max = slots(&[BOOTSTRAP_MARKER, "2147483647", "4", "8", "12", "16", "20"]).unwrap();
        assert!(matches!(max, Slots::Trial([2147483647, 4, 8, 12, 16, 20])));
    }

    #[test]
    fn argv_parser_rejects_marker_count_value_and_duplicate_errors() {
        assert!(matches!(slots(&[]), Err(BootstrapError::InvalidMarker)));
        assert!(matches!(
            slots(&[
                "--browser-harbor-update-bootstrap-v2",
                "4",
                "8",
                "12",
                "16",
                "20",
                "24"
            ]),
            Err(BootstrapError::InvalidMarker)
        ));
        // 7 slots matches neither role.
        assert!(matches!(
            slots(&[BOOTSTRAP_MARKER, "4", "8", "12", "16", "20", "24", "28"]),
            Err(BootstrapError::ArgumentCount)
        ));
        // 9 slots is an extra argument.
        assert!(matches!(
            slots(&[
                BOOTSTRAP_MARKER,
                "4",
                "8",
                "12",
                "16",
                "20",
                "24",
                "28",
                "32",
                "36"
            ]),
            Err(BootstrapError::ArgumentCount)
        ));
        // Marker only.
        assert!(matches!(
            slots(&[BOOTSTRAP_MARKER]),
            Err(BootstrapError::ArgumentCount)
        ));
        for bad in ["", "abc", "-4", "+4", "0x10", "4 ", " 4", "4,8", "1e2"] {
            assert!(matches!(
                slots(&[BOOTSTRAP_MARKER, bad, "8", "12", "16", "20", "24"]),
                Err(BootstrapError::InvalidSlot)
            ));
        }
        assert!(matches!(
            slots(&[BOOTSTRAP_MARKER, "0", "8", "12", "16", "20", "24"]),
            Err(BootstrapError::SlotValue)
        ));
        assert!(matches!(
            slots(&[BOOTSTRAP_MARKER, "01", "8", "12", "16", "20", "24"]),
            Err(BootstrapError::InvalidSlot)
        ));
        assert!(matches!(
            slots(&[BOOTSTRAP_MARKER, "2147483648", "8", "12", "16", "20", "24"]),
            Err(BootstrapError::SlotValue)
        ));
        assert!(matches!(
            slots(&[
                BOOTSTRAP_MARKER,
                "999999999999999999999999999",
                "8",
                "12",
                "16",
                "20",
                "24"
            ]),
            Err(BootstrapError::SlotOverflow)
        ));
        assert!(matches!(
            slots(&[BOOTSTRAP_MARKER, "8", "8", "12", "16", "20", "24"]),
            Err(BootstrapError::DuplicateSlot)
        ));

        let mut args: Vec<OsString> = [BOOTSTRAP_MARKER, "4", "8", "12", "16", "20", "24"]
            .iter()
            .map(OsString::from)
            .collect();
        args[1] = OsString::from_wide(&[0xD800]);
        assert!(matches!(
            Slots::parse(args),
            Err(BootstrapError::NonUtf8Argument)
        ));

        let bad_marker = vec![OsString::from_wide(&[0xD800])];
        assert!(matches!(
            Slots::parse(bad_marker),
            Err(BootstrapError::InvalidMarker)
        ));
    }

    #[test]
    fn sections_are_non_inheritable_and_roundtrip_at_exact_bounds() {
        let control = Section::create(SectionKind::Control).unwrap();
        let feed = Section::create(SectionKind::Feed).unwrap();
        let status = Section::create(SectionKind::Status).unwrap();
        for (section, expected) in [
            (&control, CONTROL_LEN),
            (&feed, FEED_LEN),
            (&status, STATUS_LEN),
        ] {
            assert_eq!(section.kind().len(), expected);
            let mut flags = 0u32;
            assert_ne!(
                unsafe { GetHandleInformation(section.handle().as_raw_handle(), &mut flags) },
                0
            );
            assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
        }

        let control_payload: [u8; CONTROL_LEN] = std::array::from_fn(|i| (i % 251) as u8);
        control.write(&control_payload).unwrap();
        assert_eq!(control.read::<CONTROL_LEN>().unwrap(), control_payload);

        let feed_payload: [u8; FEED_LEN] = std::array::from_fn(|i| (i % 253) as u8);
        feed.write(&feed_payload).unwrap();
        assert_eq!(feed.read::<FEED_LEN>().unwrap(), feed_payload);

        let status_payload: [u8; STATUS_LEN] = std::array::from_fn(|i| i as u8);
        status.write(&status_payload).unwrap();
        assert_eq!(status.read::<STATUS_LEN>().unwrap(), status_payload);

        assert!(matches!(
            status.write(&[0u8; STATUS_LEN - 1]),
            Err(BootstrapError::SectionBounds)
        ));
        assert!(matches!(
            status.write(&[0u8; STATUS_LEN + 1]),
            Err(BootstrapError::SectionBounds)
        ));
        assert!(matches!(
            status.read::<CONTROL_LEN>(),
            Err(BootstrapError::SectionBounds)
        ));
    }

    #[test]
    fn section_mapping_enforces_direction_and_real_section_size() {
        let section = Section::create(SectionKind::Status).unwrap();
        let payload: [u8; STATUS_LEN] = std::array::from_fn(|i| i as u8);
        section.write(&payload).unwrap();

        let read_only = Section::from_owned(
            inherit(section.handle().as_raw_handle(), Some(FILE_MAP_READ)).unwrap(),
            SectionKind::Status,
        );
        assert_eq!(read_only.read::<STATUS_LEN>().unwrap(), payload);
        assert!(read_only.write(&payload).is_err());

        let write_only = Section::from_owned(
            inherit(section.handle().as_raw_handle(), Some(FILE_MAP_WRITE)).unwrap(),
            SectionKind::Status,
        );
        assert!(write_only.read::<STATUS_LEN>().is_err());
        write_only.write(&[1u8; STATUS_LEN]).unwrap();

        // A 64-byte section cannot be mapped as an 8192-byte control section.
        let wrong_kind = Section::from_owned(
            inherit(section.handle().as_raw_handle(), None).unwrap(),
            SectionKind::Control,
        );
        assert!(wrong_kind.read::<CONTROL_LEN>().is_err());
    }

    #[test]
    fn events_are_manual_reset_non_inheritable_and_deadline_bounded() {
        let event = Event::create().unwrap();
        let mut flags = 0u32;
        assert_ne!(
            unsafe { GetHandleInformation(event.handle().as_raw_handle(), &mut flags) },
            0
        );
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);

        assert!(matches!(
            event.wait(Instant::now()),
            Err(BootstrapError::Timeout)
        ));
        assert!(matches!(
            event.wait(Instant::now() + Duration::from_millis(1)),
            Err(BootstrapError::Timeout)
        ));

        event.signal().unwrap();
        assert!(event.wait(Instant::now() + Duration::from_secs(1)).is_ok());
        assert!(event.wait(Instant::now() + Duration::from_secs(1)).is_ok());
    }

    fn inheritable_duplicate(handle: HANDLE) -> OwnedHandle {
        let mut duplicated = ptr::null_mut();
        // SAFETY: test-only duplicate of a live handle into an inheritable handle.
        let current = unsafe { GetCurrentProcess() };
        let ok = unsafe {
            DuplicateHandle(
                current,
                handle,
                current,
                &mut duplicated,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        };
        assert_ne!(ok, 0);
        assert!(!duplicated.is_null());
        // SAFETY: DuplicateHandle returned a new handle owned by this test.
        unsafe { OwnedHandle::from_raw_handle(duplicated) }
    }

    #[test]
    fn slot_admission_requires_inheritable_slot_and_preserves_rights_without_closing() {
        let event = Event::create().unwrap();
        // The raw slot of a non-inheritable event is rejected.
        let raw_non_inheritable = event.handle().as_raw_handle() as usize;
        assert!(matches!(
            admit_inherited_slot(raw_non_inheritable),
            Err(BootstrapError::SlotNotInheritable)
        ));
        let mut flags = 0u32;
        assert_ne!(
            unsafe { GetHandleInformation(raw_non_inheritable as HANDLE, &mut flags) },
            0
        );

        let original = inheritable_duplicate(event.handle().as_raw_handle());
        let raw = original.as_raw_handle() as usize;
        let admitted = admit_inherited_slot(raw).unwrap();
        let mut admitted_flags = 0u32;
        assert_ne!(
            unsafe { GetHandleInformation(admitted.as_raw_handle(), &mut admitted_flags) },
            0
        );
        assert_eq!(admitted_flags & HANDLE_FLAG_INHERIT, 0);
        // The original slot was not closed.
        let mut original_flags = 0u32;
        assert_ne!(
            unsafe { GetHandleInformation(raw as HANDLE, &mut original_flags) },
            0
        );
        assert_ne!(original_flags & HANDLE_FLAG_INHERIT, 0);

        // Closing the original slot leaves the admitted duplicate valid with modify rights.
        drop(original);
        assert_ne!(unsafe { SetEvent(admitted.as_raw_handle()) }, 0);
        assert!(event.wait(Instant::now() + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn slot_admission_rejects_zero_out_of_range_and_invalid_handles() {
        for raw in [0usize, MAX_HANDLE_SLOT + 1, usize::MAX] {
            assert!(matches!(
                admit_inherited_slot(raw),
                Err(BootstrapError::SlotValue)
            ));
        }
        assert!(admit_inherited_slot(1).is_err());
    }

    #[test]
    fn slot_admission_accepts_inheritable_section_handle_without_inheriting_flag() {
        let section = Section::create(SectionKind::Feed).unwrap();
        let original = inheritable_duplicate(section.handle().as_raw_handle());
        let admitted = admit_inherited_slot(original.as_raw_handle() as usize).unwrap();
        drop(original);
        let admitted_section = Section::from_owned(admitted, SectionKind::Feed);
        let payload: [u8; FEED_LEN] = std::array::from_fn(|i| (i % 7) as u8);
        admitted_section.write(&payload).unwrap();
        assert_eq!(section.read::<FEED_LEN>().unwrap(), payload);
    }

    #[test]
    fn short_transfer_is_rejected_even_when_win32_reports_success() {
        assert!(matches!(
            check_transfer(1, STATUS_LEN - 1, STATUS_LEN, "fixture short transfer"),
            Err(BootstrapError::ShortTransfer)
        ));
    }

    #[test]
    fn admission_and_publish_reject_control_role_mismatch() {
        let base = std::env::temp_dir();
        let canonical = std::fs::canonicalize(&base).unwrap_or(base);
        let text = canonical.to_string_lossy();
        let base = std::path::PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text));
        let root = tempfile::Builder::new()
            .prefix("harbor bootstrap ")
            .tempdir_in(base)
            .unwrap();
        let directory = super::super::image::Directory::open(root.path()).unwrap();
        let gate = super::super::gate::Gate::new(&directory, "target.exe");
        let shared = gate.shared().unwrap().unwrap();
        let exclusive = gate.upgrade(shared).unwrap().unwrap();

        let channels = HelperChannels::create().unwrap();
        let mut control = sample_control(Role::Helper);
        control.role = Role::Trial;
        control.feed_len = 0;
        channels.control.write(&control.encode().unwrap()).unwrap();
        channels.feed.write(&[0u8; FEED_LEN]).unwrap();
        assert!(matches!(
            channels.publish(&control, &[]),
            Err(BootstrapError::ControlRole)
        ));
        let raw = channels.export(&exclusive).unwrap().into_raw_slots();
        let args: Vec<OsString> = [OsString::from(BOOTSTRAP_MARKER)]
            .into_iter()
            .chain(raw.iter().map(|slot| OsString::from(slot.to_string())))
            .collect();
        assert!(matches!(
            admit_helper(args),
            Err(BootstrapError::ControlRole)
        ));

        let trial_channels = TrialChannels::create().unwrap();
        let helper_control = sample_control(Role::Helper);
        assert!(matches!(
            trial_channels.publish(&helper_control),
            Err(BootstrapError::ControlRole)
        ));
    }
}
