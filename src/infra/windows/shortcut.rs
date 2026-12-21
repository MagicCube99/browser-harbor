//! Browser Root shortcut creation through the Windows Shell COM interfaces.

use std::{
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use thiserror::Error;
use windows::{
    Win32::{
        Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile,
        },
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::{Error as WindowsError, Interface, PCWSTR},
};

#[derive(Debug, Error)]
pub enum ShortcutError {
    #[error("browser root does not exist: {0}")]
    BrowserRoot(PathBuf),
    #[error("browser executable does not exist: {0}")]
    Executable(PathBuf),
    #[error("could not initialize COM for shortcut creation: {0}")]
    Initialize(#[source] WindowsError),
    #[error("could not create the Windows Shell link object: {0}")]
    Shell(#[source] WindowsError),
    #[error("could not configure the Windows Shell link: {0}")]
    Configure(#[source] WindowsError),
    #[error("could not save the shortcut file: {0}")]
    Persist(#[source] WindowsError),
    #[error("Windows Shell reported success but did not create {0}")]
    Missing(PathBuf),
}

/// Keeps COM initialized on the current thread for the lifetime of a shortcut operation.
struct ComGuard {
    uninitialize: bool,
}

impl ComGuard {
    fn initialize() -> Result<Self, WindowsError> {
        // SAFETY: `CoInitializeEx` accepts a null reserved pointer (mapped from `None`)
        // and only affects the calling thread. We call it exactly once per guard; the
        // matching `CoUninitialize` runs in `Drop` only when this call actually
        // initialized a new apartment reference (S_OK or S_FALSE).
        let result =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if result == S_OK || result == S_FALSE {
            Ok(Self { uninitialize: true })
        } else if result == RPC_E_CHANGED_MODE {
            // The thread was already initialized in a different apartment model.
            // COM is still usable here, but this call added no reference count to balance.
            Ok(Self {
                uninitialize: false,
            })
        } else {
            Err(WindowsError::from_hresult(result))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninitialize {
            // SAFETY: balances the successful `CoInitializeEx` call made by
            // `ComGuard::initialize` on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub fn create_browser_shortcut(
    browser_root: &Path,
    display_name: &str,
    executable: &Path,
) -> Result<PathBuf, ShortcutError> {
    if !browser_root.is_dir() {
        return Err(ShortcutError::BrowserRoot(browser_root.to_path_buf()));
    }
    if !executable.is_file() {
        return Err(ShortcutError::Executable(executable.to_path_buf()));
    }
    let shortcut = browser_root.join(format!("{display_name}.lnk"));
    let working_directory = executable
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(browser_root);

    let _com = ComGuard::initialize().map_err(ShortcutError::Initialize)?;

    let link: IShellLinkW = unsafe {
        // SAFETY: COM is initialized on this thread by `_com`. `ShellLink` is the
        // registered CLSID of the in-process Shell Link object, and a null outer
        // unknown requests a direct instance owned by the returned interface.
        CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
    }
    .map_err(ShortcutError::Shell)?;

    let target = wide_null(executable.as_os_str());
    let working_directory = wide_null(working_directory.as_os_str());
    unsafe {
        // SAFETY: `link` is a live `IShellLinkW`; every string pointer is a local
        // NUL-terminated wide buffer that outlives the call.
        link.SetPath(PCWSTR::from_raw(target.as_ptr()))
            .map_err(ShortcutError::Configure)?;
        link.SetWorkingDirectory(PCWSTR::from_raw(working_directory.as_ptr()))
            .map_err(ShortcutError::Configure)?;
        link.SetIconLocation(PCWSTR::from_raw(target.as_ptr()), 0)
            .map_err(ShortcutError::Configure)?;
    }

    let persist: IPersistFile = link.cast().map_err(ShortcutError::Persist)?;
    let shortcut_path = wide_null(shortcut.as_os_str());
    unsafe {
        // SAFETY: `persist` is a live `IPersistFile` queried from the same Shell Link
        // object; `shortcut_path` is a local NUL-terminated wide buffer. `remember`
        // updates the object's current file to the saved shortcut path.
        persist.Save(PCWSTR::from_raw(shortcut_path.as_ptr()), true)
    }
    .map_err(ShortcutError::Persist)?;

    if !shortcut.is_file() {
        return Err(ShortcutError::Missing(shortcut));
    }
    Ok(shortcut)
}

fn wide_null(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        ptr,
    };

    use tempfile::tempdir;
    use windows::{
        Win32::{
            System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ},
            UI::Shell::{IShellLinkW, SLGP_RAWPATH, ShellLink},
        },
        core::{Interface, PCWSTR},
    };

    use super::{ComGuard, create_browser_shortcut, wide_null};

    #[test]
    fn creates_shortcut_in_browser_root() {
        let root = tempdir().unwrap();
        let windows = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
        let executable = root.path().join("chrome.exe");
        fs::copy(
            PathBuf::from(windows).join(r"System32\notepad.exe"),
            &executable,
        )
        .unwrap();

        let shortcut = create_browser_shortcut(root.path(), "Chrome", &executable).unwrap();

        assert_eq!(shortcut, root.path().join("Chrome.lnk"));
        assert!(fs::metadata(&shortcut).unwrap().len() > 0);
        let (target, _) = read_shortcut(&shortcut);
        assert_same_path(&target, &executable);
    }

    #[test]
    fn overwrites_existing_shortcut_with_new_target() {
        let root = tempdir().unwrap();
        let windows = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
        let notepad = PathBuf::from(windows).join(r"System32\notepad.exe");
        let first_dir = root.path().join("first");
        let second_dir = root.path().join("second");
        fs::create_dir(&first_dir).unwrap();
        fs::create_dir(&second_dir).unwrap();
        let first = first_dir.join("chrome.exe");
        let second = second_dir.join("chrome.exe");
        fs::copy(&notepad, &first).unwrap();
        fs::copy(&notepad, &second).unwrap();

        let shortcut = create_browser_shortcut(root.path(), "Chrome", &first).unwrap();
        let (initial_target, initial_working_dir) = read_shortcut(&shortcut);
        assert_same_path(&initial_target, &first);
        assert_same_path(&initial_working_dir, &first_dir);

        create_browser_shortcut(root.path(), "Chrome", &second).unwrap();

        let (target, working_dir) = read_shortcut(&shortcut);
        assert_same_path(&target, &second);
        assert_same_path(&working_dir, &second_dir);
    }

    fn assert_same_path(actual: &str, expected: &Path) {
        // Canonicalize both sides so 8.3 short names (for example on CI runners)
        // and long names compare as the same path.
        let actual = fs::canonicalize(actual).unwrap();
        let expected = fs::canonicalize(expected).unwrap();
        assert_eq!(actual, expected);
    }

    fn read_shortcut(shortcut: &Path) -> (String, String) {
        let _com = ComGuard::initialize().unwrap();
        let link: IShellLinkW =
            unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let persist: IPersistFile = link.cast().unwrap();
        let shortcut_path = wide_null(shortcut.as_os_str());
        unsafe { persist.Load(PCWSTR::from_raw(shortcut_path.as_ptr()), STGM_READ) }.unwrap();

        let mut target = vec![0u16; 1024];
        unsafe { link.GetPath(&mut target, ptr::null_mut(), SLGP_RAWPATH.0 as u32) }.unwrap();
        let mut working_dir = vec![0u16; 1024];
        unsafe { link.GetWorkingDirectory(&mut working_dir) }.unwrap();
        (decode_wide(&target), decode_wide(&working_dir))
    }

    fn decode_wide(buffer: &[u16]) -> String {
        let len = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..len])
    }
}
