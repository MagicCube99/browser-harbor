use std::{fs, path::PathBuf};

use browser_harbor::{
    app::AppState,
    config::ConfigStore,
    domain::{
        settings::{CURRENT_SCHEMA_VERSION, Settings},
        target::TargetId,
    },
};
use tempfile::tempdir;

#[test]
fn brave_online_provider_does_not_enter_persisted_configuration() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let mut settings = Settings {
        selected_browser: TargetId::Brave,
        ..Settings::default()
    };
    settings
        .targets
        .get_mut(&TargetId::Brave)
        .unwrap()
        .installed_version = Some("1.100.62".into());
    let store = ConfigStore::new(path.clone());
    store.save(&settings).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let brave = saved["targets"]["brave"].as_object().unwrap();
    for field in ["provider", "release", "artifact", "cachedRelease"] {
        assert!(!brave.contains_key(field));
    }
    assert_eq!(saved["schemaVersion"], CURRENT_SCHEMA_VERSION);
    let loaded = store.load().unwrap();
    store.save(&loaded).unwrap();
    let resaved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(resaved, saved);
}

#[test]
fn legacy_config_compacts_then_persists_a_target_switch() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let mut settings = Settings {
        schema_version: 5,
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let mut value = serde_json::to_value(&settings).unwrap();
    value["targets"]
        .as_object_mut()
        .unwrap()
        .retain(|target, _| target == "chrome");
    fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let store = ConfigStore::new(path.clone());
    settings = store.load().unwrap();
    assert!(store.compact_if_needed(&settings).unwrap());

    let mut state = AppState::with_tool_root(
        settings,
        ConfigStore::new(path.clone()),
        directory.path().to_path_buf(),
    );
    state.select(TargetId::SkyKakapo);
    state.save().unwrap();

    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["schemaVersion"], CURRENT_SCHEMA_VERSION);
    assert_eq!(saved["selectedBrowser"], "sky_kakapo");

    let reloaded = ConfigStore::new(path).load().unwrap();
    let sky = &reloaded.targets[&TargetId::SkyKakapo];
    assert_eq!(sky.browser_root, Some(PathBuf::from(r".\SkyKakapo")));
    assert_eq!(
        sky.browser_directory,
        Some(PathBuf::from(r".\SkyKakapo\App"))
    );
    assert_eq!(
        sky.profile_directory,
        Some(PathBuf::from(r".\SkyKakapo\Profiles"))
    );
}
