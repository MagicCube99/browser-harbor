use std::fs;

use tempfile::tempdir;

use super::{ConfigError, load_for_update_trial};
use crate::{
    domain::{settings::Settings, target::TargetId},
    infra::storage::resolve,
};

fn config(selected: TargetId) -> Vec<u8> {
    serde_json::to_vec(&Settings {
        selected_browser: selected,
        ..Settings::default()
    })
    .unwrap()
}

fn tree(path: std::path::PathBuf) -> Vec<(std::path::PathBuf, Option<Vec<u8>>)> {
    let mut entries = vec![];
    let mut pending = vec![path];
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let kind = metadata.file_type();
            if kind.is_symlink() || (!kind.is_file() && !kind.is_dir()) {
                entries.push((path, None));
            } else if kind.is_dir() {
                entries.push((path.clone(), None));
                pending.push(path);
            } else {
                entries.push((path.clone(), Some(fs::read(path).unwrap())));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

#[cfg(windows)]
fn junction(link: &std::path::Path, target: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let status = Command::new(std::env::var_os("COMSPEC").unwrap())
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .status()
        .unwrap();
    assert!(status.success(), "could not create test junction");
}

#[test]
fn trial_rejects_unexpected_parent_objects_and_broken_ancestor_links_without_writes() {
    let executable_dir = tempdir().unwrap();
    let appdata = tempdir().unwrap();
    let exe = executable_dir.path().join("application.exe");
    let storage = resolve(&exe, Some(appdata.path().as_os_str()));
    let legacy = storage.user_config_path.parent().unwrap();
    let before_exe = tree(executable_dir.path().to_path_buf());

    fs::write(legacy, b"not a dir").unwrap();
    let before_appdata = tree(appdata.path().to_path_buf());
    assert!(matches!(
        load_for_update_trial(&storage),
        Err(ConfigError::Read { .. })
    ));
    assert_eq!(tree(appdata.path().to_path_buf()), before_appdata);
    fs::remove_file(legacy).unwrap();

    fs::create_dir(legacy).unwrap();
    let before_appdata = tree(appdata.path().to_path_buf());
    let settings = load_for_update_trial(&storage).unwrap();
    assert_eq!(settings, Settings::default());
    assert_eq!(tree(appdata.path().to_path_buf()), before_appdata);
    fs::remove_dir(legacy).unwrap();

    #[cfg(windows)]
    {
        let target = appdata.path().join("junction-target");
        fs::create_dir(&target).unwrap();
        junction(legacy, &target);
        fs::remove_dir(&target).unwrap();
        assert!(matches!(
            load_for_update_trial(&storage),
            Err(ConfigError::Read { .. })
        ));
        assert!(fs::symlink_metadata(legacy).is_ok());
        fs::remove_dir(legacy).unwrap();
    }
    assert_eq!(tree(executable_dir.path().to_path_buf()), before_exe);
    assert!(tree(appdata.path().to_path_buf()).is_empty());
}

#[test]
fn trial_prefers_current_portable_over_a_bad_legacy_source() {
    let executable_dir = tempdir().unwrap();
    let appdata = tempdir().unwrap();
    let exe = executable_dir.path().join("application.exe");
    fs::write(
        executable_dir.path().join("BrowserHarbor.json"),
        config(TargetId::Vivaldi),
    )
    .unwrap();
    fs::write(executable_dir.path().join("manager.json"), b"bad legacy").unwrap();
    let storage = resolve(&exe, Some(appdata.path().as_os_str()));
    assert_eq!(
        load_for_update_trial(&storage).unwrap().selected_browser,
        TargetId::Vivaldi
    );
}

#[test]
fn trial_prefers_portable_legacy_and_keeps_it_without_migration() {
    let executable_dir = tempdir().unwrap();
    let appdata = tempdir().unwrap();
    let exe = executable_dir.path().join("application.exe");
    let legacy = executable_dir.path().join("manager.json");
    fs::write(&legacy, config(TargetId::Brave)).unwrap();
    let storage = resolve(&exe, Some(appdata.path().as_os_str()));

    assert_eq!(
        load_for_update_trial(&storage).unwrap().selected_browser,
        TargetId::Brave
    );
    assert_eq!(fs::read(&legacy).unwrap(), config(TargetId::Brave));
    assert!(!executable_dir.path().join("BrowserHarbor.json").exists());
    assert!(!appdata.path().join("browser-harbor").exists());
}

#[test]
fn trial_reports_bad_primary_even_when_legacy_is_valid() {
    let executable_dir = tempdir().unwrap();
    let appdata = tempdir().unwrap();
    let exe = executable_dir.path().join("application.exe");
    let portable = executable_dir.path().join("BrowserHarbor.json");
    fs::write(&portable, b"{bad").unwrap();
    fs::write(
        executable_dir.path().join("manager.json"),
        config(TargetId::Brave),
    )
    .unwrap();
    let storage = resolve(&exe, Some(appdata.path().as_os_str()));

    assert!(matches!(
        load_for_update_trial(&storage),
        Err(ConfigError::InvalidJson { .. })
    ));
    assert_eq!(fs::read(portable).unwrap(), b"{bad");
}

#[test]
fn trial_without_any_source_uses_defaults_without_creating_directories() {
    let executable_dir = tempdir().unwrap();
    let appdata = tempdir().unwrap();
    let exe = executable_dir.path().join("application.exe");
    let storage = resolve(&exe, Some(appdata.path().as_os_str()));
    let before_exe = tree(executable_dir.path().to_path_buf());
    let before_appdata = tree(appdata.path().to_path_buf());

    assert_eq!(
        load_for_update_trial(&storage).unwrap(),
        Settings::default()
    );
    assert_eq!(tree(executable_dir.path().to_path_buf()), before_exe);
    assert_eq!(tree(appdata.path().to_path_buf()), before_appdata);
}

#[test]
fn trial_decodes_supported_legacy_user_config_in_memory() {
    let executable_dir = tempdir().unwrap();
    let appdata = tempdir().unwrap();
    let exe = executable_dir.path().join("application.exe");
    let user_dir = appdata.path().join("browser-harbor");
    fs::create_dir_all(&user_dir).unwrap();
    let mut value = serde_json::to_value(Settings::default()).unwrap();
    value["schemaVersion"] = serde_json::json!(5);
    value["selectedBrowser"] = serde_json::json!("vivaldi");
    let raw = serde_json::to_vec(&value).unwrap();
    fs::write(user_dir.join("BrowserHarbor.json"), &raw).unwrap();
    let storage = resolve(&exe, Some(appdata.path().as_os_str()));

    let settings = load_for_update_trial(&storage).unwrap();
    assert_eq!(settings.selected_browser, TargetId::Vivaldi);
    assert_eq!(settings.schema_version, 13);
    assert_eq!(fs::read(user_dir.join("BrowserHarbor.json")).unwrap(), raw);
}

#[test]
fn trial_reports_ambiguous_adjacent_directories_and_links_without_writes() {
    let executable_dir = tempdir().unwrap();
    let appdata = tempdir().unwrap();
    let exe = executable_dir.path().join("application.exe");
    let user = appdata.path().join("browser-harbor");
    fs::create_dir(&user).unwrap();
    fs::write(user.join("BrowserHarbor.json"), config(TargetId::Brave)).unwrap();
    fs::write(
        executable_dir.path().join("manager.json"),
        config(TargetId::Zen),
    )
    .unwrap();

    let ambiguous = executable_dir.path().join("BrowserHarbor.json");
    fs::create_dir(&ambiguous).unwrap();
    let storage = resolve(&exe, Some(appdata.path().as_os_str()));
    let before = tree(executable_dir.path().to_path_buf());
    assert!(matches!(
        load_for_update_trial(&storage),
        Err(ConfigError::Read { path, .. }) if path == ambiguous
    ));
    assert_eq!(tree(executable_dir.path().to_path_buf()), before);
    assert!(ambiguous.is_dir());

    fs::remove_dir(&ambiguous).unwrap();
    fs::remove_file(executable_dir.path().join("manager.json")).unwrap();
    fs::create_dir(executable_dir.path().join("manager.json")).unwrap();
    assert!(matches!(
        load_for_update_trial(&storage),
        Err(ConfigError::Read { path, .. }) if path == executable_dir.path().join("manager.json")
    ));
    assert!(!ambiguous.exists());

    #[cfg(windows)]
    {
        fs::remove_dir(executable_dir.path().join("manager.json")).unwrap();
        let outside = appdata.path().join("outside");
        fs::create_dir(&outside).unwrap();
        junction(&ambiguous, &outside);
        fs::remove_dir(&outside).unwrap();
        assert!(matches!(
            load_for_update_trial(&storage),
            Err(ConfigError::Read { .. })
        ));
        assert!(fs::symlink_metadata(&ambiguous).is_ok());
        fs::remove_dir(&ambiguous).unwrap();
    }
}
