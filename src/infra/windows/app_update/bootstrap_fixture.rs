//! Synthetic bootstrap child compiled only by the Windows integration tests with `rustc`.
//! It performs raw Win32 checks on the inherited slots: exact marker and decimal locator list,
//! working directory, directional section mapping, event signalling/waiting, process query and
//! gate rights, then reports a fixed status frame and waits for a parent release. It never
//! links production code and never uses environment or arguments as authority.

use std::{ffi::c_void, process::ExitCode};

type Handle = *mut c_void;

const MARKER: &str = "--browser-harbor-update-bootstrap-v1";
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const WAIT_FAILED: u32 = u32::MAX;
const FILE_MAP_WRITE: u32 = 0x0002;
const FILE_MAP_READ: u32 = 0x0004;
const FILE_TYPE_DISK: u32 = 1;
const HANDLE_FLAG_INHERIT: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetHandleInformation(handle: Handle, flags: *mut u32) -> i32;
    fn GetModuleFileNameW(module: Handle, filename: *mut u16, size: u32) -> u32;
    fn GetCurrentDirectoryW(len: u32, buf: *mut u16) -> u32;
    fn MapViewOfFile(
        mapping: Handle,
        access: u32,
        off_high: u32,
        off_low: u32,
        len: usize,
    ) -> *mut c_void;
    fn UnmapViewOfFile(base: *const c_void) -> i32;
    fn ReadProcessMemory(
        process: Handle,
        base: *const c_void,
        buf: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn WriteProcessMemory(
        process: Handle,
        base: *mut c_void,
        buf: *const c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn GetProcessId(process: Handle) -> u32;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn SetEvent(handle: Handle) -> i32;
    fn GetFileType(handle: Handle) -> u32;
    fn SetEndOfFile(handle: Handle) -> i32;
}

fn read_mapped(handle: Handle, access: u32, len: usize, out: &mut [u8]) -> bool {
    // SAFETY: fixture-only mapping of a live inherited section handle with the requested access.
    let view = unsafe { MapViewOfFile(handle, access, 0, 0, len) };
    if view.is_null() {
        return false;
    }
    let mut read = 0usize;
    // SAFETY: `view` is a live mapped base; copying into the local slice of the same length.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            view,
            out.as_mut_ptr().cast(),
            out.len(),
            &mut read,
        )
    };
    // SAFETY: `view` came from MapViewOfFile and is unmapped once.
    unsafe { UnmapViewOfFile(view) };
    ok != 0 && read == out.len()
}

fn write_mapped(handle: Handle, access: u32, len: usize, bytes: &[u8]) -> bool {
    // SAFETY: fixture-only mapping of a live inherited section handle with the requested access.
    let view = unsafe { MapViewOfFile(handle, access, 0, 0, len) };
    if view.is_null() {
        return false;
    }
    let mut written = 0usize;
    // SAFETY: `view` is a live writable mapped base; copying `bytes.len()` initialized bytes.
    let ok = unsafe {
        WriteProcessMemory(
            GetCurrentProcess(),
            view,
            bytes.as_ptr().cast(),
            bytes.len(),
            &mut written,
        )
    };
    // SAFETY: `view` came from MapViewOfFile and is unmapped once.
    unsafe { UnmapViewOfFile(view) };
    ok != 0 && written == bytes.len()
}

fn map_fails(handle: Handle, access: u32, len: usize) -> bool {
    // SAFETY: fixture-only access probe on a live inherited section handle.
    let view = unsafe { MapViewOfFile(handle, access, 0, 0, len) };
    if view.is_null() {
        return true;
    }
    // SAFETY: `view` came from MapViewOfFile and is unmapped once.
    unsafe { UnmapViewOfFile(view) };
    false
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn status_frame(role: u8, kind: u8) -> [u8; 64] {
    let mut bytes = [0u8; 64];
    bytes[..4].copy_from_slice(b"BHUF");
    bytes[4] = 1;
    bytes[5] = role;
    bytes[6] = kind;
    bytes[7] = 0;
    bytes[8..24].fill(0x11);
    bytes[24..40].fill(0x22);
    bytes[40..44].copy_from_slice(&1u32.to_le_bytes());
    bytes
}

fn own_directory() -> Option<String> {
    let mut buf = vec![0u16; 32_768];
    // SAFETY: null module selects the current executable; buffer is valid for its length.
    let len =
        unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) }
            as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..len]);
    let split = text.rfind('\\')?;
    Some(text[..split].to_ascii_lowercase())
}

fn current_directory() -> Option<String> {
    let mut buf = vec![0u16; 32_768];
    // SAFETY: writable UTF-16 buffer with its capacity in code units.
    let len = unsafe { GetCurrentDirectoryW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    Some(
        String::from_utf16_lossy(&buf[..len])
            .trim_end_matches('\\')
            .to_ascii_lowercase(),
    )
}

fn check_process(handle: Handle) -> bool {
    // SAFETY: fixture-only queries on a live inherited process handle.
    unsafe {
        if GetProcessId(handle) == 0 {
            return false;
        }
        let mut code = 0u32;
        if GetExitCodeProcess(handle, &mut code) == 0 {
            return false;
        }
        WaitForSingleObject(handle, 0) != WAIT_FAILED
    }
}

fn check_gate(handle: Handle) -> bool {
    // SAFETY: fixture-only queries on a live inherited gate file handle.
    unsafe {
        if GetFileType(handle) != FILE_TYPE_DISK || WaitForSingleObject(handle, 0) == WAIT_FAILED {
            return false;
        }
        // The restricted gate handle has no FILE_WRITE_DATA; the empty lock file must not be
        // truncatable.
        SetEndOfFile(handle) == 0
    }
}

fn probe_omitted(feed: &[u8]) {
    if cfg!(probe_omitted) {
        // The parent stores its omitted inheritable handle locator in unused feed bytes.
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&feed[16..24]);
        let raw = u64::from_le_bytes(bytes) as usize;
        if raw != 0 {
            // SAFETY: fixture-only omission probe; the parent verifies its event object was
            // never signaled because this handle number was not inherited.
            unsafe { SetEvent(raw as Handle) };
        }
    }
}

fn run_helper(h: &[Handle; 8]) -> u8 {
    if cfg!(early_exit) {
        return 23;
    }
    let mut control = [0u8; 512];
    if !read_mapped(h[0], FILE_MAP_READ, 8_192, &mut control)
        || !contains(&control, br#""schema":1,"role":"Helper""#)
        || !map_fails(h[0], FILE_MAP_WRITE, 8_192)
    {
        return 73;
    }
    let Some(tx) = parse_array16(&control, br#""transaction":"#) else {
        return 73;
    };
    let Some(nonce) = parse_array16(&control, br#""nonce":"#) else {
        return 73;
    };
    let mut feed = [0u8; 32];
    if !read_mapped(h[1], FILE_MAP_READ, 32_768, &mut feed)
        || &feed[..16] != b"BHFEED-SYNTHETIC"
        || !map_fails(h[1], FILE_MAP_WRITE, 32_768)
    {
        return 74;
    }
    probe_omitted(&feed);
    if map_fails(h[2], FILE_MAP_WRITE, 64) || !map_fails(h[2], FILE_MAP_READ, 64) {
        return 75;
    }
    if cfg!(silent) {
        // Never signal readiness; wait only for the parent's abort so the fixture exits.
        // SAFETY: fixture-only wait on a live inherited wait-only event handle.
        return if unsafe { WaitForSingleObject(h[5], 10_000) } == WAIT_OBJECT_0 {
            0
        } else {
            76
        };
    }
    let wait_abort = cfg!(boot_tx)
        || cfg!(boot_nonce)
        || cfg!(boot_role)
        || cfg!(boot_kind)
        || cfg!(boot_code)
        || cfg!(boot_reserved)
        || cfg!(boot_reject)
        || cfg!(no_frame)
        || cfg!(accepted_wait_abort);
    if !cfg!(no_frame) {
        let mut frame = if cfg!(boot_reject) {
            let mut frame = status_frame(1, 2);
            frame[7] = 7;
            frame
        } else {
            status_frame(1, 1)
        };
        frame[8..24].copy_from_slice(&tx);
        frame[24..40].copy_from_slice(&nonce);
        if cfg!(boot_tx) {
            frame[8..24].fill(0x33);
        }
        if cfg!(boot_nonce) {
            frame[24..40].fill(0x44);
        }
        if cfg!(boot_role) {
            frame[5] = 2;
            frame[6] = 3;
        }
        if cfg!(boot_kind) {
            frame[6] = 3;
        }
        if cfg!(boot_code) {
            frame[7] = 1;
        }
        if cfg!(boot_reserved) {
            frame[44] = 1;
        }
        if !write_mapped(h[2], FILE_MAP_WRITE, 64, &frame) {
            return 75;
        }
    }
    // Check the wait-only authorization/abort handles before signaling helper_ready:
    // once ready is signaled the parent may immediately authorize old exit, which would
    // otherwise race the not-yet-signaled assertion below.
    // SAFETY: fixture-only event operations on live inherited handles.
    unsafe {
        if SetEvent(h[4]) != 0 || WaitForSingleObject(h[4], 0) != WAIT_TIMEOUT {
            return 76;
        }
        if SetEvent(h[5]) != 0 || WaitForSingleObject(h[5], 0) != WAIT_TIMEOUT {
            return 76;
        }
    }
    if !check_process(h[6]) {
        return 77;
    }
    if !check_gate(h[7]) {
        return 78;
    }
    // SAFETY: fixture-only event operations on live inherited handles; publish readiness
    // only after all handle checks have completed.
    unsafe {
        if SetEvent(h[3]) == 0 || WaitForSingleObject(h[3], 0) != WAIT_FAILED {
            return 75;
        }
    }
    let release = if wait_abort { h[5] } else { h[4] };
    let late_exit = cfg!(accepted_late_exit);
    let wait_ms = if late_exit { 800 } else { 10_000 };
    // SAFETY: parent signals old_frozen or old_abort to release the fixture; finite wait.
    match unsafe { WaitForSingleObject(release, wait_ms) } {
        WAIT_OBJECT_0 => 0,
        _ if late_exit => 23,
        _ => 76,
    }
}

fn parse_array16(control: &[u8], key: &[u8]) -> Option<[u8; 16]> {
    let found = control
        .windows(key.len())
        .position(|window| window == key)?
        + key.len();
    let rest = &control[found..];
    let open = rest.iter().position(|&byte| byte == b'[')?;
    let mut out = [0u8; 16];
    let mut index = 0usize;
    let mut pos = open + 1;
    while index < 16 {
        while pos < rest.len() && (rest[pos] == b' ' || rest[pos] == b',') {
            pos += 1;
        }
        if pos >= rest.len() || rest[pos] == b']' {
            return None;
        }
        let mut value = 0u32;
        let mut digits = 0usize;
        while pos < rest.len() && rest[pos].is_ascii_digit() {
            value = value
                .checked_mul(10)?
                .checked_add(u32::from(rest[pos] - b'0'))?;
            digits += 1;
            pos += 1;
        }
        if digits == 0 || value > 255 {
            return None;
        }
        out[index] = value as u8;
        index += 1;
    }
    while pos < rest.len() && rest[pos] == b' ' {
        pos += 1;
    }
    if rest.get(pos) != Some(&b']') {
        return None;
    }
    Some(out)
}

fn run_trial(h: &[Handle; 6]) -> u8 {
    let mut control = [0u8; 1024];
    if !read_mapped(h[0], FILE_MAP_READ, 8_192, &mut control)
        || !contains(&control, br#""schema":1,"role":"Trial""#)
        || !map_fails(h[0], FILE_MAP_WRITE, 8_192)
    {
        return 80;
    }
    if map_fails(h[1], FILE_MAP_WRITE, 64) || !map_fails(h[1], FILE_MAP_READ, 64) {
        return 81;
    }
    let Some(tx) = parse_array16(&control, br#""transaction":"#) else {
        return 85;
    };
    let Some(nonce) = parse_array16(&control, br#""nonce":"#) else {
        return 85;
    };
    if cfg!(trial_exit_early) {
        return 23;
    }
    if cfg!(trial_silent) {
        if !check_process(h[4]) {
            return 83;
        }
        if !check_gate(h[5]) {
            return 84;
        }
        // Wait bounded for a receipt that never arrives, then exit naturally.
        // SAFETY: fixture-only wait on a live inherited wait-only event handle.
        return if unsafe { WaitForSingleObject(h[3], 1_200) } == WAIT_OBJECT_0 {
            0
        } else {
            82
        };
    }
    if cfg!(trial_late) {
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    let mut frame = [0u8; 64];
    frame[..4].copy_from_slice(b"BHUF");
    frame[4] = 1;
    frame[5] = 2;
    frame[6] = if cfg!(trial_reject) {
        4
    } else if cfg!(trial_fail) {
        5
    } else {
        3
    };
    frame[7] = if cfg!(trial_reject) {
        3
    } else if cfg!(trial_fail) {
        4
    } else {
        0
    };
    frame[8..24].copy_from_slice(&tx);
    frame[24..40].copy_from_slice(&nonce);
    frame[40..44].copy_from_slice(&1u32.to_le_bytes());
    if cfg!(trial_invalid_magic) {
        frame[0] = b'X';
    }
    if cfg!(trial_mismatch_tx) {
        frame[8] ^= 0xFF;
    }
    if cfg!(trial_mismatch_nonce) {
        frame[24] ^= 0xFF;
    }
    if cfg!(trial_seq2) {
        frame[40..44].copy_from_slice(&2u32.to_le_bytes());
    }
    if !write_mapped(h[1], FILE_MAP_WRITE, 64, &frame) {
        return 81;
    }
    // Check the wait-only commit receipt and inherited process/gate slots before
    // signaling trial_status; otherwise the parent may release the trial immediately
    // after seeing the status frame and race these not-yet-signaled assertions.
    // SAFETY: fixture-only event operations on live inherited handles.
    unsafe {
        if SetEvent(h[3]) != 0 || WaitForSingleObject(h[3], 0) != WAIT_TIMEOUT {
            return 82;
        }
    }
    if !check_process(h[4]) {
        return 83;
    }
    if !check_gate(h[5]) {
        return 84;
    }
    // SAFETY: fixture-only event operations on live inherited handles; publish readiness
    // only after all checks have completed.
    unsafe {
        if SetEvent(h[2]) == 0 || WaitForSingleObject(h[2], 0) != WAIT_FAILED {
            return 81;
        }
    }
    if cfg!(trial_ready_exit) {
        return 0;
    }
    if cfg!(trial_ready_exit_delay) {
        std::thread::sleep(std::time::Duration::from_millis(300));
        return 0;
    }
    if cfg!(trial_reject)
        || cfg!(trial_fail)
        || cfg!(trial_invalid_magic)
        || cfg!(trial_mismatch_tx)
        || cfg!(trial_mismatch_nonce)
        || cfg!(trial_seq2)
    {
        // Stay alive briefly so the helper observes the status frame before process exit.
        std::thread::sleep(std::time::Duration::from_millis(100));
        return if cfg!(trial_reject) {
            5
        } else if cfg!(trial_fail) {
            6
        } else {
            7
        };
    }
    let wait_ms = if cfg!(trial_late) || cfg!(trial_short_receipt) {
        800
    } else {
        10_000
    };
    // SAFETY: parent signals commit_receipt to release the fixture; finite wait.
    if unsafe { WaitForSingleObject(h[3], wait_ms) } != WAIT_OBJECT_0 {
        return 82;
    }
    if cfg!(trial_fail_after_receipt) {
        return 82;
    }
    if cfg!(trial_slow_exit) {
        std::thread::sleep(std::time::Duration::from_millis(1_200));
    }
    0
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if (args.len() != 9 && args.len() != 7) || args[0] != MARKER {
        return ExitCode::from(70);
    }
    let mut slots = Vec::with_capacity(args.len() - 1);
    for arg in &args[1..] {
        if arg.is_empty()
            || !arg.bytes().all(|byte| byte.is_ascii_digit())
            || (arg.len() > 1 && arg.starts_with('0'))
        {
            return ExitCode::from(70);
        }
        let Ok(value) = arg.parse::<usize>() else {
            return ExitCode::from(70);
        };
        if value == 0 || value > i32::MAX as usize || slots.contains(&value) {
            return ExitCode::from(70);
        }
        slots.push(value);
    }
    if own_directory().is_none() || own_directory() != current_directory() {
        return ExitCode::from(72);
    }
    for &slot in &slots {
        let mut flags = 0u32;
        // SAFETY: query flags for an inherited handle number without taking ownership.
        if unsafe { GetHandleInformation(slot as Handle, &mut flags) } == 0
            || flags & HANDLE_FLAG_INHERIT == 0
        {
            return ExitCode::from(71);
        }
    }
    let handles: Vec<Handle> = slots.iter().map(|&slot| slot as Handle).collect();
    let code = match handles.as_slice() {
        [a, b, c, d, e, f, g, h] => run_helper(&[*a, *b, *c, *d, *e, *f, *g, *h]),
        [a, b, c, d, e, f] => run_trial(&[*a, *b, *c, *d, *e, *f]),
        _ => 70,
    };
    ExitCode::from(code)
}
