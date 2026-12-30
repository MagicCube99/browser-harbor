use std::{ffi::OsString, io, os::windows::ffi::OsStringExt, path::PathBuf, ptr};

use windows::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};

pub(crate) fn local_app_data() -> io::Result<PathBuf> {
    let mut raw = ptr::null_mut();
    // A null token selects the current user. Flags zero verify the known directory exists.
    // The shell writes a COM-allocated, NUL-terminated path into `raw`.
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, ptr::null_mut(), &mut raw) };
    let path = if result < 0 {
        Err(io::Error::other(format!(
            "SHGetKnownFolderPath failed (HRESULT {result:#010x})"
        )))
    } else if raw.is_null() {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "known folder path is null",
        ))
    } else {
        // Copy the Windows path (including any non-Unicode code units) before freeing it.
        let raw_path = windows::core::PCWSTR(raw);
        let wide = unsafe { raw_path.as_wide() };
        Ok(PathBuf::from(OsString::from_wide(wide)))
    };
    // The API requires freeing the returned pointer even on failure; null is allowed.
    unsafe { CoTaskMemFree(Some(raw.cast())) };
    path
}
