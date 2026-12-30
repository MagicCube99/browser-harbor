//! A per-target startup gate. A cloned exclusive handle keeps the same share reservation.

#[cfg(test)]
use std::io;
use std::{
    fs::{File, OpenOptions},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    ptr,
    sync::{Arc, Weak},
};

use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, ERROR_SHARING_VIOLATION},
    Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        SYNCHRONIZE,
    },
    System::Threading::GetCurrentProcess,
};

use super::{
    WinUpdateError,
    image::{Directory, Id, inspect, valid_name},
};

#[derive(Debug)]
pub(super) struct Gate {
    path: PathBuf,
    parent: Id,
}

#[derive(Debug)]
pub(super) struct Shared {
    path: PathBuf,
    id: Id,
    file: File,
}

/// Exported gate handles carry only attributes and wait rights. The duplicate refers to the
/// same file object, so its share=0 reservation stays active until the last copy closes.
pub(super) const CHILD_ACCESS: u32 = FILE_READ_ATTRIBUTES | SYNCHRONIZE;

#[derive(Debug)]
pub(super) struct Exclusive {
    file: Arc<File>,
    path: PathBuf,
    parent: Id,
    id: Id,
}

/// Restricted child-side gate handle. Holding it preserves the file object's exclusive share
/// reservation for the child's lifetime. Adopting it as an `Exclusive` requires re-proving
/// directory path, volume and file identity plus a competing shared open failure, which is
/// performed only by `Gate::admit_child`.
pub(super) struct ChildHandle(OwnedHandle);

impl ChildHandle {
    /// Only bootstrap admission verifies the restricted handle's operations before calling.
    pub(super) fn from_admitted(handle: OwnedHandle) -> Self {
        Self(handle)
    }

    pub(super) fn handle(&self) -> &OwnedHandle {
        &self.0
    }

    /// Synthetic handles only. Production callers must arrive through `from_admitted`.
    #[cfg(test)]
    pub(super) fn fixture(handle: OwnedHandle) -> Self {
        Self(handle)
    }

    /// Transfer ownership of the inherited handle into a `File`. The handle closes when the
    /// resulting owner drops; callers must only do this during `Gate::admit_child`.
    fn into_file(self) -> File {
        File::from(self.0)
    }
}

/// A reservation, not just the identity of the reusable lock file.
pub(super) struct Reservation(Weak<File>);

impl Exclusive {
    #[cfg(test)]
    pub(super) fn reservation(&self) -> Reservation {
        Reservation(Arc::downgrade(&self.file))
    }

    pub(super) fn holds(&self, reservation: &Reservation) -> bool {
        std::ptr::eq(Arc::as_ptr(&self.file), reservation.0.as_ptr())
    }
    pub(super) fn recheck(
        &self,
        directory: &Directory,
        target: &str,
    ) -> Result<(), WinUpdateError> {
        directory.recheck()?;
        let expected = Gate::new(directory, target);
        if self.parent != expected.parent
            || self.path != expected.path
            || inspect(&self.file, &self.path, false)? != self.id
        {
            return Err(WinUpdateError::unsafe_path(&self.path));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn file(&self) -> &File {
        &self.file
    }

    /// Duplicate the exclusive gate file handle for a child bootstrap slot. The new handle
    /// requests only `CHILD_ACCESS`, so file data, append, delete and ACL rights are absent;
    /// it still references the same file object and keeps the share=0 reservation alive.
    pub(super) fn child_handle(&self, inheritable: bool) -> Result<OwnedHandle, WinUpdateError> {
        let mut duplicated = ptr::null_mut();
        // SAFETY: `file` owns a live handle to the lock file. DuplicateHandle copies it into
        // this process with the requested restricted access and inherit flag.
        let ok = unsafe {
            let current = GetCurrentProcess();
            DuplicateHandle(
                current,
                self.file.as_raw_handle(),
                current,
                &mut duplicated,
                CHILD_ACCESS,
                i32::from(inheritable),
                0,
            )
        };
        if ok == 0 {
            return Err(WinUpdateError::win32("DuplicateHandle for gate child"));
        }
        if duplicated.is_null() {
            return Err(WinUpdateError::Unavailable("empty gate child handle"));
        }
        // SAFETY: DuplicateHandle returned a new owned handle in this process.
        Ok(unsafe { OwnedHandle::from_raw_handle(duplicated) })
    }

    #[cfg(test)]
    pub(super) fn try_clone(&self) -> io::Result<File> {
        self.file.try_clone()
    }
}

impl Gate {
    pub(super) fn key(target: &str) -> String {
        hex::encode(Sha256::digest(target.to_uppercase().as_bytes()))
    }

    pub(super) fn new(directory: &Directory, target: &str) -> Self {
        // Gates are conservative across alternate case spellings, including Unicode. Transaction
        // paths themselves must match the exact final spelling, disallowing aliases.
        let name = format!(".browser-harbor-update-{}.lock", Self::key(target));
        Self {
            path: directory.path().join(name),
            parent: directory.id(),
        }
    }

    pub(super) fn shared(&self) -> Result<Option<Shared>, WinUpdateError> {
        Ok(self
            .open(FILE_SHARE_READ | FILE_SHARE_WRITE)?
            .map(|(file, id)| Shared {
                path: self.path.clone(),
                id,
                file,
            }))
    }

    /// Verify that a shared reservation belongs to this exact gate lock file: same path,
    /// same directory volume, and a live handle whose observed identity still matches the
    /// identity recorded at open. This is the baseline checked before any upgrade; it never
    /// mutates the lock file or changes sharing.
    pub(super) fn verify_shared(&self, shared: &Shared) -> Result<(), WinUpdateError> {
        if shared.path != self.path || shared.id.volume != self.parent.volume {
            return Err(WinUpdateError::unsafe_path(&self.path));
        }
        if inspect(&shared.file, &self.path, false)? != shared.id {
            return Err(WinUpdateError::unsafe_path(&self.path));
        }
        Ok(())
    }

    /// Adopt a restricted gate handle inherited by a helper or trial into an owned
    /// `Exclusive` reservation. The lock path is derived only from the pinned directory and
    /// the validated target name. The handle must be a non-reparse disk file at that exact
    /// path on the directory's volume, and a competing shared open must fail with a sharing
    /// violation while the inherited handle is held. The adopted handle keeps share=0 for the
    /// lifetime of the returned value.
    pub(super) fn admit_child(
        child: ChildHandle,
        directory: &Directory,
        target: &str,
    ) -> Result<Exclusive, WinUpdateError> {
        if !valid_name(target) {
            return Err(WinUpdateError::unsafe_path(directory.path()));
        }
        directory.recheck()?;
        let expected = Self::new(directory, target);
        let file = child.into_file();
        let id = inspect(&file, &expected.path, false)?;
        if id.volume != directory.id().volume || id.volume != expected.parent.volume {
            return Err(WinUpdateError::unsafe_path(&expected.path));
        }
        // Only an existing file object with an exclusive (share=0) reservation makes this
        // shared open fail with a sharing violation. `open_existing` never creates a path.
        if expected
            .open_existing(FILE_SHARE_READ | FILE_SHARE_WRITE)?
            .is_some()
        {
            return Err(WinUpdateError::unsafe_path(&expected.path));
        }
        // Recheck the handle identity and normalized path after the exclusivity probe.
        if inspect(&file, &expected.path, false)? != id {
            return Err(WinUpdateError::unsafe_path(&expected.path));
        }
        Ok(Exclusive {
            file: Arc::new(file),
            path: expected.path,
            parent: expected.parent,
            id,
        })
    }

    /// Upgrade a shared startup reservation to the exclusive update gate. The shared baseline
    /// is verified before it is dropped; the lock file is then reopened with share=0 without
    /// creating a new file. Any concurrent shared holder or exclusive holder vetoes the
    /// upgrade and yields `None`; there is no fallback or downgrade. A changed file identity
    /// is rejected. On failure the caller's shared reservation has been released.
    pub(super) fn upgrade(&self, shared: Shared) -> Result<Option<Exclusive>, WinUpdateError> {
        self.verify_shared(&shared)?;
        let expected = shared.id;
        drop(shared);
        // Win32 sharing enforces the upgrade: a startup that wins the transition race
        // simply vetoes the update. Never wait for or terminate another session.
        let Some((file, actual)) = (match self.open_existing(0) {
            Ok(opened) => opened,
            Err(WinUpdateError::Io { source, .. }) if source.raw_os_error() == Some(2) => {
                return Err(WinUpdateError::unsafe_path(&self.path));
            }
            Err(error) => return Err(error),
        }) else {
            return Ok(None);
        };
        if actual != expected {
            return Err(WinUpdateError::unsafe_path(&self.path));
        }
        Ok(Some(Exclusive {
            file: Arc::new(file),
            path: self.path.clone(),
            parent: self.parent,
            id: actual,
        }))
    }

    fn open(&self, share: u32) -> Result<Option<(File, Id)>, WinUpdateError> {
        self.open_mode(share, true)
    }

    fn open_existing(&self, share: u32) -> Result<Option<(File, Id)>, WinUpdateError> {
        self.open_mode(share, false)
    }

    fn open_mode(&self, share: u32, create: bool) -> Result<Option<(File, Id)>, WinUpdateError> {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .share_mode(share)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                return Ok(None);
            }
            Err(error) => return Err(WinUpdateError::io(&self.path, error)),
        };
        let id = inspect(&file, &self.path, false)?;
        if id.volume != self.parent.volume {
            return Err(WinUpdateError::unsafe_path(&self.path));
        }
        Ok(Some((file, id)))
    }
}
