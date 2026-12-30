//! Path and file identity checks shared by the dormant transaction and Windows fixtures.

use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Seek},
    mem::MaybeUninit,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TYPE_DISK, FileDispositionInfo, FileIdInfo, GetDriveTypeW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW,
    GetVolumeInformationByHandleW, SYNCHRONIZE, SetFileInformationByHandle, VOLUME_NAME_DOS,
};

use super::WinUpdateError;

pub(super) const MAX_IMAGE: u64 = 10 * 1024 * 1024;
const DRIVE_FIXED: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Id {
    pub(super) volume: u64,
    pub(super) file: [u8; 16],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Image {
    pub(super) id: Id,
    pub(super) len: u64,
    pub(super) digest: [u8; 32],
}

#[derive(Debug)]
pub(super) struct Directory {
    path: PathBuf,
    id: Id,
    // Without delete sharing, ancestor names cannot move underneath path-based Win32 APIs.
    // Keep every handle alive through the last path-based operation.
    chain: Vec<File>,
}

impl Directory {
    pub(super) fn open(path: &Path) -> Result<Self, WinUpdateError> {
        let path = disk_path(path)?;
        let mut ancestors: Vec<_> = path.ancestors().collect();
        let root = ancestors
            .pop()
            .ok_or_else(|| WinUpdateError::unsafe_path(&path))?;
        // SAFETY: validated, terminated DOS root is alive for the call.
        if unsafe { GetDriveTypeW(wide(root.as_os_str()).as_ptr()) } != DRIVE_FIXED {
            return Err(WinUpdateError::unsafe_path(root));
        }
        let root_file = open(root, FILE_SHARE_READ | FILE_SHARE_WRITE, true)?;
        let root_id = inspect(&root_file, root, true)?;
        check_ntfs(&root_file, root)?;
        let mut id = root_id;
        let mut chain = vec![root_file];
        for part in ancestors.into_iter().rev() {
            let file = open(part, FILE_SHARE_READ | FILE_SHARE_WRITE, true)?;
            id = inspect(&file, part, true)?;
            if id.volume != root_id.volume {
                return Err(WinUpdateError::unsafe_path(part));
            }
            chain.push(file);
        }
        Ok(Self { path, id, chain })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn id(&self) -> Id {
        self.id
    }

    pub(super) fn check_chain(
        &self,
        mut check: impl FnMut(&File, &Path, bool) -> Result<(), WinUpdateError>,
    ) -> Result<(), WinUpdateError> {
        for (index, (file, path)) in self
            .chain
            .iter()
            .rev()
            .zip(self.path.ancestors())
            .enumerate()
        {
            check(file, path, index == 0)?;
        }
        Ok(())
    }

    pub(super) fn recheck(&self) -> Result<(), WinUpdateError> {
        let pinned = self
            .chain
            .last()
            .ok_or_else(|| WinUpdateError::unsafe_path(&self.path))?;
        let reopened = open(&self.path, FILE_SHARE_READ | FILE_SHARE_WRITE, true)?;
        if inspect(pinned, &self.path, true)? != self.id
            || inspect(&reopened, &self.path, true)? != self.id
        {
            return Err(WinUpdateError::unsafe_path(&self.path));
        }
        Ok(())
    }
}

pub(super) fn open(path: &Path, share: u32, directory: bool) -> Result<File, WinUpdateError> {
    let flags = FILE_FLAG_OPEN_REPARSE_POINT
        | if directory {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    OpenOptions::new()
        .read(true)
        .share_mode(share)
        .custom_flags(flags)
        .open(path)
        .map_err(|source| WinUpdateError::io(path, source))
}

pub(super) fn read_file(path: &Path) -> Result<File, WinUpdateError> {
    open(
        path,
        FILE_SHARE_READ | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE,
        false,
    )
}

pub(super) fn identify(file: &mut File, path: &Path) -> Result<Image, WinUpdateError> {
    let id = inspect(file, path, false)?;
    let bound = file
        .metadata()
        .map_err(|err| WinUpdateError::io(path, err))?
        .len();
    if !(1..=MAX_IMAGE).contains(&bound) {
        return Err(WinUpdateError::unsafe_path(path));
    }
    file.rewind().map_err(|err| WinUpdateError::io(path, err))?;
    let mut input = file.take(bound + 1);
    let mut digest = Sha256::new();
    let len = io::copy(&mut input, &mut digest).map_err(|err| WinUpdateError::io(path, err))?;
    if len != bound {
        return Err(WinUpdateError::unsafe_path(path));
    }
    Ok(Image {
        id,
        len,
        digest: digest.finalize().into(),
    })
}

/// Delete exactly one known regular file by handle. The open does not follow reparse points,
/// requests only delete/read/attribute rights and allows sharing only for readers. Before
/// marking delete-on-close the handle's disk type, single link, final normalized path, file
/// identity, size and SHA-256 must all equal `expected`. On any mismatch or error the file is
/// left untouched; the only mutation is the delete disposition set after verification.
///
/// On NTFS a pre-existing reader that granted `FILE_SHARE_DELETE` allows the disposition and
/// keeps the name delete-pending until that reader closes, so `Ok(())` means the disposition
/// was set and this handle closed, not that another delete-sharing reader's name is already
/// gone. A reader without delete sharing fails the open with a sharing violation and leaves
/// the bytes intact. The function never retries, waits or touches other handles.
pub(super) fn delete_verified_by_handle(
    path: &Path,
    expected: Image,
) -> Result<(), WinUpdateError> {
    let path = disk_path(path)?;
    let mut file = OpenOptions::new()
        .access_mode(DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_READ_DATA)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .map_err(|source| WinUpdateError::io(&path, source))?;
    if identify(&mut file, &path)? != expected {
        return Err(WinUpdateError::unsafe_path(&path));
    }
    mark_delete_by_handle(&file)?;
    // Dropping the final handle performs the pending deletion.
    drop(file);
    Ok(())
}

/// Verify that one regular non-reparse single-link file at the exact normalized path can be
/// opened with delete access and is not read-only or larger than `max_len`. This performs no
/// mutation; it lets restricted cleanup detect a locked or read-only artifact before deleting
/// any other known staging file. Sharing violations from other open handles are reported as
/// I/O errors.
#[allow(
    dead_code,
    reason = "normal startup restricted cleanup is exercised by lib tests, not the fixture integration target"
)]
pub(super) fn check_deletable_regular(
    path: &Path,
    max_len: Option<u64>,
) -> Result<(), WinUpdateError> {
    let path = disk_path(path)?;
    let file = OpenOptions::new()
        .access_mode(DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .map_err(|source| WinUpdateError::io(&path, source))?;
    inspect(&file, &path, false)?;
    check_regular_metadata(&file, &path, max_len)?;
    Ok(())
}

/// Delete one verified regular non-reparse single-link file by handle without requiring a
/// digest. Only the fixed small record/guidance/partial-download names use this after their
/// path, type, link count, normalized spelling, size and read-only state were checked. The
/// delete disposition is requested only after all checks, and the handle is opened without
/// following reparse points and with read-only sharing.
#[allow(
    dead_code,
    reason = "normal startup restricted cleanup is exercised by lib tests, not the fixture integration target"
)]
pub(super) fn delete_regular_by_handle(path: &Path, max_len: u64) -> Result<(), WinUpdateError> {
    let path = disk_path(path)?;
    let file = OpenOptions::new()
        .access_mode(DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&path)
        .map_err(|source| WinUpdateError::io(&path, source))?;
    inspect(&file, &path, false)?;
    check_regular_metadata(&file, &path, Some(max_len))?;
    mark_delete_by_handle(&file)?;
    drop(file);
    Ok(())
}

#[allow(
    dead_code,
    reason = "normal startup restricted cleanup is exercised by lib tests, not the fixture integration target"
)]
fn check_regular_metadata(
    file: &File,
    path: &Path,
    max_len: Option<u64>,
) -> Result<(), WinUpdateError> {
    let metadata = file
        .metadata()
        .map_err(|source| WinUpdateError::io(path, source))?;
    if metadata.permissions().readonly() || max_len.is_some_and(|max_len| metadata.len() > max_len)
    {
        return Err(WinUpdateError::unsafe_path(path));
    }
    Ok(())
}

fn mark_delete_by_handle(file: &File) -> Result<(), WinUpdateError> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: `file` owns a live disk handle opened with DELETE after the path and contents or
    // metadata were verified. `disposition` is a valid FILE_DISPOSITION_INFO for the call
    // duration; Win32 only reads it and marks the file for deletion when the last handle closes.
    let marked = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    if marked == 0 {
        return Err(WinUpdateError::win32(
            "SetFileInformationByHandle(FileDispositionInfo)",
        ));
    }
    Ok(())
}

pub(super) fn inspect(file: &File, path: &Path, directory: bool) -> Result<Id, WinUpdateError> {
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut id = FILE_ID_INFO::default();
    // SAFETY: `File` owns the live handle. Both out buffers are typed and correctly sized.
    unsafe {
        if GetFileType(handle) != FILE_TYPE_DISK {
            return Err(WinUpdateError::unsafe_path(path));
        }
        if GetFileInformationByHandle(handle, &mut info) == 0
            || GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut id).cast(),
                std::mem::size_of_val(&id) as u32,
            ) == 0
        {
            return Err(WinUpdateError::io(path, io::Error::last_os_error()));
        }
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || (!directory && info.nNumberOfLinks != 1)
        || final_path(file, path)?.as_os_str() != path.as_os_str()
    {
        return Err(WinUpdateError::unsafe_path(path));
    }
    Ok(Id {
        volume: id.VolumeSerialNumber,
        file: id.FileId.Identifier,
    })
}

fn final_path(file: &File, path: &Path) -> Result<PathBuf, WinUpdateError> {
    let mut data = vec![0_u16; 32_768];
    // SAFETY: owned live handle and writable buffer with the specified capacity in UTF-16 units.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            data.as_mut_ptr(),
            data.len() as u32,
            FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
        )
    } as usize;
    if len == 0 {
        return Err(WinUpdateError::io(path, io::Error::last_os_error()));
    }
    if len >= data.len() {
        return Err(WinUpdateError::unsafe_path(path));
    }
    disk_path(Path::new(&OsString::from_wide(&data[..len])))
}

fn check_ntfs(file: &File, path: &Path) -> Result<(), WinUpdateError> {
    let mut fs_name = [0_u16; 16];
    // SAFETY: owned root handle, writable name buffer, and all unused outputs are null.
    let result = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if result == 0 {
        return Err(WinUpdateError::io(path, io::Error::last_os_error()));
    }
    if !fs_name.starts_with(&[b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0]) {
        return Err(WinUpdateError::unsafe_path(path));
    }
    Ok(())
}

/// Fill `N` bytes from the Windows system-preferred CSPRNG. The output buffer is never read
/// before the API succeeds, so no fixed or zero-initialized value can become a nonce.
pub(super) fn random_bytes<const N: usize>() -> Result<[u8; N], ()> {
    let mut bytes = MaybeUninit::<[u8; N]>::uninit();
    let len = u32::try_from(N).map_err(|_| ())?;
    // SAFETY: `bytes` points to `N` writable bytes and BCryptGenRandom initializes all of
    // them on success. A null algorithm handle selects the system-preferred RNG.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr().cast::<u8>(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(());
    }
    // SAFETY: the API returned success and filled every byte of the buffer.
    Ok(unsafe { bytes.assume_init() })
}

pub(super) fn disk_path(path: &Path) -> Result<PathBuf, WinUpdateError> {
    // Check the textual spelling too: `components()` normalizes some aliases itself.
    let text = path
        .to_str()
        .ok_or_else(|| WinUpdateError::unsafe_path(path))?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    let mut components = Path::new(text).components();
    let drive = match components.next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(drive) => drive,
            _ => return Err(WinUpdateError::unsafe_path(path)),
        },
        _ => return Err(WinUpdateError::unsafe_path(path)),
    };
    if components.next() != Some(Component::RootDir)
        || text.as_bytes().get(2) != Some(&b'\\')
        || (text.len() > 3
            && text[3..]
                .split('\\')
                .any(|component| !valid_name(component)))
    {
        return Err(WinUpdateError::unsafe_path(path));
    }
    Ok(PathBuf::from(format!("{}:{}", drive as char, &text[2..])))
}

pub(super) fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.starts_with(' ')
        || name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

pub(super) fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}
