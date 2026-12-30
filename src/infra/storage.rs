//! Per-user application storage and legacy-file migration.

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use thiserror::Error;

pub const CONFIG_FILE_NAME: &str = "BrowserHarbor.json";
pub const LEGACY_CONFIG_FILE_NAME: &str = "manager.json";

impl AppStorage {
    /// Ordered read-only sources for an update trial. No source is migrated or created.
    pub(crate) fn trial_config_sources(&self) -> Vec<PathBuf> {
        let adjacent_legacy = self
            .portable_config_path
            .parent()
            .map(|directory| directory.join(LEGACY_CONFIG_FILE_NAME));
        let user_legacy = self
            .user_config_path
            .parent()
            .map(|directory| directory.join(LEGACY_CONFIG_FILE_NAME));
        [
            Some(self.portable_config_path.clone()),
            adjacent_legacy,
            Some(self.user_config_path.clone()),
            user_legacy,
        ]
        .into_iter()
        .flatten()
        .chain(
            self.legacy_dirs
                .iter()
                .map(|directory| directory.join(LEGACY_CONFIG_FILE_NAME)),
        )
        .collect()
    }
}

/// Returns `None` only for a positively absent name. Ambiguous names, links, and read
/// failures are errors; the final path component is opened without following reparse points.
pub(crate) fn read_trial_config(path: &Path) -> io::Result<Option<Vec<u8>>> {
    check_existing_ancestors(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(not_regular_file(path));
        }
        Ok(_) => {}
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(source),
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    // Once this name has been observed, even NotFound on open is an error, not fallback.
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || reparse(&metadata) {
        return Err(not_regular_file(path));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn check_existing_ancestors(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| ambiguous_parent(path))?;
    // Walk top-down so a missing name is only accepted below a validated directory.
    // Do not traverse a junction even if its target currently exists.
    let ancestors: Vec<_> = parent.ancestors().collect();
    for directory in ancestors.into_iter().rev() {
        let directory = if directory.as_os_str().is_empty() {
            Path::new(".")
        } else {
            directory
        };
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() && !reparse(&metadata) => {}
            Ok(_) => return Err(ambiguous_parent(path)),
            Err(source)
                if source.kind() == io::ErrorKind::NotFound
                    && directory != Path::new(".")
                    && directory.parent().is_some() =>
            {
                return Ok(());
            }
            Err(source) => return Err(source),
        }
    }
    Ok(())
}

fn reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

fn ambiguous_parent(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "configuration path {} has an ambiguous or inaccessible parent",
            path.display()
        ),
    )
}

fn not_regular_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{} is not a regular configuration file", path.display()),
    )
}

pub fn config_path(directory: &Path) -> PathBuf {
    directory.join(CONFIG_FILE_NAME)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStorage {
    pub config_path: PathBuf,
    pub user_config_path: PathBuf,
    pub portable_config_path: PathBuf,
    pub legacy_dirs: Vec<PathBuf>,
}

pub fn resolve(executable: &Path, local_app_data: Option<&std::ffi::OsStr>) -> AppStorage {
    let executable_dir = executable
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let local_app_base = local_app_data
        .map(PathBuf::from)
        .unwrap_or_else(|| executable_dir.clone());
    let data_dir = local_app_base.join("browser-harbor");
    let user_config_path = config_path(&data_dir);
    let portable_config_path = config_path(&executable_dir);
    let legacy_portable_config_path = executable_dir.join(LEGACY_CONFIG_FILE_NAME);
    let config_path = if portable_config_path.is_file() || legacy_portable_config_path.is_file() {
        portable_config_path.clone()
    } else {
        user_config_path.clone()
    };
    let mut legacy_dirs = vec![local_app_base.join("portable-browser-manager")];
    legacy_dirs.dedup();
    AppStorage {
        config_path,
        user_config_path,
        portable_config_path,
        legacy_dirs,
    }
}

pub fn migrate_legacy(storage: &AppStorage) -> Result<(), StorageError> {
    let Some(user_directory) = storage.user_config_path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(user_directory).map_err(StorageError::Create)?;
    migrate_config(
        &user_directory.join(LEGACY_CONFIG_FILE_NAME),
        &storage.user_config_path,
    )?;
    if let Some(portable_directory) = storage.portable_config_path.parent() {
        migrate_config(
            &portable_directory.join(LEGACY_CONFIG_FILE_NAME),
            &storage.portable_config_path,
        )?;
    }
    for directory in &storage.legacy_dirs {
        migrate_config(
            &directory.join(LEGACY_CONFIG_FILE_NAME),
            &storage.user_config_path,
        )?;
        remove_legacy_log(&directory.join("manager.log"))?;
    }
    Ok(())
}

fn migrate_config(legacy: &Path, destination: &Path) -> Result<(), StorageError> {
    if !legacy.is_file() {
        return Ok(());
    }
    let legacy_bytes = fs::read(legacy).map_err(|source| StorageError::Migrate {
        path: legacy.to_path_buf(),
        source,
    })?;
    if destination.is_file() {
        let destination_bytes = fs::read(destination).map_err(|source| StorageError::Migrate {
            path: destination.to_path_buf(),
            source,
        })?;
        if destination_bytes != legacy_bytes {
            backup_conflicting_config(legacy, destination)?;
            return Ok(());
        }
        return remove_legacy_file(legacy);
    }

    let temp = destination.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temp)
        .map_err(|source| StorageError::Migrate {
            path: temp.clone(),
            source,
        })?;
    file.write_all(&legacy_bytes)
        .and_then(|()| file.sync_all())
        .map_err(|source| StorageError::Migrate {
            path: temp.clone(),
            source,
        })?;
    drop(file);
    fs::rename(&temp, destination).map_err(|source| {
        let _ = fs::remove_file(&temp);
        StorageError::Migrate {
            path: destination.to_path_buf(),
            source,
        }
    })?;
    let copied = fs::read(destination).map_err(|source| StorageError::Migrate {
        path: destination.to_path_buf(),
        source,
    })?;
    if copied != legacy_bytes {
        return Err(StorageError::Migrate {
            path: destination.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "copied configuration differs from legacy file",
            ),
        });
    }
    remove_legacy_file(legacy)
}

fn backup_conflicting_config(legacy: &Path, destination: &Path) -> Result<(), StorageError> {
    let parent = destination.parent().ok_or_else(|| StorageError::Migrate {
        path: destination.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination has no parent",
        ),
    })?;
    let mut index = 1;
    let backup = loop {
        let candidate = parent.join(format!("BrowserHarbor.legacy-{index}.json"));
        if !candidate.exists() {
            break candidate;
        }
        index += 1;
    };
    let bytes = fs::read(legacy).map_err(|source| StorageError::Migrate {
        path: legacy.to_path_buf(),
        source,
    })?;
    fs::write(&backup, &bytes).map_err(|source| StorageError::Migrate {
        path: backup.clone(),
        source,
    })?;
    if fs::read(&backup).map_err(|source| StorageError::Migrate {
        path: backup.clone(),
        source,
    })? != bytes
    {
        return Err(StorageError::Migrate {
            path: backup,
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "backup differs from legacy configuration",
            ),
        });
    }
    remove_legacy_file(legacy)
}

fn remove_legacy_log(path: &Path) -> Result<(), StorageError> {
    if path.is_file() {
        remove_legacy_file(path)?;
    }
    Ok(())
}

fn remove_legacy_file(path: &Path) -> Result<(), StorageError> {
    fs::remove_file(path).map_err(|source| StorageError::Migrate {
        path: path.to_path_buf(),
        source,
    })
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("failed to create application data directory")]
    Create(#[source] std::io::Error),
    #[error("failed to migrate {path}")]
    Migrate {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{migrate_legacy, resolve};

    #[test]
    fn resolved_config_lives_under_local_app_data() {
        let executable = std::path::Path::new(r"D:\Tools\browser-harbor.exe");
        let storage = resolve(
            executable,
            Some(std::ffi::OsStr::new(r"C:\Users\me\AppData\Local")),
        );

        assert_eq!(
            storage.config_path,
            std::path::PathBuf::from(
                r"C:\Users\me\AppData\Local\browser-harbor\BrowserHarbor.json"
            )
        );
        assert_eq!(
            storage.user_config_path,
            std::path::PathBuf::from(
                r"C:\Users\me\AppData\Local\browser-harbor\BrowserHarbor.json"
            )
        );
        assert_eq!(
            storage.portable_config_path,
            std::path::PathBuf::from(r"D:\Tools\BrowserHarbor.json")
        );
        assert_eq!(
            storage.legacy_dirs,
            vec![std::path::PathBuf::from(
                r"C:\Users\me\AppData\Local\portable-browser-manager"
            )]
        );
    }

    #[test]
    fn portable_browser_harbor_config_takes_precedence() {
        let executable_dir = tempdir().unwrap();
        let local_app_data = tempdir().unwrap();
        let executable = executable_dir.path().join("browser-harbor.exe");
        fs::write(&executable, b"fixture").unwrap();
        fs::write(
            executable_dir.path().join("BrowserHarbor.json"),
            b"{\"schemaVersion\":5}",
        )
        .unwrap();
        let storage = resolve(&executable, Some(local_app_data.path().as_os_str()));

        assert_eq!(
            storage.config_path,
            executable_dir.path().join("BrowserHarbor.json")
        );
        assert_eq!(
            storage.user_config_path,
            local_app_data
                .path()
                .join("browser-harbor/BrowserHarbor.json")
        );
    }

    #[test]
    fn migrates_legacy_user_manager_json() {
        let executable_dir = tempdir().unwrap();
        let local_app_data = tempdir().unwrap();
        let executable = executable_dir.path().join("browser-harbor.exe");
        fs::write(&executable, b"fixture").unwrap();
        let data_dir = local_app_data.path().join("browser-harbor");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("manager.json"), b"{\"schemaVersion\":5}").unwrap();
        let storage = resolve(&executable, Some(local_app_data.path().as_os_str()));

        migrate_legacy(&storage).unwrap();

        assert_eq!(
            fs::read(&storage.config_path).unwrap(),
            b"{\"schemaVersion\":5}"
        );
        assert!(!data_dir.join("manager.json").exists());
    }

    #[test]
    fn migrates_legacy_portable_manager_json() {
        let executable_dir = tempdir().unwrap();
        let local_app_data = tempdir().unwrap();
        let executable = executable_dir.path().join("browser-harbor.exe");
        fs::write(&executable, b"fixture").unwrap();
        fs::write(
            executable_dir.path().join("manager.json"),
            b"{\"schemaVersion\":5}",
        )
        .unwrap();
        let storage = resolve(&executable, Some(local_app_data.path().as_os_str()));

        assert_eq!(
            storage.config_path,
            executable_dir.path().join("BrowserHarbor.json")
        );
        migrate_legacy(&storage).unwrap();

        assert_eq!(
            fs::read(&storage.config_path).unwrap(),
            b"{\"schemaVersion\":5}"
        );
        assert!(!executable_dir.path().join("manager.json").exists());
    }

    #[test]
    fn migrates_the_previous_local_app_data_directory() {
        let executable_dir = tempdir().unwrap();
        let local_app_data = tempdir().unwrap();
        let executable = executable_dir.path().join("browser-harbor.exe");
        fs::write(&executable, b"fixture").unwrap();
        let old_data_dir = local_app_data.path().join("portable-browser-manager");
        fs::create_dir_all(&old_data_dir).unwrap();
        fs::write(old_data_dir.join("manager.json"), b"{\"schemaVersion\":5}").unwrap();
        fs::write(old_data_dir.join("manager.log"), b"legacy log\n").unwrap();
        let storage = resolve(&executable, Some(local_app_data.path().as_os_str()));

        migrate_legacy(&storage).unwrap();

        assert_eq!(
            fs::read(&storage.config_path).unwrap(),
            b"{\"schemaVersion\":5}"
        );
        assert!(!old_data_dir.join("manager.json").exists());
        assert!(!old_data_dir.join("manager.log").exists());
    }

    #[test]
    fn conflicting_legacy_config_is_backed_up_instead_of_overwritten() {
        let executable_dir = tempdir().unwrap();
        let local_app_data = tempdir().unwrap();
        let executable = executable_dir.path().join("browser-harbor.exe");
        fs::write(&executable, b"fixture").unwrap();
        let old_data_dir = local_app_data.path().join("portable-browser-manager");
        fs::create_dir_all(&old_data_dir).unwrap();
        fs::write(old_data_dir.join("manager.json"), b"legacy").unwrap();
        let storage = resolve(&executable, Some(local_app_data.path().as_os_str()));
        fs::create_dir_all(storage.config_path.parent().unwrap()).unwrap();
        fs::write(&storage.config_path, b"current").unwrap();

        migrate_legacy(&storage).unwrap();

        assert_eq!(fs::read(&storage.config_path).unwrap(), b"current");
        assert_eq!(
            fs::read(
                storage
                    .config_path
                    .parent()
                    .unwrap()
                    .join("BrowserHarbor.legacy-1.json")
            )
            .unwrap(),
            b"legacy"
        );
        assert!(!old_data_dir.join("manager.json").exists());
    }
}
