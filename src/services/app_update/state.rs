use std::{
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf, Prefix},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::infra::windows::{
    app_update_storage::local_app_data,
    file_move::{move_file_without_replace, replace_state_file},
};

use super::{AppUpdateError, protocol::UpdateWatermark};

const MAX_STATE_BYTES: u64 = 4096;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(20);
const STATE: &str = "watermark.json";
const PENDING: &str = "watermark.pending";
const INITIALIZED: &str = "watermark.initialized";
const INIT_PENDING: &str = "watermark.initialized.pending";
const INIT_RECORD: &[u8] = b"Browser Harbor update watermark v1\n";
const LOCK: &str = "watermark.lock";

#[derive(Debug, Clone)]
pub(super) struct StateStore {
    user_root: PathBuf,
    state_dir: PathBuf,
}

impl StateStore {
    pub(super) fn current_user() -> Result<Self, AppUpdateError> {
        let root = local_app_data().map_err(AppUpdateError::UserData)?;
        if !root.is_absolute()
            || !matches!(root.components().next(), Some(std::path::Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return Err(AppUpdateError::InvalidState { path: root });
        }
        require_directory(&root)?;
        Ok(Self::under_user_root(root))
    }

    fn under_user_root(user_root: PathBuf) -> Self {
        Self {
            state_dir: user_root.join("browser-harbor").join("app-update"),
            user_root,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path) -> Self {
        Self::under_user_root(root.to_owned())
    }

    pub(super) fn update<T>(
        &self,
        require_commit: bool,
        apply: impl FnOnce(&UpdateWatermark) -> Result<(UpdateWatermark, T), AppUpdateError>,
    ) -> Result<T, AppUpdateError> {
        self.prepare_directory()?;
        let _lock = self.lock(true)?;
        let prior = self.read_locked()?;
        let default = UpdateWatermark::default();
        let current = prior.as_ref().unwrap_or(&default);
        let (next, result) = apply(current)?;
        // An unchanged authenticated observation still needs a successful commit:
        // a read-only store must not grant an update, even within the same UTC second.
        if require_commit || next != *current {
            let path = self.state_dir.join(STATE);
            let bytes = serde_json::to_vec(&next).map_err(AppUpdateError::StateEncode)?;
            if bytes.len() as u64 > MAX_STATE_BYTES {
                return Err(AppUpdateError::InvalidState { path });
            }
            if prior.is_none() {
                // Commit the marker first, so a failure before the first watermark
                // cannot make this store look fresh on the next check.
                let marker = self.state_dir.join(INITIALIZED);
                let init_pending = self.state_dir.join(INIT_PENDING);
                write_pending(&init_pending, INIT_RECORD)?;
                move_file_without_replace(&init_pending, &marker)
                    .map_err(|source| AppUpdateError::io(&marker, source))?;
            }
            let pending = self.state_dir.join(PENDING);
            write_pending(&pending, &bytes)?;
            replace_state_file(&pending, &path)
                .map_err(|source| AppUpdateError::io(&path, source))?;
        }
        Ok(result)
    }

    pub(super) fn with_initialized<T>(
        &self,
        apply: impl FnOnce(&UpdateWatermark) -> Result<T, AppUpdateError>,
    ) -> Result<T, AppUpdateError> {
        require_directory(&self.user_root)?;
        require_directory(&self.user_root.join("browser-harbor"))?;
        require_directory(&self.state_dir)?;
        let _lock = self.lock(false)?;
        let prior = self
            .read_locked()?
            .ok_or_else(|| AppUpdateError::InvalidState {
                path: self.state_dir.join(STATE),
            })?;
        apply(&prior)
    }

    fn read_locked(&self) -> Result<Option<UpdateWatermark>, AppUpdateError> {
        let pending = self.state_dir.join(PENDING);
        let init_pending = self.state_dir.join(INIT_PENDING);
        // A surviving write on an interrupted transaction is ambiguous even if
        // an older valid watermark remains. Never silently discard it or start over.
        for staged in [&pending, &init_pending] {
            if optional_metadata(staged)?.is_some() {
                return Err(AppUpdateError::InvalidState {
                    path: staged.clone(),
                });
            }
        }
        let path = self.state_dir.join(STATE);
        let marker = self.state_dir.join(INITIALIZED);
        let metadata = optional_metadata(&path)?;
        let initialized = optional_metadata(&marker)?.is_some();
        // The marker is retained independently of watermark replacement. A
        // missing member of the committed pair is not equivalent to first use.
        // Only the feed-observation path may recognize first use.
        match (initialized, metadata.is_some()) {
            (true, true) => check_init_marker(&marker)?,
            (true, false) => return Err(AppUpdateError::InvalidState { path }),
            (false, true) => return Err(AppUpdateError::InvalidState { path: marker }),
            (false, false) => return Ok(None),
        }
        if !metadata.is_some_and(|meta| ordinary_file(&meta)) {
            return Err(AppUpdateError::InvalidState { path });
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(|source| AppUpdateError::io(&path, source))?;
        let meta = checked_file_metadata(&file, &path)?;
        if meta.len() > MAX_STATE_BYTES {
            return Err(AppUpdateError::InvalidState { path });
        }
        let mut bytes = Vec::new();
        file.take(MAX_STATE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| AppUpdateError::io(&path, source))?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(AppUpdateError::InvalidState { path });
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|source| AppUpdateError::StateDecode { path, source })
    }

    fn prepare_directory(&self) -> Result<(), AppUpdateError> {
        // The shell's LocalAppData is the root of trust; its product and state
        // children may have been created already, but must be ordinary directories.
        require_directory(&self.user_root)?;
        create_directory(&self.user_root.join("browser-harbor"))?;
        create_directory(&self.state_dir)
    }

    fn lock(&self, create: bool) -> Result<File, AppUpdateError> {
        let path = self.state_dir.join(LOCK);
        if optional_metadata(&path)?.is_some_and(|meta| !ordinary_file(&meta)) {
            return Err(AppUpdateError::InvalidState { path });
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            // Prevent deleting/replacing the lock object while any instance holds it open.
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(|source| AppUpdateError::io(&path, source))?;
        checked_file_metadata(&lock, &path)?;
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(LOCK_POLL)
                }
                Err(TryLockError::WouldBlock) => return Err(AppUpdateError::StateBusy { path }),
                Err(TryLockError::Error(source)) => return Err(AppUpdateError::io(&path, source)),
            }
        }
    }
}

fn check_init_marker(path: &Path) -> Result<(), AppUpdateError> {
    if !optional_metadata(path)?.is_some_and(|metadata| ordinary_file(&metadata)) {
        return Err(AppUpdateError::InvalidState {
            path: path.to_owned(),
        });
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|source| AppUpdateError::io(path, source))?;
    checked_file_metadata(&file, path)?;
    let mut bytes = Vec::with_capacity(INIT_RECORD.len() + 1);
    file.take(INIT_RECORD.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| AppUpdateError::io(path, source))?;
    if bytes != INIT_RECORD {
        return Err(AppUpdateError::InvalidState {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn write_pending(path: &Path, bytes: &[u8]) -> Result<(), AppUpdateError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| AppUpdateError::io(path, source))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|source| AppUpdateError::io(path, source))
}

fn optional_metadata(path: &Path) -> Result<Option<Metadata>, AppUpdateError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(AppUpdateError::io(path, source)),
    }
}

fn ordinary_file(meta: &Metadata) -> bool {
    meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn checked_file_metadata(file: &File, path: &Path) -> Result<Metadata, AppUpdateError> {
    let metadata = file
        .metadata()
        .map_err(|source| AppUpdateError::io(path, source))?;
    if !ordinary_file(&metadata) {
        return Err(AppUpdateError::InvalidState {
            path: path.to_owned(),
        });
    }
    Ok(metadata)
}

fn require_directory(path: &Path) -> Result<(), AppUpdateError> {
    let meta = fs::symlink_metadata(path).map_err(|source| AppUpdateError::io(path, source))?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(AppUpdateError::InvalidState {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn create_directory(path: &Path) -> Result<(), AppUpdateError> {
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(source) => return Err(AppUpdateError::io(path, source)),
    }
    require_directory(path)
}
