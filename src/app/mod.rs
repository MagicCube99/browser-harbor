//! Application state and transactional editing.

pub mod operation;
pub mod presentation_health;

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use thiserror::Error;

use crate::{
    config::{ConfigError, ConfigStore},
    domain::{
        settings::{Settings, TargetConfig},
        target::TargetId,
    },
    infra::{storage, windows::app_update::TrialCommitVerified},
};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathResolutionError {
    #[error("root-relative path is not supported; use an absolute path or start with .\\: {0}")]
    RootRelative(PathBuf),
    #[error("path must not contain '..': {0}")]
    ParentTraversal(PathBuf),
}

#[derive(Debug)]
pub struct AppState {
    saved: Settings,
    draft: Settings,
    store: ConfigStore,
    user_config_path: PathBuf,
    portable_config_path: PathBuf,
    tool_root: PathBuf,
    last_error: Option<String>,
    pending_chromeplus: Option<(TargetId, PathBuf)>,
    write_frozen: bool,
    /// Read-only hold applied while a self-update trial window has not yet verified the
    /// durable commit record. Unlike the handoff freeze, this hold can only be released by a
    /// verified commit proof.
    trial_locked: bool,
}

impl AppState {
    pub fn new(saved: Settings, store: ConfigStore) -> Self {
        let tool_root = store
            .path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Self::with_tool_root(saved, store, tool_root)
    }

    pub fn with_tool_root(saved: Settings, store: ConfigStore, tool_root: PathBuf) -> Self {
        let portable_config_path = storage::config_path(&tool_root);
        let user_config_path = if store.path() == portable_config_path {
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| tool_root.clone())
                .join("browser-harbor")
                .join(storage::CONFIG_FILE_NAME)
        } else {
            store.path().to_path_buf()
        };
        Self::with_config_paths(
            saved,
            store,
            tool_root,
            user_config_path,
            portable_config_path,
        )
    }

    pub fn with_config_paths(
        saved: Settings,
        store: ConfigStore,
        tool_root: PathBuf,
        user_config_path: PathBuf,
        portable_config_path: PathBuf,
    ) -> Self {
        Self {
            draft: saved.clone(),
            saved,
            store,
            user_config_path,
            portable_config_path,
            tool_root,
            last_error: None,
            pending_chromeplus: None,
            write_frozen: false,
            trial_locked: false,
        }
    }

    /// Builds state for a self-update trial window. Every configuration and window-position
    /// write stays refused until [`Self::unlock_for_verified_update`] receives a verified
    /// commit proof.
    pub(crate) fn for_update_trial(
        saved: Settings,
        store: ConfigStore,
        tool_root: PathBuf,
        user_config_path: PathBuf,
        portable_config_path: PathBuf,
    ) -> Self {
        let mut state = Self::with_config_paths(
            saved,
            store,
            tool_root,
            user_config_path,
            portable_config_path,
        );
        state.trial_locked = true;
        state
    }

    /// Releases the trial read-only hold only when the caller supplies the proof type that
    /// can solely be produced by verifying the helper's commit receipt and durable record.
    pub(crate) fn unlock_for_verified_update(&mut self, _proof: &TrialCommitVerified) {
        self.trial_locked = false;
        self.last_error = None;
    }

    pub fn is_write_frozen(&self) -> bool {
        self.write_frozen || self.trial_locked
    }

    fn frozen_error(&self) -> Option<ConfigError> {
        self.is_write_frozen().then(|| ConfigError::WriteFrozen {
            path: self.store.path().to_path_buf(),
        })
    }

    fn ensure_writable(&mut self) -> Result<(), ConfigError> {
        if let Some(error) = self.frozen_error() {
            self.last_error = Some(error.to_string());
            return Err(error);
        }
        Ok(())
    }

    pub fn selected_target(&self) -> TargetId {
        self.draft.selected_browser
    }

    pub fn saved(&self) -> &Settings {
        &self.saved
    }

    pub fn draft(&self) -> &Settings {
        &self.draft
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn cache_dir(&self) -> std::path::PathBuf {
        std::env::temp_dir().join("browser-harbor").join("cache")
    }

    pub fn tool_root(&self) -> &Path {
        &self.tool_root
    }

    pub fn config_path(&self) -> &Path {
        self.store.path()
    }

    pub fn rebuild_manager_config(&mut self) -> Result<PathBuf, ConfigError> {
        self.ensure_writable()?;
        let backup = self.store.backup_and_reset()?;
        self.saved = Settings::default();
        self.draft = self.saved.clone();
        self.pending_chromeplus = None;
        self.last_error = None;
        Ok(backup)
    }

    pub fn is_portable_config(&self) -> bool {
        self.store.path() == self.portable_config_path
    }

    pub fn switch_config_location(&mut self, portable: bool) -> Result<(), ConfigError> {
        self.ensure_writable()?;
        if self.pending_chromeplus.is_some() {
            self.save()?;
        }
        let target_path = if portable {
            self.portable_config_path.clone()
        } else {
            self.user_config_path.clone()
        };
        if self.store.path() == target_path {
            return Ok(());
        }

        let mut next = self.draft.clone();
        normalize_settings_paths(&mut next, &self.tool_root)?;
        let target = ConfigStore::new(target_path);
        target.save(&next)?;

        if !portable {
            fs::remove_file(&self.portable_config_path).map_err(|source| ConfigError::Write {
                path: self.portable_config_path.clone(),
                source,
            })?;
        }

        self.store = target;
        self.saved = next.clone();
        self.draft = next;
        self.last_error = None;
        Ok(())
    }

    pub fn resolve_operation_paths(
        &self,
        mut config: TargetConfig,
    ) -> Result<TargetConfig, PathResolutionError> {
        config.browser_root = config
            .browser_root
            .map(|path| resolve_tool_path(self.tool_root(), path))
            .transpose()?;
        config.browser_directory = config
            .browser_directory
            .map(|path| resolve_tool_path(self.tool_root(), path))
            .transpose()?;
        config.data_directory = config
            .data_directory
            .map(|path| resolve_tool_path(self.tool_root(), path))
            .transpose()?;
        config.profile_directory = config
            .profile_directory
            .map(|path| resolve_tool_path(self.tool_root(), path))
            .transpose()?;
        config.cache_directory = config
            .cache_directory
            .map(|path| resolve_tool_path(self.tool_root(), path))
            .transpose()?;
        config.local_package = self
            .draft
            .show_local_package
            .then_some(config.local_package)
            .flatten()
            .map(|path| resolve_tool_path(self.tool_root(), path))
            .transpose()?;
        Ok(config)
    }

    pub fn select(&mut self, target: TargetId) {
        self.draft.selected_browser = target;
    }

    pub fn update_draft(&mut self, update: impl FnOnce(&mut Settings)) {
        update(&mut self.draft);
    }

    pub fn save(&mut self) -> Result<(), ConfigError> {
        self.ensure_writable()?;
        let mut next = self.draft.clone();
        normalize_settings_paths(&mut next, &self.tool_root)?;
        if let Some((target, ini)) = self.pending_chromeplus.clone() {
            return self.save_chromeplus_transaction(next, target, &ini);
        }
        match self.store.save(&next) {
            Ok(()) => {
                self.saved = next.clone();
                self.draft = next;
                self.last_error = None;
                Ok(())
            }
            Err(error) => {
                self.last_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    pub fn update_chromeplus_config(
        &mut self,
        target: TargetId,
        config: TargetConfig,
        ini: PathBuf,
    ) -> Result<(), ConfigError> {
        self.ensure_writable()?;
        self.draft.targets.insert(target, config);
        self.pending_chromeplus = Some((target, ini));
        self.save()
    }

    /// Saves any pending configuration and closes this process's configuration
    /// and Chrome++ writes for the self-update handoff. A failed save leaves the
    /// state unfrozen so the caller can report failure and keep running.
    pub fn flush_for_self_update(&mut self) -> Result<(), ConfigError> {
        self.ensure_writable()?;
        if self.draft != self.saved || self.pending_chromeplus.is_some() {
            self.save()?;
        }
        self.write_frozen = true;
        self.last_error = None;
        Ok(())
    }

    pub fn has_pending_chromeplus(&self) -> bool {
        self.pending_chromeplus.is_some()
    }

    fn save_chromeplus_transaction(
        &mut self,
        next: Settings,
        target: TargetId,
        ini: &Path,
    ) -> Result<(), ConfigError> {
        let result = (|| {
            let config = &next.targets[&target];
            let program = config.browser_directory.as_deref().ok_or_else(|| {
                ConfigError::ChromePlusSync(
                    "程序路径已改变，请先恢复原位置并重试待应用配置".to_owned(),
                )
            })?;
            let executable = crate::services::version_probe::locate_executable(target, program)
                .map_err(|_| {
                    ConfigError::ChromePlusSync(
                        "程序路径已改变，请先恢复原位置并重试待应用配置".to_owned(),
                    )
                })?;
            let expected_ini = executable
                .parent()
                .ok_or_else(|| ConfigError::InvalidPath {
                    path: program.to_path_buf(),
                })?
                .join("chrome++.ini");
            let actual = fs::canonicalize(ini)
                .map_err(|error| ConfigError::ChromePlusSync(error.to_string()))?;
            let expected = fs::canonicalize(expected_ini)
                .map_err(|error| ConfigError::ChromePlusSync(error.to_string()))?;
            if actual != expected {
                return Err(ConfigError::ChromePlusSync(
                    "程序路径已改变，请先恢复原位置并重试待应用配置".to_owned(),
                ));
            }
            let root = config
                .browser_root
                .as_deref()
                .ok_or_else(|| ConfigError::InvalidPath {
                    path: ini.to_path_buf(),
                })?;
            let backup =
                crate::runtime::chromeplus::backup_ini(ini, &root.join("backups"), "pending-save")
                    .map_err(|error| ConfigError::ChromePlusSync(error.to_string()))?;
            if let Err(error) =
                crate::runtime::chromeplus::update_existing_ini(ini, &config.chrome_plus)
            {
                return Err(ConfigError::ChromePlusSync(format!(
                    "{error}; original backup: {}",
                    backup.display()
                )));
            }
            if let Err(error) = self.store.save(&next) {
                if let Err(rollback) = fs::rename(&backup, ini) {
                    return Err(ConfigError::ChromePlusSync(format!(
                        "{error}; INI rollback failed: {rollback}; original backup: {}",
                        backup.display()
                    )));
                }
                return Err(error);
            }
            let _ = fs::remove_file(backup);
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.saved = next.clone();
                self.draft = next;
                self.pending_chromeplus = None;
                self.last_error = None;
                Ok(())
            }
            Err(error) => {
                self.last_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    pub fn save_if_dirty(&mut self) -> Result<bool, ConfigError> {
        self.ensure_writable()?;
        if self.draft == self.saved && self.pending_chromeplus.is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    pub fn discard(&mut self) {
        self.draft = self.saved.clone();
        self.last_error = None;
        self.pending_chromeplus = None;
    }

    pub fn record_install_success(
        &mut self,
        target: TargetId,
        receipt: &crate::services::install::InstallReceipt,
    ) -> Result<(), ConfigError> {
        self.ensure_writable()?;
        let mut next = self.draft.clone();
        let config = next
            .targets
            .get_mut(&target)
            .ok_or_else(|| ConfigError::MissingTarget {
                path: self.store.path().to_path_buf(),
                target,
            })?;
        config.installed_version = Some(receipt.version.clone());
        config.catsxp_build = receipt.catsxp_build.clone();
        config.installed_channel = receipt.installed_channel.clone();
        config.browser_directory = Some(receipt.browser_directory.clone());
        config.data_directory = Some(receipt.data_directory.clone());
        config.profile_directory = Some(receipt.profile_directory.clone());
        config.cache_directory = receipt.cache_directory.clone();
        if let Some(chrome_plus_version) = &receipt.chrome_plus_version {
            config.chrome_plus_version = Some(chrome_plus_version.to_owned());
        }
        normalize_settings_paths(&mut next, &self.tool_root)?;
        match self.store.save(&next) {
            Ok(()) => {
                self.saved = next.clone();
                self.draft = next;
                self.last_error = None;
                Ok(())
            }
            Err(error) => {
                self.last_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    pub fn inspect_program_identity(
        &self,
        target: TargetId,
        program: &Path,
    ) -> crate::services::health::ProgramIdentity {
        crate::services::health::inspect_program_identity(target, program)
    }

    pub fn inspect_target_health(
        &self,
        target: TargetId,
    ) -> Result<crate::services::health::HealthReport, PathResolutionError> {
        let config = self.draft.targets[&target].clone();
        let resolved = self.resolve_operation_paths(config)?;
        Ok(crate::services::health::inspect(target, &resolved))
    }

    pub fn relocate_target(
        &self,
        target: TargetId,
        new_root: &Path,
    ) -> Result<TargetConfig, Box<dyn std::error::Error + Send + Sync>> {
        let config = self.draft.targets[&target].clone();
        let resolved = self.resolve_operation_paths(config)?;
        Ok(crate::services::health::relocate(
            target, &resolved, new_root,
        )?)
    }

    pub fn repair_chromeplus_paths(
        &self,
        target: TargetId,
    ) -> Result<
        crate::services::health::ChromePlusPathRepair,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        if let Some(error) = self.frozen_error() {
            return Err(Box::new(error));
        }
        let config = self.draft.targets[&target].clone();
        let resolved = self.resolve_operation_paths(config)?;
        Ok(crate::services::health::repair_chromeplus_paths(
            target, &resolved,
        )?)
    }

    pub fn repair_portable_paths(
        &self,
        target: TargetId,
    ) -> Result<crate::services::health::PortablePathRepair, Box<dyn std::error::Error + Send + Sync>>
    {
        if let Some(error) = self.frozen_error() {
            return Err(Box::new(error));
        }
        let config = self.draft.targets[&target].clone();
        let resolved = self.resolve_operation_paths(config)?;
        Ok(crate::services::health::repair_portable_paths(
            target, &resolved,
        )?)
    }

    pub fn clear_download_cache(
        &self,
    ) -> std::io::Result<crate::services::download::DownloadCacheUsage> {
        crate::services::download::clear_download_cache(&self.cache_dir())
    }

    pub fn download_cache_usage(
        &self,
    ) -> std::io::Result<crate::services::download::DownloadCacheUsage> {
        crate::services::download::download_cache_usage(&self.cache_dir())
    }

    pub fn count_running_processes(
        &self,
        program_directory: &Path,
    ) -> Result<usize, crate::infra::windows::process::ProcessError> {
        crate::infra::windows::process::running_process_count_in_directory(program_directory)
    }

    pub fn create_target_shortcut(
        &self,
        target: TargetId,
        browser_root: &Path,
        executable_path: &Path,
    ) -> Result<PathBuf, crate::infra::windows::shortcut::ShortcutError> {
        crate::infra::windows::shortcut::create_browser_shortcut(
            browser_root,
            target.display_name(),
            executable_path,
        )
    }
}

fn normalize_settings_paths(settings: &mut Settings, tool_root: &Path) -> Result<(), ConfigError> {
    for (target, config) in &mut settings.targets {
        if !settings.show_local_package {
            config.local_package = None;
        }
        if *config == TargetConfig::for_target(*target) {
            continue;
        }
        config.browser_root = absolute_path(tool_root, config.browser_root.take())?;
        config.browser_directory = absolute_path(tool_root, config.browser_directory.take())?;
        config.data_directory = absolute_path(tool_root, config.data_directory.take())?;
        config.profile_directory = absolute_path(tool_root, config.profile_directory.take())?;
        config.cache_directory = absolute_path(tool_root, config.cache_directory.take())?;
        config.local_package = absolute_path(tool_root, config.local_package.take())?;
    }
    Ok(())
}

fn absolute_path(tool_root: &Path, path: Option<PathBuf>) -> Result<Option<PathBuf>, ConfigError> {
    path.map(|path| {
        if path.is_absolute() {
            return Ok(path);
        }
        if path.has_root()
            || path
                .components()
                .any(|component| component == Component::ParentDir)
        {
            return Err(ConfigError::InvalidPath { path });
        }
        let mut relative = PathBuf::new();
        for component in path.components() {
            if component != Component::CurDir {
                relative.push(component.as_os_str());
            }
        }
        Ok(tool_root.join(relative))
    })
    .transpose()
}

fn resolve_tool_path(root: &Path, path: PathBuf) -> Result<PathBuf, PathResolutionError> {
    if path.is_absolute() {
        return Ok(path);
    }
    if path.has_root() {
        return Err(PathResolutionError::RootRelative(path));
    }
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(PathResolutionError::ParentTraversal(path));
    }
    Ok(root.join(path))
}

#[cfg(test)]
mod tests {
    #[test]
    fn pending_ini_cannot_be_written_after_the_program_path_changes() {
        use std::os::windows::fs::OpenOptionsExt;
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("A");
        let second = directory.path().join("B");
        for root in [&first, &second] {
            std::fs::create_dir_all(root.join("App")).unwrap();
            std::fs::write(root.join("App/chrome.exe"), b"fixture").unwrap();
            std::fs::write(
                root.join("App/chrome++.ini"),
                "[general]\ncommand_line=--original\n",
            )
            .unwrap();
        }
        let mut settings = crate::domain::settings::Settings::default();
        let config = settings
            .targets
            .get_mut(&crate::domain::target::TargetId::Chrome)
            .unwrap();
        config.browser_root = Some(first.clone());
        config.derive_paths_from_root(crate::domain::target::TargetId::Chrome);
        let mut state = super::AppState::with_tool_root(
            settings,
            crate::config::ConfigStore::new(directory.path().join("BrowserHarbor.json")),
            directory.path().to_path_buf(),
        );
        state.save().unwrap();
        let ini = first.join("App/chrome++.ini");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&ini)
            .unwrap();
        let mut changed = state.draft().targets[&crate::domain::target::TargetId::Chrome].clone();
        changed.chrome_plus.command_line = "--pending".into();
        assert!(
            state
                .update_chromeplus_config(
                    crate::domain::target::TargetId::Chrome,
                    changed,
                    ini.clone()
                )
                .is_err()
        );
        drop(lock);
        state.update_draft(|settings| {
            let config = settings
                .targets
                .get_mut(&crate::domain::target::TargetId::Chrome)
                .unwrap();
            config.browser_root = Some(second.clone());
            config.derive_paths_from_root(crate::domain::target::TargetId::Chrome);
        });
        assert!(
            state.save().is_err(),
            "a stale pending INI must not be applied to a new program path"
        );
        for root in [&first, &second] {
            assert!(
                !std::fs::read_to_string(root.join("App/chrome++.ini"))
                    .unwrap()
                    .contains("--pending")
            );
        }
        assert!(state.has_pending_chromeplus());
        assert_eq!(
            state.saved().targets[&crate::domain::target::TargetId::Chrome]
                .browser_root
                .as_ref(),
            Some(&first)
        );
    }
    use std::{
        fs,
        path::{Path, PathBuf},
        time::SystemTime,
    };

    use tempfile::tempdir;

    use super::{AppState, PathResolutionError};
    use crate::{
        config::{ConfigError, ConfigStore},
        domain::{
            settings::{Settings, TargetConfig, ThemeMode, WindowPosition},
            target::TargetId,
        },
    };

    type TreeEntry = (PathBuf, Option<(Vec<u8>, Option<SystemTime>)>);

    fn tree_snapshot(root: &Path) -> Vec<TreeEntry> {
        if !root.exists() {
            return Vec::new();
        }
        let mut entries = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    entries.push((path.clone(), None));
                    pending.push(path);
                } else {
                    entries.push((
                        path.clone(),
                        Some((fs::read(&path).unwrap(), metadata.modified().ok())),
                    ));
                }
            }
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
    }

    fn chromeplus_fixture(directory: &tempfile::TempDir) -> (PathBuf, PathBuf, PathBuf) {
        let tool_root = directory.path().join("Tool");
        let root = tool_root.join("Chrome");
        fs::create_dir_all(root.join("App")).unwrap();
        fs::write(root.join("App/chrome.exe"), b"fixture").unwrap();
        let ini = root.join("App/chrome++.ini");
        fs::write(&ini, "[general]\ncommand_line=--original\n").unwrap();
        (root, ini, tool_root)
    }

    fn settings_with_chrome_root(root: &Path) -> Settings {
        let mut settings = Settings::default();
        let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
        config.browser_root = Some(root.to_path_buf());
        config.derive_paths_from_root(TargetId::Chrome);
        settings
    }

    fn state_in(directory: &tempfile::TempDir) -> AppState {
        AppState::new(
            Settings::default(),
            ConfigStore::new(directory.path().join("BrowserHarbor.json")),
        )
    }

    #[test]
    fn selecting_a_target_changes_only_the_draft_selection() {
        let directory = tempdir().unwrap();
        let mut settings = Settings::default();
        settings
            .targets
            .get_mut(&TargetId::Chrome)
            .unwrap()
            .browser_root = Some(PathBuf::from(r"D:\Browsers\Chrome"));
        let mut state = AppState::new(
            settings,
            ConfigStore::new(directory.path().join("BrowserHarbor.json")),
        );

        state.select(TargetId::Chrome);

        assert_eq!(state.selected_target(), TargetId::Chrome);
        assert_eq!(state.saved().selected_browser, TargetId::Firefox);
        assert_eq!(
            state.draft().targets[&TargetId::Chrome].browser_root,
            Some(PathBuf::from(r"D:\Browsers\Chrome"))
        );
    }

    #[test]
    fn save_commits_the_draft_to_saved_state_and_disk() {
        let directory = tempdir().unwrap();
        let store = ConfigStore::new(directory.path().join("BrowserHarbor.json"));
        let mut state = AppState::new(Settings::default(), store);
        state.select(TargetId::Zen);
        state.update_draft(|settings| {
            settings
                .targets
                .get_mut(&TargetId::Zen)
                .unwrap()
                .browser_root = Some(PathBuf::from(r"D:\浏览器\Zen"));
        });

        state.save().unwrap();

        assert_eq!(state.saved().selected_browser, TargetId::Zen);
        assert_eq!(
            state.saved().targets[&TargetId::Zen].browser_root,
            Some(PathBuf::from(r"D:\浏览器\Zen"))
        );
        assert!(state.last_error().is_none());
    }

    #[test]
    fn discard_restores_saved_settings() {
        let directory = tempdir().unwrap();
        let mut state = state_in(&directory);
        state.select(TargetId::Thorium);
        state.update_draft(|settings| {
            settings
                .targets
                .get_mut(&TargetId::Firefox)
                .unwrap()
                .browser_root = Some(PathBuf::from(r"D:\discarded"));
        });

        state.discard();

        assert_eq!(state.selected_target(), TargetId::Firefox);
        assert_eq!(state.draft(), state.saved());
    }

    #[test]
    fn failed_save_preserves_draft_and_previous_saved_state() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let store = ConfigStore::new(path.clone());
        store.save(&Settings::default()).unwrap();
        fs::create_dir(directory.path().join("BrowserHarbor.json.tmp")).unwrap();
        let mut state = AppState::new(store.load().unwrap(), ConfigStore::new(path));
        state.update_draft(|settings| {
            settings
                .targets
                .get_mut(&TargetId::Firefox)
                .unwrap()
                .browser_root = Some(PathBuf::from(r"D:\draft"));
        });

        assert!(state.save().is_err());

        assert_eq!(state.saved(), &Settings::default());
        assert_eq!(
            state.draft().targets[&TargetId::Firefox].browser_root,
            Some(PathBuf::from(r"D:\draft"))
        );
        assert!(state.last_error().is_some());
    }

    #[test]
    fn successful_install_receipt_is_persisted_atomically() {
        let directory = tempdir().unwrap();
        let store = ConfigStore::new(directory.path().join("BrowserHarbor.json"));
        let mut state = AppState::new(Settings::default(), store);
        let receipt = crate::services::install::InstallReceipt {
            version: "1.2.3".to_owned(),
            catsxp_build: None,
            installed_channel: None,
            browser_directory: PathBuf::from(r"D:\Browsers\Chrome\APP"),
            data_directory: PathBuf::from(r"D:\Browsers\Chrome\Data"),
            profile_directory: PathBuf::from(r"D:\Browsers\Chrome\Data"),
            cache_directory: Some(PathBuf::from(r"D:\Browsers\Chrome\Cache")),
            chrome_plus_version: Some("1.18.2".to_owned()),
            previous_chrome_plus_version: None,
        };

        state
            .record_install_success(TargetId::Chrome, &receipt)
            .unwrap();

        let saved = &state.saved().targets[&TargetId::Chrome];
        assert_eq!(saved.installed_version.as_deref(), Some("1.2.3"));
        assert_eq!(saved.chrome_plus_version.as_deref(), Some("1.18.2"));
        assert_eq!(
            saved.browser_directory.as_deref(),
            Some(std::path::Path::new(r"D:\Browsers\Chrome\APP"))
        );
        assert_eq!(state.draft(), state.saved());
    }

    #[test]
    fn relative_manager_paths_resolve_against_the_executable_directory() {
        let data_directory = tempdir().unwrap();
        let tool_directory = tempdir().unwrap();
        let state = AppState::with_tool_root(
            Settings {
                show_local_package: true,
                ..Settings::default()
            },
            ConfigStore::new(data_directory.path().join("BrowserHarbor.json")),
            tool_directory.path().to_path_buf(),
        );
        let mut config = TargetConfig::for_target(TargetId::Helium);
        config.browser_root = Some(PathBuf::from(r".\Helium"));
        config.browser_directory = Some(PathBuf::from(r".\Helium\App"));
        config.local_package = Some(PathBuf::from(r".\Download\helium.zip"));

        let resolved = state.resolve_operation_paths(config).unwrap();

        assert_eq!(
            resolved.browser_root,
            Some(tool_directory.path().join("Helium"))
        );
        assert_eq!(
            resolved.browser_directory,
            Some(tool_directory.path().join(r"Helium\App"))
        );
        assert_eq!(
            resolved.local_package,
            Some(tool_directory.path().join(r"Download\helium.zip"))
        );
        assert_eq!(
            resolved.data_directory,
            Some(tool_directory.path().join(r"Helium\Profiles"))
        );
    }

    #[test]
    fn saving_paths_inside_tool_root_rewrites_them_as_absolute() {
        let data_directory = tempdir().unwrap();
        let tool_directory = tempdir().unwrap();
        let browser_root = tool_directory.path().join("Thorium_AVX512");
        let mut state = AppState::with_tool_root(
            Settings {
                show_local_package: true,
                ..Settings::default()
            },
            ConfigStore::new(data_directory.path().join("BrowserHarbor.json")),
            tool_directory.path().to_path_buf(),
        );
        let mut config = TargetConfig::for_target(TargetId::Thorium);
        config.browser_root = Some(browser_root.clone());
        config.browser_directory = Some(browser_root.join("BIN"));
        config.data_directory = Some(browser_root.join("USER_DATA"));
        config.profile_directory = Some(browser_root.join("USER_DATA"));
        config.cache_directory = None;
        config.local_package = Some(PathBuf::from(r"D:\Downloads\thorium.7z"));
        state.update_draft(|settings| {
            settings.targets.insert(TargetId::Thorium, config);
        });

        state.save().unwrap();

        let saved = &state.saved().targets[&TargetId::Thorium];
        assert_eq!(saved.browser_root, Some(browser_root.clone()));
        assert_eq!(saved.browser_directory, Some(browser_root.join("BIN")));
        assert_eq!(saved.data_directory, Some(browser_root.join("USER_DATA")));
        assert_eq!(
            saved.local_package,
            Some(PathBuf::from(r"D:\Downloads\thorium.7z"))
        );
    }

    #[test]
    fn save_if_dirty_only_writes_after_a_change() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));

        assert!(!state.save_if_dirty().unwrap());
        assert!(!path.exists());

        state.update_draft(|settings| settings.theme = crate::domain::settings::ThemeMode::Dark);

        assert!(state.save_if_dirty().unwrap());
        assert!(path.exists());
        assert!(!state.save_if_dirty().unwrap());
    }

    #[test]
    fn switches_between_user_and_portable_configuration_files() {
        let directory = tempdir().unwrap();
        let tool_root = directory.path().join("Tool");
        fs::create_dir_all(&tool_root).unwrap();
        let user_path = directory
            .path()
            .join("Local/browser-harbor/BrowserHarbor.json");
        let portable_path = tool_root.join("BrowserHarbor.json");
        let mut state = AppState::with_config_paths(
            Settings::default(),
            ConfigStore::new(user_path.clone()),
            tool_root,
            user_path.clone(),
            portable_path.clone(),
        );

        state.switch_config_location(true).unwrap();

        assert!(state.is_portable_config());
        assert_eq!(state.config_path(), portable_path);
        assert!(portable_path.is_file());
        assert_eq!(
            ConfigStore::new(portable_path.clone()).load().unwrap(),
            state.saved().clone()
        );

        state.switch_config_location(false).unwrap();

        assert!(!state.is_portable_config());
        assert_eq!(state.config_path(), user_path);
        assert!(user_path.is_file());
        assert!(!portable_path.exists());
    }

    #[test]
    fn root_relative_and_parent_paths_are_rejected() {
        let directory = tempdir().unwrap();
        let state = AppState::new(
            Settings::default(),
            ConfigStore::new(directory.path().join("BrowserHarbor.json")),
        );
        for (path, expected) in [
            (
                PathBuf::from(r"\Helium"),
                PathResolutionError::RootRelative(PathBuf::from(r"\Helium")),
            ),
            (
                PathBuf::from(r"..\Helium"),
                PathResolutionError::ParentTraversal(PathBuf::from(r"..\Helium")),
            ),
        ] {
            let mut config = TargetConfig::for_target(TargetId::Helium);
            config.browser_root = Some(path);
            assert_eq!(state.resolve_operation_paths(config).unwrap_err(), expected);
        }
    }

    #[test]
    fn disposable_cache_lives_under_the_system_temp_directory() {
        let directory = tempdir().unwrap();
        let state = AppState::new(
            Settings::default(),
            ConfigStore::new(directory.path().join("BrowserHarbor.json")),
        );

        assert_eq!(
            state.cache_dir(),
            std::env::temp_dir().join("browser-harbor").join("cache")
        );
        assert!(!state.cache_dir().starts_with(directory.path()));
    }

    #[test]
    fn flush_for_self_update_persists_dirty_draft_then_freezes_writes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));
        state.update_draft(|settings| {
            settings.theme = ThemeMode::Dark;
            settings.window_position = Some(WindowPosition { x: 120, y: 80 });
        });
        assert!(!state.is_write_frozen());

        state.flush_for_self_update().unwrap();

        assert!(state.is_write_frozen());
        assert_eq!(state.draft(), state.saved());
        assert_eq!(state.last_error(), None);
        let persisted = ConfigStore::new(path.clone()).load().unwrap();
        assert_eq!(persisted.theme, ThemeMode::Dark);
        assert_eq!(
            persisted.window_position,
            Some(WindowPosition { x: 120, y: 80 })
        );
        assert_eq!(&persisted, state.saved());
        assert!(!directory.path().join("BrowserHarbor.json.tmp").exists());
        let error = state.save().unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path: frozen } if frozen == path));
    }

    #[test]
    fn frozen_state_refuses_every_write_api_without_touching_disk() {
        let directory = tempdir().unwrap();
        let (root, ini, tool_root) = chromeplus_fixture(&directory);
        let settings = settings_with_chrome_root(&root);
        let user_path = directory
            .path()
            .join("Local/browser-harbor/BrowserHarbor.json");
        let portable_path = tool_root.join("BrowserHarbor.json");
        let mut state = AppState::with_config_paths(
            settings,
            ConfigStore::new(user_path.clone()),
            tool_root,
            user_path.clone(),
            portable_path.clone(),
        );
        state.save().unwrap();
        state.flush_for_self_update().unwrap();
        assert!(state.is_write_frozen());

        let saved_before = state.saved().clone();
        let draft_before = state.draft().clone();
        let ini_before = fs::read(&ini).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(25));
        let before = tree_snapshot(directory.path());

        let mut changed = draft_before.targets[&TargetId::Chrome].clone();
        changed.chrome_plus.command_line = "--must-not-write".into();
        let receipt = crate::services::install::InstallReceipt {
            version: "9.9.9".to_owned(),
            catsxp_build: None,
            installed_channel: None,
            browser_directory: PathBuf::from(r"D:\blocked\App"),
            data_directory: PathBuf::from(r"D:\blocked\Data"),
            profile_directory: PathBuf::from(r"D:\blocked\Profile"),
            cache_directory: None,
            chrome_plus_version: Some("1.18.2".to_owned()),
            previous_chrome_plus_version: None,
        };

        let error = state.save().unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state.save_if_dirty().unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state
            .update_chromeplus_config(TargetId::Chrome, changed, ini.clone())
            .unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state
            .record_install_success(TargetId::Chrome, &receipt)
            .unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state.rebuild_manager_config().unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state.switch_config_location(true).unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state.switch_config_location(false).unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state.flush_for_self_update().unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path } if path == user_path));
        let error = state.repair_chromeplus_paths(TargetId::Chrome).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ConfigError>(),
            Some(ConfigError::WriteFrozen { path }) if path == &user_path
        ));
        let error = state.repair_portable_paths(TargetId::Firefox).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ConfigError>(),
            Some(ConfigError::WriteFrozen { path }) if path == &user_path
        ));

        assert_eq!(state.saved(), &saved_before);
        assert_eq!(state.draft(), &draft_before);
        assert!(!state.has_pending_chromeplus());
        assert_eq!(state.config_path(), user_path);
        assert!(!state.is_portable_config());
        assert!(!portable_path.exists());
        assert!(state.last_error().is_some());
        assert_eq!(fs::read(&ini).unwrap(), ini_before);
        assert_eq!(tree_snapshot(directory.path()), before);
    }

    #[test]
    fn failed_flush_from_invalid_draft_keeps_writes_unfrozen() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));
        let invalid = PathBuf::from(r"..\outside");
        state.update_draft(|settings| {
            settings.theme = ThemeMode::Dark;
            let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
            config.browser_root = Some(invalid.clone());
            config.browser_directory = None;
            config.data_directory = None;
            config.profile_directory = None;
            config.cache_directory = None;
        });

        let error = state.flush_for_self_update().unwrap_err();

        assert!(matches!(error, ConfigError::InvalidPath { path } if path == invalid));
        assert!(!state.is_write_frozen());
        assert!(!path.exists());
        assert_eq!(state.saved(), &Settings::default());

        state.update_draft(|settings| {
            let root = directory.path().join("Firefox");
            let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
            config.browser_root = Some(root);
            config.derive_paths_from_root(TargetId::Firefox);
        });
        state.flush_for_self_update().unwrap();

        assert!(state.is_write_frozen());
        assert_eq!(
            ConfigStore::new(path).load().unwrap().theme,
            ThemeMode::Dark
        );
    }

    #[test]
    fn failed_flush_from_blocked_write_keeps_writes_unfrozen() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let store = ConfigStore::new(path.clone());
        store.save(&Settings::default()).unwrap();
        let blocked = directory.path().join("BrowserHarbor.json.tmp");
        fs::create_dir(&blocked).unwrap();
        let mut state = AppState::new(store.load().unwrap(), ConfigStore::new(path.clone()));
        state.update_draft(|settings| settings.theme = ThemeMode::Dark);

        let error = state.flush_for_self_update().unwrap_err();

        assert!(matches!(error, ConfigError::Write { .. }));
        assert!(!state.is_write_frozen());
        assert_eq!(state.saved().theme, ThemeMode::System);
        assert_eq!(state.draft().theme, ThemeMode::Dark);
        assert!(state.last_error().is_some());

        fs::remove_dir(&blocked).unwrap();
        assert!(state.save_if_dirty().unwrap());
        assert_eq!(state.saved().theme, ThemeMode::Dark);
        assert!(!state.is_write_frozen());

        state.flush_for_self_update().unwrap();
        assert!(state.is_write_frozen());
        assert_eq!(
            ConfigStore::new(path).load().unwrap().theme,
            ThemeMode::Dark
        );
    }

    #[test]
    fn failed_pending_chromeplus_flush_remains_unfrozen_without_updating_files() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempdir().unwrap();
        let (root, ini, tool_root) = chromeplus_fixture(&directory);
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::with_tool_root(
            settings_with_chrome_root(&root),
            ConfigStore::new(path.clone()),
            tool_root,
        );
        state.save().unwrap();
        let saved_before = state.saved().clone();
        let json_before = fs::read(&path).unwrap();
        let ini_before = fs::read(&ini).unwrap();

        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&ini)
            .unwrap();
        let mut changed = state.draft().targets[&TargetId::Chrome].clone();
        changed.chrome_plus.command_line = "--pending".into();
        assert!(
            state
                .update_chromeplus_config(TargetId::Chrome, changed, ini.clone())
                .is_err()
        );
        assert!(state.has_pending_chromeplus());

        let error = state.flush_for_self_update().unwrap_err();

        assert!(matches!(error, ConfigError::ChromePlusSync(_)));
        assert!(!state.is_write_frozen());
        assert!(state.has_pending_chromeplus());
        assert_eq!(state.saved(), &saved_before);
        assert_eq!(fs::read(&path).unwrap(), json_before);
        assert_eq!(fs::read(&ini).unwrap(), ini_before);

        drop(lock);
        state.flush_for_self_update().unwrap();

        assert!(state.is_write_frozen());
        assert!(!state.has_pending_chromeplus());
        assert!(fs::read_to_string(&ini).unwrap().contains("--pending"));
        let persisted = ConfigStore::new(path).load().unwrap();
        assert_eq!(
            persisted.targets[&TargetId::Chrome]
                .chrome_plus
                .command_line,
            "--pending"
        );
    }

    #[test]
    fn flush_applies_pending_chromeplus_transaction_to_ini_and_json_before_freezing() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempdir().unwrap();
        let (root, ini, tool_root) = chromeplus_fixture(&directory);
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::with_tool_root(
            settings_with_chrome_root(&root),
            ConfigStore::new(path.clone()),
            tool_root,
        );
        state.save().unwrap();

        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&ini)
            .unwrap();
        let mut changed = state.draft().targets[&TargetId::Chrome].clone();
        changed.chrome_plus.command_line = "--pending".into();
        assert!(
            state
                .update_chromeplus_config(TargetId::Chrome, changed.clone(), ini.clone())
                .is_err()
        );
        assert!(state.has_pending_chromeplus());
        assert!(!state.is_write_frozen());
        assert!(!fs::read_to_string(&ini).unwrap().contains("--pending"));
        assert!(!fs::read_to_string(&path).unwrap().contains("--pending"));
        drop(lock);

        let backups = root.join("backups");
        let backups_before = tree_snapshot(&backups);
        state.flush_for_self_update().unwrap();

        assert!(state.is_write_frozen());
        assert!(!state.has_pending_chromeplus());
        assert_eq!(state.draft(), state.saved());
        assert_eq!(state.saved().targets[&TargetId::Chrome], changed);
        let ini_text = fs::read_to_string(&ini).unwrap();
        assert!(ini_text.contains("--pending"));
        assert!(!ini_text.contains("--original"));
        let persisted = ConfigStore::new(path.clone()).load().unwrap();
        assert_eq!(
            persisted.targets[&TargetId::Chrome]
                .chrome_plus
                .command_line,
            "--pending"
        );
        assert_eq!(tree_snapshot(&backups), backups_before);
        assert!(!root.join("App/chrome++.ini.pbm.tmp").exists());
        assert!(!directory.path().join("BrowserHarbor.json.tmp").exists());

        let ini_after = fs::read(&ini).unwrap();
        let json_after = fs::read(&path).unwrap();
        let error = state
            .update_chromeplus_config(TargetId::Chrome, changed, ini.clone())
            .unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { .. }));
        assert_eq!(fs::read(&ini).unwrap(), ini_after);
        assert_eq!(fs::read(&path).unwrap(), json_after);
    }

    #[test]
    fn clean_flush_freezes_without_creating_config_and_second_flush_is_refused() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));

        state.flush_for_self_update().unwrap();

        assert!(state.is_write_frozen());
        assert!(!path.exists());
        let error = state.flush_for_self_update().unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { path: frozen } if frozen == path));
        assert!(matches!(state.save(), Err(ConfigError::WriteFrozen { .. })));
        assert!(matches!(
            state.save_if_dirty(),
            Err(ConfigError::WriteFrozen { .. })
        ));
        assert!(!path.exists());

        state.update_draft(|settings| settings.theme = ThemeMode::Dark);
        let error = state.flush_for_self_update().unwrap_err();
        assert!(matches!(error, ConfigError::WriteFrozen { .. }));
        assert!(matches!(
            state.save_if_dirty(),
            Err(ConfigError::WriteFrozen { .. })
        ));
        assert!(!path.exists());
        assert_eq!(state.saved().theme, ThemeMode::System);
        assert_eq!(state.draft().theme, ThemeMode::Dark);
    }

    #[test]
    fn trial_state_refuses_writes_until_verified_commit_proof_then_unlocks() {
        use crate::{domain::settings::ThemeMode, infra::windows::app_update::TrialCommitVerified};

        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::for_update_trial(
            Settings::default(),
            ConfigStore::new(path.clone()),
            directory.path().to_path_buf(),
            path.clone(),
            directory.path().join("portable/BrowserHarbor.json"),
        );

        assert!(state.is_write_frozen());
        assert!(matches!(
            state.save_if_dirty(),
            Err(ConfigError::WriteFrozen { .. })
        ));
        state.update_draft(|settings| settings.theme = ThemeMode::Dark);
        assert!(matches!(state.save(), Err(ConfigError::WriteFrozen { .. })));
        assert!(matches!(
            state.flush_for_self_update(),
            Err(ConfigError::WriteFrozen { .. })
        ));
        let chrome_config = state.draft().targets[&TargetId::Chrome].clone();
        assert!(matches!(
            state.update_chromeplus_config(TargetId::Chrome, chrome_config, path.clone()),
            Err(ConfigError::WriteFrozen { .. })
        ));
        assert!(state.repair_chromeplus_paths(TargetId::Chrome).is_err());
        assert!(!path.exists());
        assert_eq!(state.saved().theme, ThemeMode::System);

        let proof = TrialCommitVerified::fixture_for_app_state();
        state.unlock_for_verified_update(&proof);
        assert!(!state.is_write_frozen());
        assert!(state.save_if_dirty().unwrap());
        assert_eq!(
            ConfigStore::new(path).load().unwrap().theme,
            ThemeMode::Dark
        );
    }

    #[test]
    fn verified_proof_cannot_release_a_handoff_write_freeze() {
        use crate::infra::windows::app_update::TrialCommitVerified;

        let directory = tempdir().unwrap();
        let path = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::new(Settings::default(), ConfigStore::new(path));
        state.flush_for_self_update().unwrap();
        let proof = TrialCommitVerified::fixture_for_app_state();
        state.unlock_for_verified_update(&proof);
        assert!(state.is_write_frozen());
    }

    #[test]
    fn trial_state_reads_legacy_user_config_without_migrating_or_writing() {
        use crate::{domain::target::TargetId, infra::storage};

        let executable_dir = tempdir().unwrap();
        let appdata = tempdir().unwrap();
        let executable = executable_dir.path().join("application.exe");
        let storage = storage::resolve(&executable, Some(appdata.path().as_os_str()));
        let user_dir = storage.user_config_path.parent().unwrap();
        fs::create_dir_all(user_dir).unwrap();
        let legacy_path = user_dir.join(storage::LEGACY_CONFIG_FILE_NAME);
        let legacy_bytes = serde_json::to_vec(&Settings {
            selected_browser: TargetId::Brave,
            ..Settings::default()
        })
        .unwrap();
        fs::write(&legacy_path, &legacy_bytes).unwrap();
        let before: Vec<_> = fs::read_dir(user_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();

        let settings = crate::config::load_for_update_trial(&storage).unwrap();
        assert_eq!(settings.selected_browser, TargetId::Brave);
        let mut state = AppState::for_update_trial(
            settings,
            ConfigStore::new(storage.config_path.clone()),
            executable_dir.path().to_path_buf(),
            storage.user_config_path.clone(),
            storage.portable_config_path.clone(),
        );
        assert!(state.is_write_frozen());
        assert!(matches!(state.save(), Err(ConfigError::WriteFrozen { .. })));
        assert!(!storage.config_path.exists());
        assert_eq!(fs::read(&legacy_path).unwrap(), legacy_bytes);
        let after: Vec<_> = fs::read_dir(user_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(after, before);
        assert!(!storage.portable_config_path.exists());
    }
}
