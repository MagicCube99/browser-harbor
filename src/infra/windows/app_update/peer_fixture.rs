//! Built only into throwaway child executables by the Windows integration tests.

use std::{ffi::c_void, process::ExitCode};

type Handle = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: Handle) -> i32;
    fn GetHandleInformation(handle: Handle, flags: *mut u32) -> i32;
    fn GetExitCodeProcess(handle: Handle, code: *mut u32) -> i32;
    fn SetEvent(handle: Handle) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("--wait-fixture") {
        let code = raw
            .get(1)
            .and_then(|value| value.parse::<u8>().ok())
            .unwrap_or(2);
        let delay = raw
            .get(2)
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
            .min(60_000);
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        return ExitCode::from(code);
    }
    let args: Vec<_> = raw
        .iter()
        .filter_map(|value| value.parse::<usize>().ok())
        .map(|value| value as Handle)
        .collect();
    let [parent, gate, ready, release, omitted, consent, finish] = args[..] else {
        return ExitCode::from(80);
    };
    let (mut flags, mut code) = (0, 0);
    // SAFETY: the inherited values are Win32 handles; the omission probe only uses
    // a validating API. A numeric slot may be reused, so the parent verifies that
    // the actual omitted event object (not a handle number) was never signaled.
    unsafe {
        SetEvent(omitted);
        if GetHandleInformation(gate, &mut flags) == 0
            || GetExitCodeProcess(parent, &mut code) == 0
            || code != 259
            || WaitForSingleObject(parent, 0) != 258
        {
            return ExitCode::from(81);
        }
        // Synthetic final-save consent, written only by the old fixture, not a product save.
        if !consent.is_null() && !cfg!(no_consent) && SetEvent(consent) == 0 {
            return ExitCode::from(83);
        }
        if cfg!(early_exit) {
            return ExitCode::from(23);
        }
        if (!cfg!(late_ready) && SetEvent(ready) == 0)
            || WaitForSingleObject(release, 5_000) != 0
            || (cfg!(late_ready) && SetEvent(ready) == 0)
            || (!finish.is_null() && WaitForSingleObject(finish, 5_000) != 0)
            || CloseHandle(gate) == 0
        {
            return ExitCode::from(82);
        }
    }
    ExitCode::SUCCESS
}
