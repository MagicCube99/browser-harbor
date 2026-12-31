//! Process wait, handoff evidence, and the post-commit normal target launcher.

#[cfg(test)]
use std::fs::File;
use std::{
    ffi::OsString,
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr,
    time::Duration,
};

#[cfg(test)]
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE},
    System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        GetCurrentProcess, InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
    },
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{GetExitCodeProcess, WaitForSingleObject},
};

use super::image::wide;
#[cfg(test)]
use super::image::{self, Directory};
use super::{
    WinUpdateError,
    gate::{Exclusive, Reservation},
    image::Image,
};

#[cfg(test)]
pub(super) struct Event(OwnedHandle);

#[cfg(test)]
impl Event {
    pub(super) fn new() -> Result<Self, WinUpdateError> {
        // SAFETY: unnamed, manual-reset event, initially unsignaled, no inherited access.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if raw.is_null() {
            return Err(WinUpdateError::win32("CreateEventW"));
        }
        // SAFETY: CreateEventW supplied a new owned handle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(raw) }))
    }

    pub(super) fn signal(&self) -> Result<(), WinUpdateError> {
        // SAFETY: owned event handle with EVENT_MODIFY_STATE access.
        if unsafe { SetEvent(self.0.as_raw_handle()) } == 0 {
            return Err(WinUpdateError::win32("SetEvent"));
        }
        Ok(())
    }

    pub(super) fn wait(&self, duration: Duration) -> Result<bool, WinUpdateError> {
        wait(&self.0, duration)
    }
}

#[derive(Debug)]
pub(super) struct Child {
    handle: OwnedHandle,
    image: Image,
}

/// No product constructor: a future authenticated bootstrap must bind the
/// initiating process and its final-save signal to this handoff and reservation.
pub(super) struct OldProcess {
    process: Child,
    transaction: [u8; 16],
    reservation: Reservation,
    authorized: OwnedHandle,
}

impl OldProcess {
    #[cfg(test)]
    pub(super) fn consent_fixture(&self) -> Result<bool, WinUpdateError> {
        wait(&self.authorized, Duration::ZERO)
    }

    #[cfg(test)]
    pub(super) fn wait_fixture(&self, duration: Duration) -> Result<Option<u32>, WinUpdateError> {
        self.process.wait(duration)
    }

    pub(super) fn authorized_exit(
        &self,
        old: Image,
        transaction: [u8; 16],
        gate: &Exclusive,
    ) -> Result<bool, WinUpdateError> {
        Ok(self.process.image == old
            && self.transaction == transaction
            && gate.holds(&self.reservation)
            && self.process.wait(Duration::ZERO)? == Some(0)
            && wait(&self.authorized, Duration::ZERO)?)
    }
}

#[cfg(test)]
pub(super) fn spawn_old_fixture(
    directory: &Directory,
    name: &str,
    gate: &Exclusive,
    transaction: [u8; 16],
    ready: &Event,
    release: &Event,
    omitted: &Event,
) -> Result<OldProcess, WinUpdateError> {
    gate.recheck(directory, name)?;
    let consent = Event::new()?;
    let process = spawn_with_signals(
        directory,
        name,
        gate.file(),
        ready,
        release,
        omitted,
        FixtureOptions {
            consent: Some(&consent),
            finish: None,
        },
    )?;
    Ok(OldProcess {
        process,
        transaction,
        reservation: gate.reservation(),
        authorized: consent.0,
    })
}

impl Child {
    pub(super) fn handle(&self) -> &OwnedHandle {
        &self.handle
    }

    pub(super) fn wait(&self, duration: Duration) -> Result<Option<u32>, WinUpdateError> {
        if !wait(&self.handle, duration)? {
            return Ok(None);
        }
        let mut code = 0;
        // SAFETY: live process handle from CreateProcessW with query rights and valid output.
        if unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) } == 0 {
            return Err(WinUpdateError::win32("GetExitCodeProcess"));
        }
        Ok(Some(code))
    }

    /// The image identity recorded for this child at launch. Used together with `wait` to
    /// prove the process still refers to the launched image before commit or rollback.
    pub(super) fn image(&self) -> Image {
        self.image
    }

    /// A trial process may only be treated as exited when its launched image is the expected
    /// transaction image and its wait handle is signaled. An image mismatch is an error.
    pub(super) fn exited_trial(&self, expected: Image) -> Result<bool, WinUpdateError> {
        if self.image != expected {
            return Err(WinUpdateError::Unavailable(
                "trial image does not match the transaction",
            ));
        }
        wait(&self.handle, Duration::ZERO)
    }
}

/// Take ownership of the two handles returned by a successful `CreateProcessW`, duplicate the
/// process handle with only wait and limited-query rights, then close both originals. The
/// narrowed handle cannot terminate, write, or allocate in the child process.
pub(super) fn child_from_process(
    process: PROCESS_INFORMATION,
    image: Image,
) -> Result<Child, WinUpdateError> {
    if process.hProcess.is_null() {
        if !process.hThread.is_null() {
            // SAFETY: CreateProcessW returned this live thread handle and it is owned here.
            drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
        }
        return Err(WinUpdateError::Unavailable(
            "process creation returned no process handle",
        ));
    }
    // SAFETY: CreateProcessW succeeded and returned two new handles owned by this process.
    let full = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
    if !process.hThread.is_null() {
        // SAFETY: CreateProcessW returned this live thread handle and it is owned here.
        drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
    }
    let mut narrowed = ptr::null_mut();
    // SAFETY: `full` is a live process handle. DuplicateHandle creates a new handle in this
    // process requesting only wait and limited-query rights.
    let ok = unsafe {
        let current = GetCurrentProcess();
        DuplicateHandle(
            current,
            full.as_raw_handle(),
            current,
            &mut narrowed,
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            0,
        )
    };
    if ok == 0 || narrowed.is_null() {
        if !narrowed.is_null() {
            // SAFETY: DuplicateHandle reported success but returned an unusable handle.
            drop(unsafe { OwnedHandle::from_raw_handle(narrowed) });
        }
        // Keep the original live process handle: losing the handle after a successful spawn
        // would let callers treat a running child as never launched. Downstream code only
        // uses this handle for wait and limited identity queries.
        return Ok(Child {
            handle: full,
            image,
        });
    }
    // SAFETY: DuplicateHandle returned a new owned handle in this process.
    let narrowed = unsafe { OwnedHandle::from_raw_handle(narrowed) };
    drop(full);
    Ok(Child {
        handle: narrowed,
        image,
    })
}

fn wait(handle: &OwnedHandle, duration: Duration) -> Result<bool, WinUpdateError> {
    // Never allow the INFINITE sentinel, including conversion overflow.
    let ms = u32::try_from(duration.as_millis())
        .ok()
        .filter(|&ms| ms != u32::MAX)
        .ok_or(WinUpdateError::Unavailable("invalid wait interval"))?;
    // SAFETY: live owned Win32 process or event handle, both waitable.
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(WinUpdateError::win32("WaitForSingleObject")),
    }
}

pub(super) fn inherit(handle: HANDLE, rights: Option<u32>) -> Result<OwnedHandle, WinUpdateError> {
    let mut duplicated = ptr::null_mut();
    // SAFETY: accessing our own handle table only; callers supply a live owned handle or the
    // current process pseudo handle. Target receives an inheritable real handle.
    let ok = unsafe {
        let current = GetCurrentProcess();
        DuplicateHandle(
            current,
            handle,
            current,
            &mut duplicated,
            rights.unwrap_or_default(),
            1,
            if rights.is_some() {
                0
            } else {
                DUPLICATE_SAME_ACCESS
            },
        )
    };
    if ok == 0 {
        return Err(WinUpdateError::win32("DuplicateHandle"));
    }
    // SAFETY: a successful duplication created a new owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicated) })
}

pub(super) struct Attributes(Vec<usize>);

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: only constructed after successful initialization; allocation stays live.
        unsafe { DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast()) };
    }
}

impl Attributes {
    pub(super) fn as_mut_ptr(&mut self) -> *mut std::ffi::c_void {
        self.0.as_mut_ptr().cast()
    }

    pub(super) fn new(handles: &[HANDLE]) -> Result<Self, WinUpdateError> {
        let mut size = 0;
        // SAFETY: Win32 size probe uses a null list and valid size output.
        if unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) } != 0
            || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            || !(1..=64 * 1024).contains(&size)
        {
            return Err(WinUpdateError::win32("attribute list size"));
        }
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: aligned, writable storage sized by the probe for one entry.
        if unsafe { InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), 1, 0, &mut size) }
            == 0
        {
            return Err(WinUpdateError::win32("initialize attribute list"));
        }
        let mut attributes = Self(buffer);
        // SAFETY: initialize one handle-list entry referencing this caller's live slice. Caller
        // keeps the list and inheritable real handles alive until after CreateProcessW.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.0.as_mut_ptr().cast(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles),
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            return Err(WinUpdateError::win32("set inherited handle allowlist"));
        }
        Ok(attributes)
    }
}

#[cfg(test)]
struct FixtureOptions<'a> {
    consent: Option<&'a Event>,
    finish: Option<&'a Event>,
}

#[cfg(test)]
pub(super) fn spawn_fixture(
    directory: &Directory,
    name: &str,
    gate: &File,
    ready: &Event,
    release: &Event,
    omitted: &Event,
) -> Result<Child, WinUpdateError> {
    spawn_with_signals(
        directory,
        name,
        gate,
        ready,
        release,
        omitted,
        FixtureOptions {
            consent: None,
            finish: None,
        },
    )
}

#[cfg(test)]
pub(super) fn spawn_trial_fixture(
    directory: &Directory,
    name: &str,
    gate: &Exclusive,
    ready: &Event,
    release: &Event,
    finish: Option<&Event>,
) -> Result<Child, WinUpdateError> {
    gate.recheck(directory, name)?;
    let omitted = Event::new()?;
    spawn_with_signals(
        directory,
        name,
        gate.file(),
        ready,
        release,
        &omitted,
        FixtureOptions {
            consent: None,
            finish,
        },
    )
}

#[cfg(test)]
fn spawn_with_signals(
    directory: &Directory,
    name: &str,
    gate: &File,
    ready: &Event,
    release: &Event,
    omitted: &Event,
    options: FixtureOptions<'_>,
) -> Result<Child, WinUpdateError> {
    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE};
    directory.recheck()?;
    // This source is compiled only by the offline integration target. Both fixed image
    // names are populated by the synthetic fixture builder, never copied from a real app.
    if !matches!(name, "synthetic-peer.exe" | "synthetic 更新.exe") {
        return Err(WinUpdateError::Unavailable("unrecognized synthetic peer"));
    }
    let path = directory.path().join(name);
    let mut locked = image::open(
        &path,
        windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ,
        false,
    )?;
    let image = image::identify(&mut locked, &path)?;
    // SAFETY: GetCurrentProcess returns a pseudo handle valid in this process. Duplicate it
    // to a real handle with only wait/query rights, not terminate or injection rights.
    let parent = inherit(
        unsafe { GetCurrentProcess() },
        Some(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION),
    )?;
    let gate = inherit(gate.as_raw_handle(), None)?;
    let ready = inherit(ready.0.as_raw_handle(), Some(EVENT_MODIFY_STATE))?;
    let release = inherit(release.0.as_raw_handle(), Some(SYNCHRONIZATION_SYNCHRONIZE))?;
    let omitted = inherit(omitted.0.as_raw_handle(), None)?;
    let consent = options
        .consent
        .map(|event| inherit(event.0.as_raw_handle(), Some(EVENT_MODIFY_STATE)))
        .transpose()?;
    let finish = options
        .finish
        .map(|event| inherit(event.0.as_raw_handle(), Some(SYNCHRONIZATION_SYNCHRONIZE)))
        .transpose()?;
    let provided = [&parent, &gate, &ready, &release].map(AsRawHandle::as_raw_handle);
    let inherited: Vec<_> = provided
        .into_iter()
        .chain(
            consent
                .iter()
                .chain(finish.iter())
                .map(AsRawHandle::as_raw_handle),
        )
        .collect();
    let mut attributes = Attributes::new(&inherited)?;
    // The last handles are optional; the omission probe is intentionally not in the allowlist.
    let arg =
        |handle: &Option<OwnedHandle>| handle.as_ref().map_or(0, |h| h.as_raw_handle() as usize);
    let command = format!(
        "\"{}\" {} {} {} {} {} {} {}",
        path.display(),
        provided[0] as usize,
        provided[1] as usize,
        provided[2] as usize,
        provided[3] as usize,
        omitted.as_raw_handle() as usize,
        arg(&consent),
        arg(&finish),
    );
    let mut command = wide(std::ffi::OsStr::new(&command));
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.0.as_mut_ptr().cast();
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: extended startup structure and allowlist are live, command line is a mutable
    // terminated buffer, and both the application and working directory are explicit.
    spawn(
        &path,
        &mut command,
        directory.path(),
        &startup,
        &mut process,
    )?;
    // SAFETY: successful CreateProcessW returns both newly owned handles.
    let (child, _thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(process.hProcess),
            OwnedHandle::from_raw_handle(process.hThread),
        )
    };
    Ok(Child {
        handle: child,
        image,
    })
}

#[cfg(test)]
fn spawn(
    path: &Path,
    command: &mut [u16],
    directory: &Path,
    startup: &STARTUPINFOEXW,
    process: &mut PROCESS_INFORMATION,
) -> Result<(), WinUpdateError> {
    spawn_environment(path, command, directory, startup, None, process)
}

/// Launch the verified target once as a normal application after a committed update: only the
/// quoted target path on the command line (no bootstrap marker or extra arguments), no
/// inherited handles (`bInheritHandles` is false), and the target directory as the working
/// directory. The returned handles are closed immediately; the helper never waits for or
/// terminates the launched process.
pub(super) fn spawn_normal_target(target: &Path, directory: &Path) -> Result<(), WinUpdateError> {
    let application = wide(target.as_os_str());
    let mut command_line = OsString::from("\"");
    command_line.push(target.as_os_str());
    command_line.push("\"");
    let mut command = wide(&command_line);
    let directory = wide(directory.as_os_str());
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: the application path, quoted command line, working directory and startup info
    // are live, writable where required and NUL-terminated for the call. bInheritHandles is 0
    // so no helper handle (gate, gate lock, process or bootstrap channel) is inherited, and
    // the default startup info passes no standard handles.
    if unsafe {
        CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            0,
            ptr::null(),
            directory.as_ptr(),
            &startup,
            &mut process,
        )
    } == 0
    {
        return Err(WinUpdateError::win32("CreateProcessW"));
    }
    // SAFETY: a successful CreateProcessW returns two new handles owned by this process;
    // close both immediately so the helper retains no reference to the normal application.
    unsafe {
        if !process.hProcess.is_null() {
            drop(OwnedHandle::from_raw_handle(process.hProcess));
        }
        if !process.hThread.is_null() {
            drop(OwnedHandle::from_raw_handle(process.hThread));
        }
    }
    Ok(())
}

pub(super) fn spawn_environment(
    path: &Path,
    command: &mut [u16],
    directory: &Path,
    startup: &STARTUPINFOEXW,
    environment: Option<&[u16]>,
    process: &mut PROCESS_INFORMATION,
) -> Result<(), WinUpdateError> {
    use windows_sys::Win32::System::Threading::CREATE_UNICODE_ENVIRONMENT;
    let (path, directory) = (wide(path.as_os_str()), wide(directory.as_os_str()));
    let (environment, flags) = match environment {
        Some(block) if block.ends_with(&[0, 0]) => {
            (block.as_ptr().cast(), CREATE_UNICODE_ENVIRONMENT)
        }
        Some(_) => {
            return Err(WinUpdateError::Unavailable(
                "unterminated launch environment",
            ));
        }
        None => (ptr::null(), 0),
    };
    // SAFETY: all buffers and handles live through the call; the optional Unicode block
    // is double-terminated, and reserved pointers are null.
    if unsafe {
        CreateProcessW(
            path.as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | flags,
            environment,
            directory.as_ptr(),
            &startup.StartupInfo,
            process,
        )
    } == 0
    {
        return Err(WinUpdateError::win32("CreateProcessW"));
    }
    Ok(())
}
