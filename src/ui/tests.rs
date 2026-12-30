use std::{
    fs,
    ops::{Deref, DerefMut},
    path::PathBuf,
    sync::Arc,
};

use eframe::egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use egui_system_font_provider::SystemFontProvider;
use tempfile::tempdir;

use super::{
    BODY_FONT_SIZE, BrowserHarborApp, DetailTab, LIGHT_PALETTE, ProgramIdentity, StatusTone,
    chrome_plus_update_button_label, chrome_plus_update_hover, configure_context,
    create_auto_shortcut, installed_channel_label, relation_status, set_language,
};
use crate::{
    app::{
        AppState,
        operation::{MetadataSource, UpstreamCheck},
    },
    config::ConfigStore,
    domain::{
        release::{CpuBuild, ReleaseChannel},
        settings::{Language, Settings, ThemeMode},
        target::TargetId,
    },
    infra::ini::{IniEncoding, read_ini, write_ini},
};

fn harness_for(app: BrowserHarborApp) -> Harness<'static, BrowserHarborApp> {
    Harness::builder()
        .with_size(eframe::egui::vec2(560.0, 420.0))
        .with_context_setup(|ctx| {
            ctx.add_font_provider(Arc::new(SystemFontProvider::new()));
            configure_context(ctx, ThemeMode::System);
        })
        .build_eframe(move |_cc| app)
}

struct TestHarness {
    harness: Harness<'static, BrowserHarborApp>,
    _directory: tempfile::TempDir,
}

impl Deref for TestHarness {
    type Target = Harness<'static, BrowserHarborApp>;

    fn deref(&self) -> &Self::Target {
        &self.harness
    }
}

impl DerefMut for TestHarness {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.harness
    }
}

fn harness() -> TestHarness {
    let directory = tempdir().unwrap();
    let state = AppState::new(
        Settings::default(),
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    TestHarness {
        harness: harness_for(BrowserHarborApp::new(state)),
        _directory: directory,
    }
}

#[test]
fn ui_harness_removes_auto_saved_config_after_drop() {
    let marker = format!(
        r"D:\browser-harbor-tempdir-lifecycle-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    {
        let mut harness = harness();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "浏览器根目录")
            .set_text_value_accesskit(&marker);
        harness.run();
    }

    let leaked = fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".tmp"))
        .filter_map(|entry| fs::read(entry.path().join("BrowserHarbor.json")).ok())
        .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .any(|value| {
            value
                .pointer("/targets/firefox/browserRoot")
                .and_then(serde_json::Value::as_str)
                == Some(marker.as_str())
        });

    assert!(
        !leaked,
        "UI test config survived after its TempDir owner was dropped"
    );
}

fn firefox_harness_with_versions(
    local_version: &str,
    upstream_version: &str,
) -> (tempfile::TempDir, Harness<'static, BrowserHarborApp>) {
    let directory = tempdir().unwrap();
    let browser = directory.path().join("Firefox");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::write(program.join("firefox.exe"), b"fixture").unwrap();
    fs::write(
        program.join("application.ini"),
        format!("[App]\r\nName=Firefox\r\nVersion={local_version}\r\n"),
    )
    .unwrap();

    let mut settings = Settings {
        selected_browser: TargetId::Firefox,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.state_mut().latest_versions.insert(
        (TargetId::Firefox, ReleaseChannel::Stable, CpuBuild::X64),
        UpstreamCheck {
            version: upstream_version.to_owned(),
            channel: ReleaseChannel::Stable,
            cpu_build: CpuBuild::X64,
            source: MetadataSource::Official,
            checked_at: 0,
        },
    );
    (directory, harness)
}

#[test]
fn browser_combo_uses_two_ordered_groups_with_sorted_members() {
    let mut harness = harness();
    harness.run();
    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();

    let list = harness.get_by_role(Role::ListBox);
    let chromium = list.get_by_label("Chromium 系");
    let firefox = list.get_by_label("Firefox 系");
    assert_eq!(chromium.accesskit_node().role(), Role::Label);
    assert_eq!(firefox.accesskit_node().role(), Role::Label);
    assert!(chromium.rect().min.x < firefox.rect().min.x);

    let chromium_members = [
        "Brave",
        "Catsxp",
        "Chrome",
        "Helium",
        "Thorium",
        "Turbo",
        "Ungoogled Chromium",
        "Vivaldi",
    ];
    let firefox_members = [
        "Firefox",
        "Floorp",
        "Iceweasel",
        "LibreWolf",
        "SkyKakapo",
        "Zen",
    ];
    let mut previous_y = chromium.rect().min.y;
    for member in chromium_members {
        let y = list.get_by_label(member).rect().min.y;
        assert!(y > previous_y, "{member} is out of order");
        previous_y = y;
    }
    let mut previous_y = firefox.rect().min.y;
    for member in firefox_members {
        let y = list.get_by_label(member).rect().min.y;
        assert!(y > previous_y, "{member} is out of order");
        previous_y = y;
    }
}

#[test]
fn selecting_chrome_changes_the_configured_target() {
    let mut harness = harness();
    harness.run();
    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("Chrome")
        .click();

    harness.run();

    assert_eq!(harness.state().state().selected_target(), TargetId::Chrome);
    assert_eq!(
        harness.state().state().saved().selected_browser,
        TargetId::Chrome
    );
    harness.get_by_label("Chrome++");
}

#[test]
fn switching_targets_keeps_each_browser_paths_isolated() {
    let directory = tempdir().unwrap();
    let tool_root = directory.path().join("Browser");
    let thorium_root = tool_root.join("Thorium_AVX512");
    let mut settings = Settings {
        selected_browser: TargetId::Thorium,
        ..Settings::default()
    };
    let thorium = settings.targets.get_mut(&TargetId::Thorium).unwrap();
    thorium.browser_root = Some(thorium_root.clone());
    thorium.browser_directory = Some(thorium_root.join("BIN"));
    thorium.data_directory = Some(thorium_root.join("USER_DATA"));
    thorium.profile_directory = Some(thorium_root.join("USER_DATA"));
    thorium.cache_directory = None;
    let state = AppState::with_tool_root(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
        tool_root.clone(),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    for (target, expected_name) in [
        (TargetId::Iceweasel, "Iceweasel"),
        (TargetId::SkyKakapo, "SkyKakapo"),
    ] {
        harness
            .get_by_role_and_label(Role::ComboBox, "浏览器")
            .click();
        harness.run();
        harness
            .get_by_role(Role::ListBox)
            .get_by_label(expected_name)
            .click();
        harness.run();

        assert_eq!(harness.state().state().saved().selected_browser, target);
        let config = &harness.state().state().saved().targets[&target];
        assert_eq!(
            config.browser_root,
            Some(PathBuf::from(format!(r".\{expected_name}")))
        );
        assert_eq!(
            config.browser_directory,
            Some(PathBuf::from(format!(r".\{expected_name}\App")))
        );
        assert_eq!(
            harness
                .get_by_role_and_label(Role::TextInput, "浏览器根目录")
                .accesskit_node()
                .value(),
            Some(format!(r".\{expected_name}"))
        );
        assert_eq!(
            harness
                .get_by_role_and_label(Role::TextInput, "程序目录")
                .accesskit_node()
                .value(),
            Some(format!(r".\{expected_name}\App"))
        );
    }

    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Thorium].browser_root,
        Some(thorium_root)
    );
}

#[test]
fn failed_target_switch_keeps_the_previous_browser_selected() {
    let directory = tempdir().unwrap();
    let config_path = directory.path().join("BrowserHarbor.json");
    fs::create_dir(directory.path().join("BrowserHarbor.json.tmp")).unwrap();
    let state = AppState::new(Settings::default(), ConfigStore::new(config_path));
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("Chrome")
        .click();
    harness.run();

    assert_eq!(harness.state().state().selected_target(), TargetId::Firefox);
    assert_eq!(
        harness.state().state().saved().selected_browser,
        TargetId::Firefox
    );
    assert!(harness.state().state().last_error().is_some());
}

#[test]
fn mismatched_browser_identity_requires_install_confirmation() {
    let mut harness = harness();
    harness.run();
    harness.state_mut().program_identity = ProgramIdentity::Mismatch {
        actual: TargetId::Helium,
        product_name: "Helium".to_owned(),
    };
    harness.run();

    harness.get_by_label("下载并安装").click();
    harness.run();

    harness.get_by_label("浏览器身份不一致");
    harness.get_by_label("仍然继续");
    harness.get_by_label("重新选择目录");
    assert!(harness.state().identity_prompt.is_some());
}

#[test]
fn installed_channel_is_inferred_before_replacing_program_files() {
    for (target, product) in [
        (TargetId::Chrome, "Google Chrome Stable"),
        (TargetId::Brave, "Brave Stable"),
    ] {
        assert_eq!(
            installed_channel_label(target, "157.0.1", product),
            Some("Stable")
        );
    }
    assert_eq!(
        installed_channel_label(TargetId::Chrome, "158.0.1", "Google Chrome Beta"),
        Some("Beta")
    );
    assert_eq!(
        installed_channel_label(TargetId::Brave, "1.100.1", "Brave Nightly"),
        Some("Nightly")
    );
    assert_eq!(
        installed_channel_label(TargetId::Brave, "1.99.1", "Brave Beta"),
        Some("Beta")
    );
    assert_eq!(
        installed_channel_label(TargetId::Firefox, "153.6.0esr", "Firefox"),
        Some("ESR")
    );
    assert_eq!(
        installed_channel_label(TargetId::Firefox, "160.0b2", "Firefox"),
        Some("Beta")
    );
    assert_eq!(
        installed_channel_label(TargetId::Firefox, "159.0", "Firefox"),
        Some("Stable")
    );
    assert_eq!(
        installed_channel_label(TargetId::Iceweasel, "115.44.0esr", "Iceweasel"),
        Some("ESR")
    );
    assert_eq!(
        installed_channel_label(TargetId::Iceweasel, "159.0", "Iceweasel"),
        Some("Release")
    );
}

#[test]
fn unmarked_chromium_product_names_do_not_prove_a_stable_channel() {
    for (target, product) in [
        (TargetId::Chrome, "Google Chrome"),
        (TargetId::Brave, "Brave"),
    ] {
        assert_eq!(
            installed_channel_label(target, "159.0.8154.6", product),
            None,
            "{product} without an explicit channel must not be classified as Stable"
        );
    }
}

#[test]
fn chrome_with_generic_product_name_preserves_version_confirmations() {
    for (channel, upstream_version, expected_chip) in [
        (ReleaseChannel::Beta, None, "与上游版本相同"),
        (ReleaseChannel::Stable, Some("0.0.1"), "本地版本较新"),
    ] {
        let directory = tempdir().unwrap();
        let root = directory.path().join("Chrome");
        let program = root.join("App");
        fs::create_dir_all(&program).unwrap();
        fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
        let version =
            crate::services::version_probe::probe_local_version(TargetId::Chrome, &program)
                .unwrap()
                .version;
        let mut settings = Settings {
            selected_browser: TargetId::Chrome,
            auto_check_metadata: false,
            ..Settings::default()
        };
        let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
        config.browser_root = Some(root);
        config.browser_directory = Some(program);
        config.channel = channel;
        let state = AppState::new(
            settings,
            ConfigStore::new(directory.path().join("BrowserHarbor.json")),
        );
        let mut harness = harness_for(BrowserHarborApp::new(state));
        // Both Stable and Beta packages may expose the same generic ProductName.
        harness.state_mut().program_identity = ProgramIdentity::Match {
            product_name: "Google Chrome".to_owned(),
        };
        harness.state_mut().latest_versions.insert(
            (TargetId::Chrome, channel, CpuBuild::X64),
            UpstreamCheck {
                version: upstream_version.unwrap_or(&version).to_owned(),
                channel,
                cpu_build: CpuBuild::X64,
                source: MetadataSource::Official,
                checked_at: 0,
            },
        );
        harness.run();
        assert!(harness.query_by_label("渠道不同").is_none());
        harness.get_by_label(expected_chip);

        harness.state_mut().request_install_action();
        assert!(harness.state().channel_mismatch_prompt.is_none());
        assert!(harness.state().same_version_prompt.is_some());
        assert!(harness.state().operation.is_none());
    }
}

#[test]
fn verified_beta_receipt_survives_reload_and_selection_changes() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("Chrome");
    let program = root.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    let version = crate::services::version_probe::probe_local_version(TargetId::Chrome, &program)
        .unwrap()
        .version;
    fs::create_dir(program.join(&version)).unwrap();
    fs::write(program.join(&version).join("chrome.dll"), b"beta core").unwrap();
    let identity = crate::services::installed_channel::capture(
        TargetId::Chrome,
        &program,
        &version,
        ReleaseChannel::Beta,
    )
    .unwrap()
    .unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        auto_check_metadata: false,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(root);
    config.browser_directory = Some(program.clone());
    config.channel = ReleaseChannel::Stable;
    config.auto_create_shortcut = false;
    let path = directory.path().join("BrowserHarbor.json");
    let mut state = AppState::new(settings, ConfigStore::new(path.clone()));
    state
        .record_install_success(
            TargetId::Chrome,
            &crate::services::install::InstallReceipt {
                version: version.clone(),
                catsxp_build: None,
                installed_channel: Some(identity),
                browser_directory: program.clone(),
                data_directory: directory.path().join("Profiles"),
                profile_directory: directory.path().join("Profiles"),
                cache_directory: None,
                chrome_plus_version: None,
                previous_chrome_plus_version: None,
            },
        )
        .unwrap();
    let settings = ConfigStore::new(path.clone()).load().unwrap();
    assert_eq!(
        settings.targets[&TargetId::Chrome]
            .installed_channel
            .as_ref()
            .unwrap()
            .channel,
        ReleaseChannel::Beta
    );
    let mut harness = harness_for(BrowserHarborApp::new(AppState::new(
        settings,
        ConfigStore::new(path),
    )));
    harness.state_mut().program_identity = ProgramIdentity::Match {
        product_name: "Google Chrome".into(),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while harness
        .state()
        .current_channel_label(TargetId::Chrome, &version, "Google Chrome")
        != Some("Beta")
    {
        harness.run();
        assert!(
            std::time::Instant::now() < deadline,
            "persisted Beta record was not verified after restart"
        );
        std::thread::yield_now();
    }
    harness.state_mut().latest_versions.insert(
        (TargetId::Chrome, ReleaseChannel::Stable, CpuBuild::X64),
        UpstreamCheck {
            version: "0.0.1".into(),
            channel: ReleaseChannel::Stable,
            cpu_build: CpuBuild::X64,
            source: MetadataSource::Official,
            checked_at: 0,
        },
    );
    harness.run();
    harness.get_by_label("渠道不同");
    harness.get_by_label("使用 Stable 渠道安装").click();
    harness.run();
    harness.get_by_label_contains("当前安装：Chrome Beta");
    harness.get_by_label("仍然替换").click();
    harness.run();
    assert!(
        harness.state().same_version_prompt.is_some(),
        "channel confirmation must not bypass downgrade confirmation"
    );
    assert!(
        harness
            .state()
            .same_version_prompt
            .as_ref()
            .unwrap()
            .channel_change_confirmed,
        "downgrade prompt must retain prior channel consent"
    );
    assert!(harness.state().operation.is_none());
    harness.get_by_label("保留当前版本").click();
    harness.run();
    harness.state_mut().state.update_draft(|settings| {
        settings.targets.get_mut(&TargetId::Chrome).unwrap().channel = ReleaseChannel::Beta
    });
    harness.state_mut().latest_versions.insert(
        (TargetId::Chrome, ReleaseChannel::Beta, CpuBuild::X64),
        UpstreamCheck {
            version: version.clone(),
            channel: ReleaseChannel::Beta,
            cpu_build: CpuBuild::X64,
            source: MetadataSource::Official,
            checked_at: 0,
        },
    );
    harness.run();
    harness.get_by_label("与上游版本相同");
    assert!(harness.query_by_label("渠道不同").is_none());
    fs::write(program.join(&version).join("chrome.dll"), b"different core").unwrap();
    assert_eq!(
        harness
            .state()
            .current_channel_label(TargetId::Chrome, &version, "Google Chrome"),
        None
    );
}

#[test]
fn pending_channel_observation_is_retried_after_a_path_change() {
    let directory = tempdir().unwrap();
    let old_program = directory.path().join("old/App");
    let new_program = directory.path().join("new/App");
    fs::create_dir_all(&old_program).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        old_program.join("chrome.exe"),
    )
    .unwrap();
    let version =
        crate::services::version_probe::probe_local_version(TargetId::Chrome, &old_program)
            .unwrap()
            .version;
    fs::create_dir(old_program.join(&version)).unwrap();
    fs::write(old_program.join(&version).join("chrome.dll"), b"beta core").unwrap();
    let identity = crate::services::installed_channel::capture(
        TargetId::Chrome,
        &old_program,
        &version,
        ReleaseChannel::Beta,
    )
    .unwrap()
    .unwrap();
    let observation = crate::services::installed_channel::observe(
        TargetId::Chrome,
        &old_program,
        Some(&identity),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    fs::create_dir_all(&new_program).unwrap();
    fs::copy(
        old_program.join("chrome.exe"),
        new_program.join("chrome.exe"),
    )
    .unwrap();
    fs::create_dir(new_program.join(&version)).unwrap();
    fs::write(new_program.join(&version).join("chrome.dll"), b"beta core").unwrap();
    let mut harness = harness();
    let (sender, receiver) = std::sync::mpsc::channel();
    harness.state_mut().channel_receiver = Some((
        TargetId::Chrome,
        old_program.clone(),
        identity.clone(),
        receiver,
    ));
    harness.state_mut().state.update_draft(|settings| {
        let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
        config.installed_channel = Some(identity);
        config.browser_directory = Some(new_program);
    });
    sender.send(Some(observation)).unwrap();
    harness
        .state_mut()
        .start_channel_observation(TargetId::Chrome);
    harness.state_mut().poll_channel_observation();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        harness.state_mut().poll_channel_observation();
        if harness
            .state()
            .channel_observations
            .contains_key(&TargetId::Chrome)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "new-path observation lost after stale result"
        );
        std::thread::yield_now();
    }
}

#[test]
fn channel_mismatch_shows_warning_chip_and_switch_action() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("Iceweasel");
    let program = root.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::write(program.join("iceweasel.exe"), b"fixture").unwrap();
    fs::write(
        program.join("application.ini"),
        "[App]\r\nName=Iceweasel\r\nVersion=159.0\r\n",
    )
    .unwrap();

    let mut settings = Settings {
        selected_browser: TargetId::Iceweasel,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Iceweasel).unwrap();
    config.browser_root = Some(root.clone());
    config.browser_directory = Some(program);
    config.channel = ReleaseChannel::Esr;

    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.state_mut().latest_versions.insert(
        (TargetId::Iceweasel, ReleaseChannel::Esr, CpuBuild::X64),
        UpstreamCheck {
            version: "115.44.0esr".to_owned(),
            channel: ReleaseChannel::Esr,
            cpu_build: CpuBuild::X64,
            source: MetadataSource::Official,
            checked_at: 0,
        },
    );
    harness.run();

    harness.get_by_label("渠道不同");
    harness.get_by_label("使用 ESR 渠道安装");
    assert!(harness.query_by_label("上游版本较旧").is_none());
    assert!(harness.query_by_label("下载上游版本").is_none());

    harness.get_by_label("使用 ESR 渠道安装").click();
    harness.run();

    harness.get_by_label("渠道与现有安装不一致");
    harness.get_by_label_contains("当前安装：Iceweasel Release 159.0");
    harness.get_by_label_contains("本次选择：ESR");
}

#[test]
fn chromeplus_tab_is_disabled_for_firefox_and_enabled_for_chrome() {
    let mut harness = harness();
    harness.run();
    harness.get_by_role_and_label(Role::Button, "浏览器");
    harness.get_by_label("全局设置");
    harness.get_by_label("自动保存已开启");
    assert!(harness.query_by_label("高级").is_none());
    assert!(harness.query_by_label("支持级别").is_none());
    assert!(
        harness
            .get_by_label("Chrome++")
            .accesskit_node()
            .is_disabled()
    );

    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("Chrome")
        .click();
    harness.run();

    assert!(
        !harness
            .get_by_label("Chrome++")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn overview_integrates_channel_and_build_selectors() {
    let mut harness = harness();
    harness.run();
    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("Iceweasel")
        .click();
    harness.run();

    harness
        .get_by_role_and_label(Role::ComboBox, "渠道")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("Release")
        .click();
    harness.run();
    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Iceweasel].channel,
        ReleaseChannel::Release
    );

    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("Thorium")
        .click();
    harness.run();
    harness
        .get_by_role_and_label(Role::ComboBox, "构建")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("AVX512")
        .click();
    harness.run();
    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Thorium].cpu_build,
        CpuBuild::Avx512
    );
}

#[test]
fn beta_channels_are_exposed_for_selected_targets() {
    let mut harness = harness();
    harness.run();

    for target in [
        TargetId::Brave,
        TargetId::Catsxp,
        TargetId::Chrome,
        TargetId::Firefox,
    ] {
        harness
            .get_by_role_and_label(Role::ComboBox, "浏览器")
            .click();
        harness.run();
        harness
            .get_by_role(Role::ListBox)
            .get_by_label(target.display_name())
            .click();
        harness.run();
        harness
            .get_by_role_and_label(Role::ComboBox, "渠道")
            .click();
        harness.run();
        harness
            .get_by_role(Role::ListBox)
            .get_by_label("Beta")
            .click();
        harness.run();

        assert_eq!(
            harness.state().state().saved().targets[&target].channel,
            ReleaseChannel::Beta
        );
    }

    harness
        .get_by_role_and_label(Role::ComboBox, "渠道")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("ESR")
        .click();
    harness.run();
    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Firefox].channel,
        ReleaseChannel::Esr
    );
}

#[test]
fn overview_uses_inline_metadata_and_action_rows() {
    let mut harness = harness();
    harness
        .state_mut()
        .state
        .update_draft(|settings| settings.show_local_package = true);
    harness.state_mut().state.save().unwrap();
    harness.run();

    let y = |label: &str| harness.get_by_label(label).rect().center().y;
    let x = |label: &str| harness.get_by_label(label).rect().min.x;
    let browser = harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .rect();
    assert!((browser.center().y - y("渠道")).abs() < 1.0);
    assert!((y("渠道") - y("构建")).abs() < 1.0);
    assert!((y("构建") - y("来源")).abs() < 1.0);
    assert!(browser.min.x < x("渠道") && x("渠道") < x("构建") && x("构建") < x("来源"));
    assert!((y("当前版本") - y("上游版本")).abs() < 1.0);
    assert!(y("当前版本") > browser.center().y);
    assert!(harness.query_by_label("内核").is_none());
    assert!(harness.query_by_label("配置").is_none());
    assert!(harness.query_by_label("比较").is_none());

    let check = harness.get_by_label("检查更新").rect();
    let install = harness.get_by_label("下载并安装").rect();
    let local = harness.get_by_label("选择当前版本包").rect();
    assert!((check.center().y - install.center().y).abs() < 1.0);
    assert!((install.center().y - local.center().y).abs() < 1.0);
    assert!(check.max.x < install.min.x && install.max.x < local.min.x);
}

#[test]
fn overview_has_no_scroll_bar() {
    let mut harness = harness();
    harness.run();

    assert!(harness.query_by_role(Role::ScrollBar).is_none());
}

#[test]
fn overview_source_is_a_clickable_upstream_hyperlink() {
    let mut harness = harness();
    harness.run();

    let link = harness.get_by_role_and_label(Role::Link, "Mozilla 官方");
    let y = |label: &str| harness.get_by_label(label).rect().center().y;
    assert!((link.rect().center().y - y("来源")).abs() < 1.0);
    assert!(link.rect().min.x > harness.get_by_label("来源").rect().max.x);

    // Switch to English and verify link label is translated and aligned without scrollbar
    harness.state_mut().state.update_draft(|settings| {
        settings.language = Language::English;
    });
    harness.run();

    let en_link = harness.get_by_role_and_label(Role::Link, "Mozilla official");
    let y_en = |label: &str| harness.get_by_label(label).rect().center().y;
    assert!((en_link.rect().center().y - y_en("Source")).abs() < 1.0);
    assert!(en_link.rect().min.x > harness.get_by_label("Source").rect().max.x);
    assert!(harness.query_by_role(Role::ScrollBar).is_none());
}

#[test]
fn vivaldi_warns_about_password_portability_without_overflowing_the_compact_window() {
    for language in [Language::Chinese, Language::English] {
        let mut harness = harness();
        harness.state_mut().state.update_draft(|settings| {
            settings.selected_browser = TargetId::Vivaldi;
            settings.language = language;
        });
        harness.state_mut().state.save().unwrap();
        harness.run();
        let notice = match language {
            Language::Chinese => "Vivaldi 官方限制：密码无法随目录直接跨机迁移，建议使用 Sync。",
            Language::English => {
                "Vivaldi limitation: passwords cannot move between PCs by folder copy. Use Sync."
            }
        };
        assert!(
            harness.query_by_label(notice).is_some(),
            "Vivaldi's official restriction must be explained in both languages"
        );
        let warning = harness.get_by_label(notice);
        assert!(
            warning.rect().min.y
                > harness
                    .get_by_label(match language {
                        Language::Chinese => "缓存目录",
                        Language::English => "Cache directory",
                    })
                    .rect()
                    .min
                    .y
        );
        assert!(
            warning.rect().max.y
                < harness
                    .get_by_label(match language {
                        Language::Chinese => "自动保存已开启",
                        Language::English => "Autosave on",
                    })
                    .rect()
                    .min
                    .y
        );
        assert!(harness.query_by_role(Role::ScrollBar).is_none());
        harness.state_mut().state.select(TargetId::Chrome);
        harness.run();
        assert!(harness.query_by_label(notice).is_none());
    }
}

#[test]
fn brave_source_link_tracks_the_actual_checked_artifact_provider() {
    use crate::domain::release::ProviderKind;
    let mut harness = harness();
    harness.state_mut().state.select(TargetId::Brave);
    let metadata: crate::services::trusted_metadata::TrustedMetadata =
        serde_json::from_str(include_str!("../../assets/trusted-metadata.json")).unwrap();
    let mut release = metadata
        .releases
        .into_iter()
        .find(|release| {
            release.target == TargetId::Brave && release.channel == ReleaseChannel::Stable
        })
        .unwrap();
    for provider in [ProviderKind::GitHubRelease, ProviderKind::BraveOmaha] {
        release.provider = provider;
        let check =
            UpstreamCheck::fresh(release.version.clone(), release.channel, release.cpu_build);
        harness
            .state_mut()
            .record_checked_release(TargetId::Brave, check, release.clone());
        harness.run();
        let label = super::provider_label(provider);
        harness.get_by_role_and_label(Role::Link, label);
    }
}

#[test]
fn brave_source_survives_download_cache_expiry_and_install_invalidation() {
    use crate::app::operation::{OperationEvent, OperationPhase};
    let directory = tempdir().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut app = app_with_operation_receiver(&directory, receiver);
    app.state.select(TargetId::Brave);
    app.state.update_draft(|settings| {
        settings
            .targets
            .get_mut(&TargetId::Brave)
            .unwrap()
            .auto_create_shortcut = false;
    });
    let metadata: crate::services::trusted_metadata::TrustedMetadata =
        serde_json::from_str(include_str!("../../assets/trusted-metadata.json")).unwrap();
    let release = metadata
        .releases
        .into_iter()
        .find(|release| {
            release.target == TargetId::Brave && release.channel == ReleaseChannel::Stable
        })
        .unwrap();
    let check = UpstreamCheck::fresh(release.version.clone(), release.channel, release.cpu_build);
    app.record_checked_release(TargetId::Brave, check, release.clone());
    let key = (TargetId::Brave, release.channel, release.cpu_build);
    app.checked_releases.get_mut(&key).unwrap().observed_at = 0;
    let mut harness = harness_for(app);
    harness.run();
    assert!(
        harness
            .state()
            .cached_release(
                TargetId::Brave,
                &harness.state().state.draft().targets[&TargetId::Brave]
            )
            .is_none()
    );
    harness.get_by_role_and_label(Role::Link, "GitHub Release");
    // Simulate successful install's real event path, which invalidates reuse.
    sender
        .send(OperationEvent {
            target: TargetId::Brave,
            phase: OperationPhase::Installed {
                receipt: crate::services::install::InstallReceipt {
                    version: release.version,
                    catsxp_build: None,
                    installed_channel: None,
                    browser_directory: directory.path().join("App"),
                    data_directory: directory.path().join("Data"),
                    profile_directory: directory.path().join("Profiles"),
                    cache_directory: None,
                    chrome_plus_version: None,
                    previous_chrome_plus_version: None,
                },
            },
        })
        .unwrap();
    harness.run();
    assert!(!harness.state().checked_releases.contains_key(&key));
    harness.get_by_role_and_label(Role::Link, "GitHub Release");
}

#[test]
fn footer_shows_release_menu_at_the_right_edge() {
    assert_eq!(
        super::RELEASES_URL,
        "https://github.com/MagicCube99/browser-harbor/releases"
    );
    assert_eq!(
        super::GITEE_RELEASES_URL,
        "https://gitee.com/MagicCube99/browser-harbor/releases"
    );
    let mut harness = harness();
    harness.run();

    let version_label = format!("ver {}", env!("CARGO_PKG_VERSION"));
    let version = harness.get_by_role_and_label(Role::Button, &version_label);
    let network = harness.get_by_label("全局设置");
    let theme = harness.get_by_label("外观：跟随系统");

    assert!(version.rect().min.x > network.rect().max.x);
    assert!(version.rect().min.x > theme.rect().max.x);

    version.click();
    harness.run();
    harness.get_by_role_and_label(Role::Link, "GitHub 发布页");
    harness.get_by_role_and_label(Role::Link, "Gitee 发布页");
}

#[test]
fn footer_marks_an_available_app_update() {
    let mut harness = harness();
    harness.state_mut().available_app_update = Some(super::LatestAppRelease {
        version: "99.0.0".to_owned(),
    });
    harness.run();

    harness.get_by_role_and_label(
        Role::Button,
        &format!("ver {} ↑", env!("CARGO_PKG_VERSION")),
    );
}

#[test]
fn footer_truncates_long_status_before_right_controls() {
    let mut harness = harness();
    harness.run();
    let message = format!(
        "Firefox 158.0.1 已安装；快捷方式已创建到 {}；这条状态信息故意很长以验证省略显示",
        r"D:\Tools\Browser\Firefox\Firefox.lnk"
    );
    harness.state_mut().status_message = Some(message.clone());
    harness.run();

    let status = harness.get_by_label(&message);
    let network = harness.get_by_label("全局设置");
    let theme = harness.get_by_label("外观：跟随系统");
    let language = harness.get_by_role_and_label(Role::Button, "界面语言: 中文");
    let version_label = format!("ver {}", env!("CARGO_PKG_VERSION"));
    let version = harness.get_by_role_and_label(Role::Button, &version_label);

    assert!(status.rect().max.x < network.rect().min.x);
    assert!(status.rect().max.x < theme.rect().min.x);
    assert!(status.rect().max.x < language.rect().min.x);
    assert!(status.rect().max.x < version.rect().min.x);
    let gap = network.rect().min.x - status.rect().max.x;
    assert!(
        gap <= 12.0,
        "truncated footer status should use the available width; gap was {gap}"
    );
}

#[test]
fn local_package_is_hidden_until_advanced_setting_is_enabled() {
    let mut harness = harness();
    harness.run();

    assert!(harness.query_by_label("选择当前版本包").is_none());
}

#[test]
fn advanced_local_package_toggle_persists_and_clears_every_selection_without_deleting_files() {
    for language in [Language::Chinese, Language::English] {
        let directory = tempdir().unwrap();
        let package = directory.path().join("official-package.exe");
        fs::write(&package, b"official fixture").unwrap();
        let settings = Settings {
            language,
            show_local_package: true,
            ..Settings::default()
        };
        let json = directory.path().join("BrowserHarbor.json");
        let mut state = AppState::new(settings, ConfigStore::new(json.clone()));
        state.update_draft(|settings| {
            for config in settings.targets.values_mut() {
                config.local_package = Some(package.clone());
            }
        });
        state.save().unwrap();
        let mut app = BrowserHarborApp::new(state);
        app.active_tab = DetailTab::Network;
        let mut harness = harness_for(app);
        harness.run();
        let (advanced, toggle) = if language.is_english() {
            ("Advanced", "Use a local package instead of downloading")
        } else {
            ("高级", "使用本地包替代下载")
        };
        harness.get_by_label(advanced).click();
        harness.run();
        harness.get_by_label(toggle).scroll_to_me();
        harness.run();
        assert!(
            harness.get_by_label(toggle).rect().max.y < 390.0,
            "advanced toggle must be visible after scrolling: {:?}",
            harness.get_by_label(toggle).rect()
        );
        harness.get_by_label(toggle).click();
        harness.run();
        let loaded = ConfigStore::new(json).load().unwrap();
        assert!(!loaded.show_local_package);
        assert!(
            loaded
                .targets
                .values()
                .all(|config| config.local_package.is_none())
        );
        assert_eq!(fs::read(&package).unwrap(), b"official fixture");
        assert!(
            harness
                .state()
                .state
                .draft()
                .targets
                .values()
                .all(|config| config.local_package.is_none())
        );
    }
}

#[test]
fn metadata_settings_are_visible_and_persist() {
    for language in [Language::Chinese, Language::English] {
        let directory = tempdir().unwrap();
        let json = directory.path().join("BrowserHarbor.json");
        let settings = Settings {
            language,
            ..Settings::default()
        };
        let state = AppState::new(settings, ConfigStore::new(json.clone()));
        let mut app = BrowserHarborApp::new(state);
        app.active_tab = DetailTab::Network;
        let mut harness = harness_for(app);
        harness.run();
        let (advanced, auto_check, offline_cache, refresh) = if language.is_english() {
            (
                "Advanced",
                "Automatically check verification info",
                "Use the latest signed offline verification info",
                "Refresh verification info now",
            )
        } else {
            (
                "高级",
                "自动检查校验信息",
                "离线时使用最近一次已签名的校验信息",
                "立即重新获取校验信息",
            )
        };
        harness.get_by_label(advanced).click();
        harness.run();
        harness.get_by_label(auto_check).scroll_to_me();
        harness.run();
        harness.get_by_label(auto_check).click();
        harness.run();
        harness.get_by_label(offline_cache).scroll_to_me();
        harness.run();
        harness.get_by_label(offline_cache).click();
        harness.run();
        harness.get_by_label(refresh).scroll_to_me();
        harness.run();
        assert!(!harness.get_by_label(refresh).accesskit_node().is_disabled());

        let loaded = ConfigStore::new(json).load().unwrap();
        assert!(!loaded.auto_check_metadata);
        assert!(!loaded.use_signed_metadata_cache);
    }
}

#[test]
fn disabled_automatic_metadata_check_does_not_start_a_background_check() {
    let directory = tempdir().unwrap();
    let settings = Settings {
        auto_check_metadata: false,
        ..Settings::default()
    };
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut app = BrowserHarborApp::new(state);
    app.auto_check_enabled = true;
    let mut harness = harness_for(app);
    harness.run();

    assert!(harness.state().operation.is_none());
    assert!(harness.state().auto_checked_keys.is_empty());
}

#[test]
fn disabled_local_package_ignores_legacy_selection() {
    let directory = tempdir().unwrap();
    let mut settings = Settings::default();
    let package = directory.path().join("must-not-be-used.exe");
    let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
    config.local_package = Some(package);
    let input = config.clone();
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    assert!(
        state
            .resolve_operation_paths(input)
            .unwrap()
            .local_package
            .is_none()
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("下载并安装");
    assert!(harness.query_by_label("使用本地包安装").is_none());
    assert!(harness.query_by_label("更换当前版本包").is_none());
}

fn app_with_operation_receiver(
    directory: &tempfile::TempDir,
    receiver: std::sync::mpsc::Receiver<crate::app::operation::OperationEvent>,
) -> BrowserHarborApp {
    use crate::app::operation::{
        OperationMode, OperationPhase, StartOperationRequest, start_operation,
    };
    let settings = Settings::default();
    let mut network = settings.network.clone();
    network.proxy = Some("http://[".to_owned());
    // Invalid proxy fails before any network I/O; replace only the event receiver.
    let mut operation = start_operation(StartOperationRequest {
        channel_change_confirmed: false,
        target: TargetId::Firefox,
        mode: OperationMode::Check,
        target_config: settings.targets[&TargetId::Firefox].clone(),
        network,
        cache_dir: directory.path().join("cache"),
        current_version: None,
        chrome_plus_expected_version: None,
        replace_same_version: false,
        allow_local_package: false,
        allow_signed_metadata_cache: true,
        cached_release: None,
    });
    operation.receiver = receiver;
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut app = BrowserHarborApp::new(state);
    app.operation = Some(operation);
    app.operation_phase = Some(OperationPhase::Preparing);
    app
}

#[test]
fn disconnected_worker_releases_busy_state_and_reports_failure() {
    let directory = tempdir().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    drop(sender);
    let mut harness = harness_for(app_with_operation_receiver(&directory, receiver));
    harness.run();
    assert!(harness.state().operation.is_none());
    assert!(matches!(
        harness.state().operation_phase,
        Some(crate::app::operation::OperationPhase::Failed { .. })
    ));
    assert!(
        !harness
            .get_by_label("下载并安装")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn terminal_event_then_disconnect_preserves_terminal_result() {
    use crate::app::operation::{OperationEvent, OperationPhase};
    let directory = tempdir().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    sender
        .send(OperationEvent {
            target: TargetId::Firefox,
            phase: OperationPhase::Cancelled,
        })
        .unwrap();
    drop(sender);
    let mut harness = harness_for(app_with_operation_receiver(&directory, receiver));
    harness.run();
    assert!(harness.state().operation.is_none());
    assert_eq!(
        harness.state().operation_phase,
        Some(OperationPhase::Cancelled)
    );
}

#[test]
fn close_during_operation_waits_for_terminal_event() {
    use crate::app::operation::{OperationEvent, OperationPhase};
    use eframe::egui::{ViewportCommand, ViewportEvent, ViewportId};
    let directory = tempdir().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut harness = harness_for(app_with_operation_receiver(&directory, receiver));
    harness
        .input_mut()
        .viewports
        .get_mut(&ViewportId::ROOT)
        .unwrap()
        .events
        .push(ViewportEvent::Close);
    harness.step();
    assert!(harness.state().operation.is_some());
    assert!(
        harness.output().viewport_output[&ViewportId::ROOT]
            .commands
            .contains(&ViewportCommand::CancelClose)
    );
    sender
        .send(OperationEvent {
            target: TargetId::Firefox,
            phase: OperationPhase::Cancelled,
        })
        .unwrap();
    harness.step();
    assert!(
        harness.output().viewport_output[&ViewportId::ROOT]
            .commands
            .contains(&ViewportCommand::Close)
    );
}

#[test]
fn downgrade_requires_explicit_confirmation_before_starting_worker() {
    let (_directory, mut harness) = firefox_harness_with_versions("160.0", "156.0");
    harness.run();
    harness.get_by_label("下载上游版本").click();
    harness.run();
    assert!(harness.state().operation.is_none());
    harness.get_by_label("确认降级浏览器");
    harness.get_by_label("保留当前版本").click();
    harness.run();
    assert!(harness.state().operation.is_none());
}

#[test]
fn channel_confirmation_cannot_skip_downgrade_confirmation() {
    let (_directory, mut harness) = firefox_harness_with_versions("160.0", "156.0");
    harness
        .state_mut()
        .start_operation(crate::app::operation::OperationMode::Install, false);
    assert!(harness.state().operation.is_none());
    assert!(harness.state().same_version_prompt.is_some());
}

#[test]
fn chromeplus_ini_failure_keeps_manager_saved_state_and_pending_draft() {
    use std::os::windows::fs::OpenOptionsExt;

    let directory = tempdir().unwrap();
    let browser = directory.path().join("Chrome");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    let ini = program.join("chrome++.ini");
    write_ini(&ini, "[general]\r\ncommand_line=\r\n", IniEncoding::Utf16Le).unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    let json = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(settings, ConfigStore::new(json.clone()));
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("Chrome++").click();
    harness.run();
    let saved = harness.state().state.saved().clone();
    let old_ini = fs::read(&ini).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&ini)
        .unwrap();
    harness
        .get_by_role_and_label(Role::TextInput, "附加参数")
        .set_text_value_accesskit("--pending-retry");
    harness.run();
    assert_eq!(harness.state().state.saved(), &saved);
    assert_ne!(harness.state().state.draft(), harness.state().state.saved());
    assert_eq!(fs::read(&ini).unwrap(), old_ini);
    assert_eq!(ConfigStore::new(json).load().unwrap(), saved);
    drop(lock);
    harness.get_by_label("重试应用 Chrome++ 配置").click();
    harness.run();
    assert_eq!(harness.state().state.draft(), harness.state().state.saved());
    assert!(read_ini(&ini).unwrap().0.contains("--pending-retry"));
}

#[test]
fn chromeplus_json_failure_restores_original_ini_and_can_retry() {
    let directory = tempdir().unwrap();
    let browser = directory.path().join("Chrome");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    let ini = program.join("chrome++.ini");
    write_ini(&ini, "[general]\r\ncommand_line=\r\n", IniEncoding::Utf16Le).unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    let json = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(settings, ConfigStore::new(json.clone()));
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("Chrome++").click();
    harness.run();
    let saved = harness.state().state.saved().clone();
    let old_ini = fs::read(&ini).unwrap();
    let blocked = directory.path().join("BrowserHarbor.json.tmp");
    fs::create_dir(&blocked).unwrap();
    harness
        .get_by_role_and_label(Role::TextInput, "附加参数")
        .set_text_value_accesskit("--json-retry");
    harness.run();
    assert_eq!(harness.state().state.saved(), &saved);
    assert_ne!(harness.state().state.draft(), harness.state().state.saved());
    assert_eq!(fs::read(&ini).unwrap(), old_ini);
    assert_eq!(ConfigStore::new(json).load().unwrap(), saved);
    fs::remove_dir(blocked).unwrap();
    harness.get_by_label("重试应用 Chrome++ 配置").click();
    harness.run();
    assert!(read_ini(&ini).unwrap().0.contains("--json-retry"));
    assert_eq!(harness.state().state.draft(), harness.state().state.saved());
}

#[test]
fn selected_local_package_changes_action_names() {
    let directory = tempdir().unwrap();
    let mut settings = Settings {
        show_local_package: true,
        ..Settings::default()
    };
    settings
        .targets
        .get_mut(&TargetId::Firefox)
        .unwrap()
        .local_package = Some(directory.path().join("Firefox-package.exe"));
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness.get_by_label("更换当前版本包");
    harness.get_by_label("使用本地包安装");
    assert!(harness.query_by_label("选择当前版本包").is_none());
    assert!(harness.query_by_label("下载并安装").is_none());
}

#[test]
fn install_action_is_available_with_the_default_browser_root() {
    let mut harness = harness();
    harness.run();

    assert!(
        !harness
            .get_by_label("下载并安装")
            .accesskit_node()
            .is_disabled()
    );
    harness.get_by_label("检查更新");

    harness
        .get_by_role_and_label(Role::TextInput, "浏览器根目录")
        .set_text_value_accesskit(r"D:\Browsers\Firefox");
    harness.run();

    assert!(
        !harness
            .get_by_label("下载并安装")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn version_status_uses_semantic_tone_and_keeps_missing_state_distinct() {
    use crate::domain::version::VersionRelation;

    assert_eq!(
        relation_status(false, true, VersionRelation::Unknown),
        Some(("无法比较", StatusTone::Error))
    );
    assert_eq!(
        relation_status(true, true, VersionRelation::Same),
        Some(("与上游版本相同", StatusTone::Success))
    );
    assert_eq!(
        relation_status(true, true, VersionRelation::UpstreamNewer),
        Some(("上游有新版本", StatusTone::Info))
    );
    assert_eq!(
        relation_status(true, true, VersionRelation::UpstreamOlder),
        Some(("本地版本较新", StatusTone::Info))
    );
}

#[test]
fn detected_same_version_uses_replace_label_and_requires_confirmation() {
    let (_directory, mut harness) = firefox_harness_with_versions("158.0.1", "158.0.1");
    harness.run();

    harness.get_by_label("与上游版本相同");
    harness.get_by_label("重新下载并替换").click();
    harness.run();
    harness.get_by_label("版本与上游相同");
    harness.get_by_label("继续替换");
    harness.get_by_label("保留当前版本").click();
    harness.run();

    assert!(harness.query_by_label("版本与上游相同").is_none());
    harness.get_by_label("已取消同版本替换");
}

#[test]
fn upstream_direction_drives_upgrade_and_replacement_labels() {
    let (_directory, mut newer) = firefox_harness_with_versions("158.0.1", "159.0.0");
    newer.run();
    newer.get_by_label("上游有新版本");
    newer.get_by_label("下载并升级");

    let (_directory, mut older) = firefox_harness_with_versions("158.0.1", "157.0.9");
    older.run();
    older.get_by_label("本地版本较新");
    older.get_by_label("下载上游版本");
}

#[test]
fn english_upstream_status_fits_the_compact_window_without_clipping() {
    let (_directory, mut harness) =
        firefox_harness_with_versions("148.0.7778.96", "159.0.8154.108");
    harness.state_mut().state.update_draft(|settings| {
        settings.language = Language::English;
    });
    harness.state_mut().state.save().unwrap();
    harness.run();

    let chip = harness.get_by_label("Update available");
    let check_configuration = harness.get_by_label("Check configuration");
    assert!(
        chip.rect().max.x <= 538.0,
        "upstream status chip is clipped at the right edge: {:?}",
        chip.rect()
    );
    assert!(
        (chip.rect().center().y - harness.get_by_label("Upstream version").rect().center().y).abs()
            < 1.0,
        "the concise English status should stay on the version row: {:?}",
        chip.rect()
    );
    assert!(
        check_configuration.rect().max.x <= 548.0,
        "card content is pushed past the right edge: {:?}",
        check_configuration.rect()
    );
    harness.get_by_label("Upstream version");
    harness.get_by_label("159.0.8154.108");
}

#[test]
fn upstream_check_is_scoped_by_release_channel() {
    let directory = tempdir().unwrap();
    let browser = directory.path().join("Iceweasel");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::write(program.join("iceweasel.exe"), b"fixture").unwrap();
    fs::write(
        program.join("application.ini"),
        "[App]\r\nName=Iceweasel\r\nVersion=158.0.1\r\n",
    )
    .unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Iceweasel,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Iceweasel).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.state_mut().latest_versions.insert(
        (TargetId::Iceweasel, ReleaseChannel::Release, CpuBuild::X64),
        UpstreamCheck {
            version: "158.0.1".to_owned(),
            channel: ReleaseChannel::Release,
            cpu_build: CpuBuild::X64,
            source: MetadataSource::Official,
            checked_at: 0,
        },
    );
    harness.run();

    harness.get_by_label("尚未检查上游版本");
    harness.get_by_label("检查并安装/升级");

    harness.state_mut().state.update_draft(|settings| {
        settings
            .targets
            .get_mut(&TargetId::Iceweasel)
            .unwrap()
            .channel = ReleaseChannel::Release;
    });
    harness.run();

    harness.get_by_label("与上游版本相同");
}

#[test]
fn missing_browser_directory_does_not_show_receipt_as_current_version() {
    let directory = tempdir().unwrap();
    let mut settings = Settings::default();
    let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
    let root = directory.path().join("deleted-firefox");
    config.browser_root = Some(root.clone());
    config.browser_directory = Some(root.join("App"));
    config.installed_version = Some("157.0.1".to_owned());
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.state_mut().latest_versions.insert(
        (TargetId::Firefox, ReleaseChannel::Stable, CpuBuild::X64),
        UpstreamCheck {
            version: "157.0.1".to_owned(),
            channel: ReleaseChannel::Stable,
            cpu_build: CpuBuild::X64,
            source: MetadataSource::Official,
            checked_at: 0,
        },
    );
    harness.run();

    harness.get_by_label("目录不存在");
    harness.get_by_label("未安装");
    harness.get_by_label("下载并安装");
    assert!(harness.query_by_label("157.0.1（上次安装）").is_none());
}

#[test]
fn existing_program_directory_without_browser_exe_is_marked_incomplete() {
    let directory = tempdir().unwrap();
    let mut settings = Settings::default();
    let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
    let root = directory.path().join("broken-firefox");
    let program = root.join("App");
    fs::create_dir_all(&program).unwrap();
    config.browser_root = Some(root);
    config.browser_directory = Some(program);
    config.installed_version = Some("157.0.1".to_owned());
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness.get_by_label("安装不完整");
    harness.get_by_label("无法比较");
    assert!(harness.query_by_label("157.0.1（上次安装）").is_none());
}

#[test]
fn network_editor_adds_a_valid_https_accelerator() {
    let mut harness = harness();
    harness.run();
    let network = harness.get_by_label("全局设置");
    let overview = harness.get_by_role_and_label(Role::Button, "浏览器").rect();
    assert!(network.rect().min.y > overview.max.y);
    assert!(network.rect().max.x > overview.max.x);
    network.click();
    harness.run();

    assert!(harness.query_by_label("浏览器").is_none());
    assert!(
        harness
            .query_by_label("以下网络设置应用于全部浏览器，不属于当前选中的单个浏览器。")
            .is_none()
    );
    let accelerators = harness.get_by_label("启用内置下载加速站").rect();
    let custom = harness
        .get_by_role_and_label(Role::TextInput, "加速站前缀")
        .rect();
    let proxy = harness
        .get_by_role_and_label(Role::TextInput, "代理地址")
        .rect();
    assert!(accelerators.min.y < custom.min.y);
    assert!(custom.min.y < proxy.min.y);
    let proxy_section = harness.get_by_label("代理与超时").rect();
    assert!(
        proxy_section.width() >= 60.0,
        "proxy title must not be squeezed by its header control"
    );
    let timeout = harness
        .get_by_role_and_label(Role::SpinButton, "超时")
        .rect();
    assert!(
        (timeout.center().y - proxy_section.center().y).abs() < 8.0,
        "timeout must share the proxy card header row"
    );
    assert!(
        (timeout.min.x - proxy.min.x).abs() < 0.5,
        "timeout and proxy inputs must share the same left edge: {} vs {}",
        timeout.min.x,
        proxy.min.x
    );
    let cache_section = harness.get_by_label("下载缓存").rect();
    assert!((proxy_section.min.y - cache_section.min.y).abs() < 0.5);
    assert!(proxy_section.max.x < cache_section.min.x);
    let clear_cache = harness.get_by_label("清理下载缓存").rect();
    assert!(
        (proxy.max.y - clear_cache.max.y).abs() < 0.5,
        "proxy and cache cards must keep equal content heights"
    );
    let config_section = harness.get_by_label("配置位置").rect();
    assert!(config_section.min.y > proxy_section.max.y.max(cache_section.max.y));
    let user_config = harness.get_by_label("系统用户目录（默认）").rect();
    let portable_config = harness.get_by_label("程序目录（便携）").rect();
    assert!(
        (user_config.center().y - portable_config.center().y).abs() < 8.0,
        "configuration location choices must share one row"
    );
    let config_file_label = harness.get_by_label("当前配置文件").rect();
    let config_path = harness.state().state.config_path().display().to_string();
    let config_path_label = harness.get_by_label(&config_path).rect();
    assert!(
        config_path_label.min.x > config_file_label.max.x,
        "current configuration path must use the remaining row width"
    );
    assert!(
        config_path_label.width() > 300.0,
        "current configuration path must not be confined to a narrow column"
    );
    harness
        .get_by_role_and_label(Role::TextInput, "加速站前缀")
        .set_text_value_accesskit("https://mirror.example/");
    harness.run();
    harness.get_by_label("添加").click();
    harness.run();

    let network = &harness.state().state().draft().network;
    assert_eq!(network.accelerators.len(), 1);
    assert_eq!(network.accelerators[0].prefix, "https://mirror.example/");
    assert_eq!(
        harness.state().state().saved().network.accelerators,
        network.accelerators
    );

    harness.get_by_label("全局设置").click();
    harness.run();
    harness.get_by_role_and_label(Role::Button, "浏览器");
    harness.get_by_label("Chrome++");
}

#[test]
fn global_settings_fit_and_align_in_english() {
    let mut harness = harness();
    harness
        .state_mut()
        .state
        .update_draft(|settings| settings.language = Language::English);
    harness.run();
    harness.get_by_label("Global settings").click();
    harness.run();

    assert!(
        harness.query_by_role(Role::ScrollBar).is_none(),
        "English global settings must fit without scrolling"
    );
    let timeout = harness
        .get_by_role_and_label(Role::SpinButton, "Timeout")
        .rect();
    let proxy = harness
        .get_by_role_and_label(Role::TextInput, "Proxy address")
        .rect();
    assert!((timeout.min.x - proxy.min.x).abs() < 0.5);
    harness.get_by_label("Current config file");
    set_language(Language::Chinese);
}

#[test]
fn global_settings_switches_manager_config_between_user_and_program_directories() {
    let directory = tempdir().unwrap();
    let tool_root = directory.path().join("Tool");
    fs::create_dir_all(&tool_root).unwrap();
    let user_path = directory
        .path()
        .join("Local/browser-harbor/BrowserHarbor.json");
    let portable_path = tool_root.join("BrowserHarbor.json");
    let state = AppState::with_config_paths(
        Settings::default(),
        ConfigStore::new(user_path.clone()),
        tool_root,
        user_path.clone(),
        portable_path.clone(),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("全局设置").click();
    harness.run();

    harness
        .get_by_role_and_label(Role::RadioButton, "程序目录（便携）")
        .scroll_to_me();
    harness.run();
    harness
        .get_by_role_and_label(Role::RadioButton, "程序目录（便携）")
        .click();
    harness.run();

    assert!(portable_path.is_file());
    assert!(harness.state().state().is_portable_config());
    harness.get_by_label_contains("配置位置已切换");

    harness
        .get_by_role_and_label(Role::RadioButton, "系统用户目录（默认）")
        .scroll_to_me();
    harness.run();
    harness
        .get_by_role_and_label(Role::RadioButton, "系统用户目录（默认）")
        .click();
    harness.run();

    assert!(user_path.is_file());
    assert!(!portable_path.exists());
    assert!(!harness.state().state().is_portable_config());
}

#[test]
fn chromeplus_full_exposes_common_ini_controls() {
    let mut harness = harness();
    harness.run();
    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("Chrome")
        .click();
    harness.run();

    harness.get_by_label("Chrome++").click();
    harness.run();

    harness.get_by_label("当前浏览器：Chrome");
    assert!(
        harness
            .query_by_role_and_label(Role::ComboBox, "浏览器")
            .is_none()
    );
    harness.get_by_label("双击关闭标签");
    harness.get_by_label("右键关闭标签");
    harness.get_by_label("保留最后一个标签");
    harness.get_by_label("标签栏滚轮切换");
    harness.get_by_label("按住右键滚轮切换");
    harness.get_by_label("地址栏新标签打开");
    harness.get_by_label("书签在新标签打开");
    harness.get_by_label("禁用指定新标签页");
    harness.get_by_label("悬停自动切换标签");
    harness.get_by_label("新标签匹配");
    harness.get_by_label("启动命令");
    harness.get_by_label("退出命令");
    harness.get_by_label("老板键");
    harness.get_by_label("翻译键");
    harness.get_by_label("免系统验证查看密码");
    harness.get_by_label("启用 win32k");
    harness.get_by_label("忽略企业策略");
    harness.get_by_label("抑制错误升级提示");
    harness.get_by_label("按键映射");
    let integration = harness.get_by_label("Chrome++ 集成").rect();
    let configuration = harness.get_by_label("配置文件").rect();
    harness.get_by_label("Chrome++ 源码与 GPL-3.0 许可证");
    let mode_row = harness.get_by_label("模式").rect();
    let status_row = harness.get_by_label("状态").rect();
    let source_row = harness.get_by_label("来源").rect();
    assert!((mode_row.min.x - status_row.min.x).abs() < 1.0);
    assert!((mode_row.min.x - source_row.min.x).abs() < 1.0);
    assert!(mode_row.center().y < status_row.center().y);
    assert!(status_row.center().y < source_row.center().y);
    assert!((integration.center().y - configuration.center().y).abs() < 1.0);
    let version = harness.get_by_label("—").rect();
    let check = harness.get_by_label("检查更新").rect();
    assert!(integration.max.x < version.min.x && version.max.x < check.min.x);
    assert!((integration.center().y - version.center().y).abs() < 1.0);
    assert!((integration.center().y - check.center().y).abs() < 1.0);
    let load = harness.get_by_label("从 INI 载入").rect();
    let open = harness.get_by_label("打开配置文件").rect();
    let more = harness.get_by_label("更多操作…").rect();
    let window_right = 560.0;
    assert!(load.min.x > integration.max.x);
    assert!(load.width() > 180.0);
    assert!((load.min.x - open.min.x).abs() < 1.0);
    assert!((load.min.x - more.min.x).abs() < 1.0);
    assert!(load.min.y < open.min.y && open.min.y < more.min.y);
    assert!(more.max.x <= window_right);
    harness.get_by_label("更多操作…").click();
    harness.run();
    harness.get_by_label("打开所在文件夹");
    harness.get_by_label("备份当前 INI");
    harness.get_by_label("恢复默认配置");
}

#[test]
fn chromeplus_header_fits_in_english() {
    let directory = tempdir().unwrap();
    let settings = Settings {
        selected_browser: TargetId::Chrome,
        language: Language::English,
        ..Settings::default()
    };
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("Chrome++").click();
    harness.run();

    let integration = harness.get_by_label("Chrome++ integration").rect();
    let configuration = harness.get_by_label("Configuration file").rect();
    let version = harness.get_by_label("—").rect();
    let check = harness.get_by_label("Check for updates").rect();
    assert!(integration.width() > 100.0);
    assert!(integration.max.x < version.min.x && version.max.x < check.min.x);
    assert!((integration.center().y - version.center().y).abs() < 1.0);
    assert!((integration.center().y - check.center().y).abs() < 1.0);
    assert!((integration.center().y - configuration.center().y).abs() < 1.0);

    set_language(Language::Chinese);
}

#[test]
fn uninstalled_chromeplus_does_not_show_stored_version() {
    let directory = tempdir().unwrap();
    let browser = directory.path().join("Chrome");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    config.chrome_plus_version = Some("1.18.2".to_owned());
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.state_mut().active_tab = DetailTab::ChromePlus;
    harness
        .state_mut()
        .chrome_plus_latest
        .insert(TargetId::Chrome, "1.18.3".to_owned());
    harness.run();

    harness.get_by_label("尚未安装");
    harness.get_by_label("—");
    assert!(harness.query_by_label("v1.18.2").is_none());
    assert!(harness.query_by_label("更新 Chrome++ 到 1.18.3").is_none());
    let config = &harness.state().state().draft().targets[&TargetId::Chrome];
    assert!(
        harness
            .state()
            .chrome_plus_pending_update(TargetId::Chrome, config)
            .is_none()
    );
}

#[test]
fn chromeplus_update_blocks_when_multiple_target_instances_are_running() {
    use std::process::{Child, Command, Stdio};

    struct Children(Vec<Child>);
    impl Drop for Children {
        fn drop(&mut self) {
            for child in &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let directory = tempdir().unwrap();
    let browser = directory.path().join("Chrome");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    let executable = program.join("chrome.exe");
    fs::copy(std::env::var_os("COMSPEC").unwrap(), &executable).unwrap();
    write_ini(
        &program.join("chrome++.ini"),
        "[general]\r\ncommand_line=\r\n",
        IniEncoding::Utf16Le,
    )
    .unwrap();
    let _children = Children(
        (0..2)
            .map(|_| {
                Command::new(&executable)
                    .args(["/C", "ping 127.0.0.1 -n 10 > nul"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect(),
    );
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    config.data_directory = Some(r"D:\Browser\Chrome\Profiles".into());
    config.profile_directory = Some(r"D:\Browser\Chrome\Profiles".into());
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    let app = harness.state_mut();
    app.active_tab = DetailTab::ChromePlus;
    app.chrome_plus_versions
        .insert(TargetId::Chrome, Some("1.18.2".to_owned()));
    app.chrome_plus_latest
        .insert(TargetId::Chrome, "1.18.3".to_owned());
    harness.run();

    harness.get_by_label("更新 Chrome++ 到 1.18.3").click();
    harness.run();

    harness.get_by_label("检测到 2 个 Chrome 进程；请手工关闭所有 Chrome 实例后再更新 Chrome++");
    assert!(harness.state().operation.is_none());
}

#[test]
fn chromeplus_update_ignores_other_browser_programs() {
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let directory = tempdir().unwrap();
    let browser = directory.path().join("Chrome");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    write_ini(
        &program.join("chrome++.ini"),
        "[general]\r\ncommand_line=\r\n",
        IniEncoding::Utf16Le,
    )
    .unwrap();
    let other = directory.path().join("Helium/App");
    fs::create_dir_all(&other).unwrap();
    let other_executable = other.join("helium.exe");
    fs::copy(std::env::var_os("COMSPEC").unwrap(), &other_executable).unwrap();
    let _other_child = ChildGuard(
        Command::new(&other_executable)
            .args(["/C", "ping 127.0.0.1 -n 10 > nul"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    config.data_directory = Some(r"D:\Browser\Chrome\Profiles".into());
    config.profile_directory = Some(r"D:\Browser\Chrome\Profiles".into());
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    let app = harness.state_mut();
    app.active_tab = DetailTab::ChromePlus;
    app.chrome_plus_versions
        .insert(TargetId::Chrome, Some("1.18.2".to_owned()));
    app.chrome_plus_latest
        .insert(TargetId::Chrome, "1.18.3".to_owned());
    harness.run();

    harness.get_by_label("更新 Chrome++ 到 1.18.3").click();
    harness.run();

    harness.get_by_label("Chrome++ 1.18.2 → 1.18.3");
    assert!(harness.state().operation.is_none());
}

#[test]
fn browser_upgrade_prompt_names_both_version_transitions() {
    let mut harness = harness();
    harness.state_mut().browser_upgrade_prompt = Some(super::BrowserUpgradePrompt {
        target: TargetId::Firefox,
        current_browser: "159.0".to_owned(),
        upstream_browser: "160.0".to_owned(),
        chrome_plus_current: "1.18.2".to_owned(),
        chrome_plus_latest: "1.18.3".to_owned(),
        replace_same_version: false,
    });
    harness.run();

    harness.get_by_label("同时更新 Chrome++");
    harness.get_by_label("浏览器：159.0 → 160.0");
    harness.get_by_label("Chrome++：1.18.2 → 1.18.3");
}

#[test]
fn chromeplus_edits_autosave_manager_state_and_ini() {
    let directory = tempdir().unwrap();
    let browser = directory.path().join("Chrome");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    let ini = program.join("chrome++.ini");
    write_ini(&ini, "[general]\r\ncommand_line=\r\n", IniEncoding::Utf16Le).unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("Chrome++").click();
    harness.run();

    harness
        .get_by_role_and_label(Role::TextInput, "附加参数")
        .set_text_value_accesskit("--autosave-test");
    harness.run();

    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Chrome]
            .chrome_plus
            .command_line,
        "--autosave-test"
    );
    let (ini_text, _) = read_ini(&ini).unwrap();
    assert!(ini_text.contains("--autosave-test"));
}

#[test]
fn chromeplus_installed_version_is_probed_from_version_dll() {
    let directory = tempdir().unwrap();
    let browser = directory.path().join("Chrome");
    let program = browser.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        program.join("version.dll"),
    )
    .unwrap();
    write_ini(
        &program.join("chrome++.ini"),
        "[general]\r\n",
        IniEncoding::Utf16Le,
    )
    .unwrap();
    let expected = crate::runtime::chromeplus::installed_version(&program).unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(browser);
    config.browser_directory = Some(program);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("Chrome++").click();
    harness.run();

    harness.get_by_label(&format!("v{expected}"));
    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Chrome]
            .chrome_plus_version
            .as_deref(),
        Some(expected.as_str())
    );
}

#[test]
fn experimental_chromium_targets_expose_full_chromeplus() {
    for (browser, target) in [
        ("Brave", TargetId::Brave),
        ("Helium", TargetId::Helium),
        ("Ungoogled Chromium", TargetId::UngoogledChromium),
    ] {
        let mut harness = harness();
        harness.run();
        harness
            .get_by_role_and_label(Role::ComboBox, "浏览器")
            .click();
        harness.run();
        harness
            .get_by_role(Role::ListBox)
            .get_by_label(browser)
            .click();
        harness.run();
        assert_eq!(harness.state().state().selected_target(), target);
        harness.get_by_label("Chrome++").click();
        harness.run();

        harness.get_by_label("启动命令");
        harness.get_by_label("禁用指定新标签页");
        harness.get_by_label("免系统验证查看密码");
        harness.get_by_label("按键映射");
    }
}

#[test]
fn chrome_plus_update_button_reflects_the_last_check() {
    assert_eq!(chrome_plus_update_button_label(None, None), "检查更新");
    assert_eq!(
        chrome_plus_update_button_label(Some("1.18.2"), Some("1.18.2")),
        "已最新"
    );
    assert_eq!(
        chrome_plus_update_button_label(Some("1.18.1"), Some("1.18.2")),
        "可更新"
    );
    assert_eq!(
        chrome_plus_update_button_label(Some("1.18.2"), Some("1.18.2-beta")),
        "检查更新"
    );
}

#[test]
fn manual_version_check_clears_previous_result_before_starting() {
    let directory = tempdir().unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    settings.network.proxy = Some("http://[".to_owned());
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut app = BrowserHarborApp::new(state);
    let config = app.state.draft().targets[&TargetId::Chrome].clone();
    app.latest_versions.insert(
        (TargetId::Chrome, config.channel, config.cpu_build),
        UpstreamCheck::fresh("156.0.4314.50".to_owned(), config.channel, config.cpu_build),
    );

    app.start_operation(crate::app::operation::OperationMode::Check, false);

    assert!(app.latest_check(TargetId::Chrome, &config).is_none());
}

#[test]
fn chromeplus_update_hover_separates_detection_from_installation() {
    let hover = chrome_plus_update_hover(Language::Chinese, "1.18.2", "1.18.3");
    assert!(hover.contains("点击后才会下载并替换"));
    assert!(hover.contains("完成后版本才会变化"));
}

#[test]
fn every_directory_field_has_a_folder_picker() {
    let mut harness = harness();
    harness.run();

    let labels = ["浏览器根目录", "程序目录", "用户数据目录", "缓存目录"];
    for label in labels {
        assert_eq!(
            harness
                .get_by_role_and_label(Role::Button, &format!("选择{label}"))
                .accesskit_node()
                .role(),
            Role::Button
        );
    }
    let label_left = labels.map(|label| {
        harness
            .get_by_role_and_label(Role::Label, label)
            .rect()
            .min
            .x
    });
    let input_left = labels.map(|label| {
        harness
            .get_by_role_and_label(Role::TextInput, label)
            .rect()
            .min
            .x
    });
    assert!(
        label_left
            .iter()
            .all(|left| (left - label_left[0]).abs() < 0.5)
    );
    assert!(
        input_left
            .iter()
            .all(|left| (left - input_left[0]).abs() < 0.5),
        "{input_left:?}"
    );
    assert!(harness.query_by_label("Profile 位置").is_none());
    let shortcut = harness.get_by_label("快捷方式：开");
    assert!(!shortcut.accesskit_node().is_disabled());
    let input_right = labels.map(|label| {
        harness
            .get_by_role_and_label(Role::TextInput, label)
            .rect()
            .max
            .x
    });
    assert!(
        input_right[1..]
            .iter()
            .all(|right| (right - shortcut.rect().max.x).abs() < 1.0),
        "shortcut action must share lower directory fields' right edge: shortcut={}, inputs={input_right:?}",
        shortcut.rect().max.x
    );
}

#[test]
fn separate_profile_location_is_shown_only_for_targets_that_need_it() {
    let directory = tempdir().unwrap();
    let settings = Settings {
        selected_browser: TargetId::Floorp,
        ..Settings::default()
    };
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_role_and_label(Role::TextInput, "Profile 位置");
    assert!(harness.query_by_label("Profile 目录").is_none());
}

#[test]
fn shared_user_data_edit_updates_the_internal_profile_path() {
    let directory = tempdir().unwrap();
    let settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness
        .get_by_role_and_label(Role::TextInput, "用户数据目录")
        .set_text_value_accesskit(r"D:\ChromeData");
    harness.run();
    let config = &harness.state().state().saved().targets[&TargetId::Chrome];
    assert_eq!(config.data_directory, Some(r"D:\ChromeData".into()));
    assert_eq!(config.profile_directory, Some(r"D:\ChromeData".into()));
}

#[test]
fn shortcut_auto_creation_is_on_by_default_and_can_be_disabled() {
    let mut harness = harness();
    harness.run();

    harness.get_by_label("快捷方式：开").click();
    harness.run();

    harness.get_by_label("快捷方式：关");
    assert!(!harness.state().state().saved().targets[&TargetId::Firefox].auto_create_shortcut);
}

#[test]
fn skykakapo_uses_app_and_shows_profile_followed_cache() {
    let mut harness = harness();
    harness.run();
    harness
        .get_by_role_and_label(Role::ComboBox, "浏览器")
        .click();
    harness.run();
    harness
        .get_by_role(Role::ListBox)
        .get_by_label("SkyKakapo")
        .click();
    harness.run();

    assert_eq!(
        harness
            .get_by_role_and_label(Role::TextInput, "程序目录")
            .accesskit_node()
            .value(),
        Some(".\\SkyKakapo\\App".to_owned())
    );
    assert!(
        harness
            .query_by_role_and_label(Role::TextInput, "缓存目录")
            .is_none()
    );
    harness.get_by_label("跟随 PortableData");
}

#[test]
fn auto_shortcut_creation_respects_the_enabled_flag() {
    let root = tempdir().unwrap();
    let windows = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
    let program = root.path().join("App");
    fs::create_dir_all(&program).unwrap();
    let executable = program.join("firefox.exe");
    fs::copy(
        PathBuf::from(windows).join(r"System32\notepad.exe"),
        &executable,
    )
    .unwrap();

    assert_eq!(
        create_auto_shortcut(TargetId::Firefox, false, root.path(), &program).unwrap(),
        None
    );
    assert!(!root.path().join("Firefox.lnk").exists());

    let shortcut = create_auto_shortcut(TargetId::Firefox, true, root.path(), &program).unwrap();
    assert_eq!(shortcut, Some(root.path().join("Firefox.lnk")));
}

#[test]
fn browser_root_change_is_saved_immediately() {
    let mut harness = harness();
    harness.run();
    let field = harness.get_by_role_and_label(Role::TextInput, "浏览器根目录");
    field.set_text_value_accesskit(r"D:\draft");
    harness.run();
    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Firefox].browser_root,
        Some(PathBuf::from(r"D:\draft"))
    );
    let config = &harness.state().state().saved().targets[&TargetId::Firefox];
    assert_eq!(
        config.browser_directory,
        Some(PathBuf::from(r"D:\draft\App"))
    );
    assert_eq!(
        config.data_directory,
        Some(PathBuf::from(r"D:\draft\Profiles"))
    );
    assert_eq!(
        config.profile_directory,
        Some(PathBuf::from(r"D:\draft\Profiles"))
    );
    assert_eq!(config.cache_directory, None);
    assert_eq!(
        harness.state().state().draft(),
        harness.state().state().saved()
    );
}

#[test]
fn browser_root_hint_follows_the_selected_target() {
    assert_eq!(
        super::browser_root_hint(TargetId::Helium),
        r"例如 .\Helium 或 D:\Tools\Browser\Helium"
    );
    assert_eq!(
        super::browser_root_hint(TargetId::Chrome),
        r"例如 .\Chrome 或 D:\Tools\Browser\Chrome"
    );
}

#[test]
fn configuration_diagnostics_open_from_path_section() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("Chrome");
    let program = root.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::create_dir_all(root.join("Profiles")).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        program.join("version.dll"),
    )
    .unwrap();
    fs::write(
        program.join("chrome++.ini"),
        "[general]\r\ndata_dir=%app%\\..\\Profiles\r\ncache_dir=none\r\n",
    )
    .unwrap();

    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(root);
    config.derive_paths_from_root(TargetId::Chrome);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness
        .get_by_role_and_label(Role::Button, "检查配置")
        .click();
    harness.run();

    harness.get_by_role_and_label(Role::Label, "检查配置");
    assert!(harness.query_by_label("检查结果：正常").is_some());
    assert!(harness.query_by_label("Profile 位置").is_none());
}

#[test]
fn chromeplus_path_repair_requires_confirmation_and_creates_backup() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("Chrome");
    let program = root.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::create_dir_all(root.join("Profiles")).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        program.join("version.dll"),
    )
    .unwrap();
    fs::write(
        program.join("chrome++.ini"),
        format!(
            "[general]\r\ndata_dir={}\r\ncache_dir=none\r\n",
            root.join("Profiles").display()
        ),
    )
    .unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(root.clone());
    config.derive_paths_from_root(TargetId::Chrome);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness
        .get_by_role_and_label(Role::Button, "检查配置")
        .click();
    harness.run();
    harness
        .get_by_role_and_label(Role::Button, "修复 Chrome++ 路径")
        .click();
    harness.run();

    assert!(
        harness
            .query_by_label("将备份 chrome++.ini 并只修复路径键。")
            .is_some()
    );
    harness
        .get_by_role_and_label(Role::Button, "确认修复")
        .click();
    harness.run();

    assert!(harness.query_by_label("检查结果：正常").is_some());
    let ini = fs::read_to_string(program.join("chrome++.ini")).unwrap();
    assert!(ini.contains(r"data_dir=%app%\..\Profiles"));
    assert!(
        fs::read_dir(root.join("backups"))
            .unwrap()
            .any(|entry| entry.unwrap().file_type().unwrap().is_file())
    );
}

#[test]
fn iceweasel_portable_paths_can_be_repaired_from_health_dialog() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("Iceweasel");
    let program = root.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::create_dir_all(root.join("Profiles")).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        program.join("iceweasel.exe"),
    )
    .unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        program.join("portable64.dll"),
    )
    .unwrap();
    fs::write(
        program.join("application.ini"),
        "[App]\r\nVersion=159.0\r\n",
    )
    .unwrap();
    fs::write(
        program.join("portable.ini"),
        format!(
            "[General]\r\nPortable=1\r\nPortableDataPath={}\r\n[Env]\r\nTmpDataPath=\r\n",
            root.join("Profiles").display()
        ),
    )
    .unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Iceweasel,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Iceweasel).unwrap();
    config.browser_root = Some(root.clone());
    config.derive_paths_from_root(TargetId::Iceweasel);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness
        .get_by_role_and_label(Role::Button, "检查配置")
        .click();
    harness.run();
    harness
        .get_by_role_and_label(Role::Button, "修复便携配置")
        .click();
    harness.run();

    assert!(
        harness
            .query_by_label("将备份 portable.ini 并只修复路径键。")
            .is_some()
    );
    harness
        .get_by_role_and_label(Role::Button, "确认修复")
        .click();
    harness.run();

    assert!(harness.query_by_label("检查结果：正常").is_some());
    let ini = fs::read_to_string(program.join("portable.ini")).unwrap();
    assert!(ini.contains(r"PortableDataPath=..\Profiles"));
    assert!(
        fs::read_dir(root.join("backups"))
            .unwrap()
            .any(|entry| entry.unwrap().file_type().unwrap().is_file())
    );
}

#[test]
fn relocation_preview_does_not_save_until_applied() {
    let directory = tempdir().unwrap();
    let old_root = directory.path().join("OldChrome");
    let new_root = directory.path().join("NewChrome");
    fs::create_dir_all(new_root.join("App")).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        new_root.join("App/chrome.exe"),
    )
    .unwrap();
    let mut settings = Settings {
        selected_browser: TargetId::Chrome,
        ..Settings::default()
    };
    let config = settings.targets.get_mut(&TargetId::Chrome).unwrap();
    config.browser_root = Some(old_root.clone());
    config.derive_paths_from_root(TargetId::Chrome);
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness.state_mut().open_health_dialog();
    harness.state_mut().stage_relocation(new_root.clone());

    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Chrome].browser_root,
        Some(old_root)
    );
    assert!(
        harness
            .state()
            .health_dialog
            .as_ref()
            .and_then(|dialog| dialog.relocation_warning.as_deref())
            .is_some()
    );

    harness.state_mut().apply_staged_relocation();

    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Chrome].browser_root,
        Some(new_root)
    );
}

#[test]
fn derived_paths_survive_configuration_reload() {
    let directory = tempdir().unwrap();
    let config_path = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(Settings::default(), ConfigStore::new(config_path.clone()));
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness
        .get_by_role_and_label(Role::TextInput, "浏览器根目录")
        .set_text_value_accesskit(r"D:\Persisted\Firefox");
    harness.run();
    drop(harness);

    let reloaded = ConfigStore::new(config_path).load().unwrap();
    let config = &reloaded.targets[&TargetId::Firefox];
    assert_eq!(
        config.browser_root,
        Some(PathBuf::from(r"D:\Persisted\Firefox"))
    );
    assert_eq!(
        config.browser_directory,
        Some(PathBuf::from(r"D:\Persisted\Firefox\App"))
    );
    assert_eq!(
        config.data_directory,
        Some(PathBuf::from(r"D:\Persisted\Firefox\Profiles"))
    );
    assert_eq!(
        config.profile_directory,
        Some(PathBuf::from(r"D:\Persisted\Firefox\Profiles"))
    );
    assert_eq!(config.cache_directory, None);
}

#[test]
fn every_edit_is_saved_without_a_save_button() {
    let directory = tempdir().unwrap();
    let state = AppState::new(
        Settings::default(),
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness
        .get_by_role_and_label(Role::TextInput, "浏览器根目录")
        .set_text_value_accesskit(r"D:\saved");
    harness.run();
    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Firefox].browser_root,
        Some(PathBuf::from(r"D:\saved"))
    );

    harness
        .get_by_role_and_label(Role::TextInput, "浏览器根目录")
        .set_text_value_accesskit(r"D:\changed");
    harness.run();

    assert_eq!(
        harness.state().state().saved().targets[&TargetId::Firefox].browser_root,
        Some(PathBuf::from(r"D:\changed"))
    );
    assert_eq!(
        harness.state().state().draft(),
        harness.state().state().saved()
    );
    assert!(harness.query_by_label("保存").is_none());
}

#[test]
fn malformed_config_is_visible_and_autosave_is_blocked() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    fs::write(&path, b"{broken").unwrap();
    let store = ConfigStore::new(path);
    let error = store.load().unwrap_err().to_string();
    let state = AppState::new(Settings::default(), store);
    let mut harness = harness_for(BrowserHarborApp::with_startup_error(state, error));

    harness.run();

    harness.get_by_label_contains("配置加载失败");
    assert!(harness.query_by_label("保存").is_none());
    let field = harness.get_by_role_and_label(Role::TextInput, "浏览器根目录");
    field.set_text_value_accesskit(r"D:\must-not-overwrite");
    harness.run();
    assert_eq!(
        fs::read(directory.path().join("BrowserHarbor.json")).unwrap(),
        b"{broken"
    );
}

#[test]
fn malformed_config_rebuild_requires_confirmation_and_preserves_original_and_profile() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    fs::write(&path, b"{broken").unwrap();
    let profile = directory.path().join("Profile");
    fs::create_dir(&profile).unwrap();
    fs::write(profile.join("marker"), b"user-data").unwrap();
    let store = ConfigStore::new(path.clone());
    let error = store.load().unwrap_err().to_string();
    let state = AppState::new(Settings::default(), store);
    let mut harness = harness_for(BrowserHarborApp::with_startup_error(state, error));
    harness.run();
    harness.get_by_label("备份后重建管理器配置").click();
    harness.run();
    assert_eq!(fs::read(&path).unwrap(), b"{broken");
    harness.get_by_label("确认备份并重建").click();
    harness.run();
    assert!(harness.state().startup_error.is_none());
    assert_eq!(ConfigStore::new(path).load().unwrap(), Settings::default());
    assert!(
        fs::read_dir(directory.path())
            .unwrap()
            .flatten()
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("BrowserHarbor.json.backup-")
                    && fs::read(entry.path()).unwrap() == b"{broken"
            })
    );
    assert_eq!(fs::read(profile.join("marker")).unwrap(), b"user-data");
}

#[test]
fn failed_config_rebuild_keeps_error_original_and_backup() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    fs::write(&path, b"{broken").unwrap();
    fs::create_dir(directory.path().join("BrowserHarbor.json.tmp")).unwrap();
    let state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));
    let mut harness = harness_for(BrowserHarborApp::with_startup_error(state, "broken config"));
    harness.run();
    harness.get_by_label("备份后重建管理器配置").click();
    harness.run();
    harness.get_by_label("确认备份并重建").click();
    harness.run();
    assert!(harness.state().startup_error.is_some());
    assert_eq!(fs::read(&path).unwrap(), b"{broken");
    assert_eq!(
        fs::read(directory.path().join("BrowserHarbor.json.backup-1.json")).unwrap(),
        b"{broken"
    );
}

#[test]
fn theme_choice_is_saved_immediately() {
    let mut harness = harness();
    harness.run();

    harness.get_by_label("外观：跟随系统").click();
    harness.run();
    harness.get_by_label("深色").click();
    harness.run();

    assert_eq!(harness.state().state().draft().theme, ThemeMode::Dark);
    assert_eq!(harness.state().state().saved().theme, ThemeMode::Dark);
    harness.get_by_label("外观：深色");
}

#[test]
fn language_switch_localizes_ui_and_persists() {
    let directory = tempdir().unwrap();
    let config_path = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(Settings::default(), ConfigStore::new(config_path.clone()));
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness
        .get_by_role_and_label(Role::Button, "界面语言: 中文")
        .click();
    harness.run();
    harness.get_by_label("English").click();
    harness.run();

    assert_eq!(harness.state().state().saved().language, Language::English);
    harness.get_by_role_and_label(Role::Button, "Browser");
    harness.get_by_role_and_label(Role::ComboBox, "Browser");
    harness.get_by_role_and_label(Role::TextInput, "Browser root");
    harness.get_by_label("Appearance: Follow system");
    assert!(harness.query_by_label("浏览器根目录").is_none());

    let labels = [
        "Browser root",
        "Program directory",
        "User data directory",
        "Cache directory",
    ];
    let label_left = labels.map(|label| {
        harness
            .get_by_role_and_label(Role::Label, label)
            .rect()
            .min
            .x
    });
    let input_left = labels.map(|label| {
        harness
            .get_by_role_and_label(Role::TextInput, label)
            .rect()
            .min
            .x
    });
    assert!(
        label_left
            .iter()
            .all(|left| (left - label_left[0]).abs() < 0.5)
    );
    assert!(
        input_left
            .iter()
            .all(|left| (left - input_left[0]).abs() < 0.5),
        "{input_left:?}"
    );

    let reloaded = ConfigStore::new(config_path).load().unwrap();
    assert_eq!(reloaded.language, Language::English);
    set_language(Language::Chinese);
}

#[test]
fn theme_configuration_keeps_system_default_and_styles_both_appearances() {
    let ctx = eframe::egui::Context::default();
    configure_context(&ctx, ThemeMode::System);

    assert_eq!(
        ctx.options(|options| options.theme_preference),
        eframe::egui::ThemePreference::System
    );
    let style = ctx.style_of(eframe::egui::Theme::Light);
    assert_eq!(
        style.text_styles[&eframe::egui::TextStyle::Body].size,
        BODY_FONT_SIZE
    );
    assert_eq!(style.visuals.selection.bg_fill, LIGHT_PALETTE.accent_soft);
    assert!(!style.visuals.dark_mode);
    assert!(ctx.style_of(eframe::egui::Theme::Dark).visuals.dark_mode);
}

#[test]
fn egui_default_fonts_are_not_embedded() {
    assert!(
        eframe::egui::FontDefinitions::builtin_font_names().is_empty(),
        "default font assets would regress the release size budget"
    );
}

#[test]
fn legacy_mismatched_profile_checks_healthy_without_manual_reselect() {
    let directory = tempdir().unwrap();
    let root = directory.path().join("Chrome");
    let program = root.join("App");
    fs::create_dir_all(&program).unwrap();
    fs::create_dir_all(root.join("Profiles")).unwrap();
    fs::copy(std::env::current_exe().unwrap(), program.join("chrome.exe")).unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        program.join("version.dll"),
    )
    .unwrap();
    fs::write(
        program.join("chrome++.ini"),
        "[general]\r\ndata_dir=%app%\\..\\Profiles\r\ncache_dir=none\r\n",
    )
    .unwrap();

    let config_path = directory.path().join("BrowserHarbor.json");
    let store = ConfigStore::new(config_path.clone());
    let mut value = serde_json::to_value(Settings::default()).unwrap();
    value["schemaVersion"] = serde_json::json!(10);
    value["selectedBrowser"] = serde_json::json!("chrome");
    value["targets"]["chrome"]["browserRoot"] = serde_json::json!(root.to_string_lossy());
    value["targets"]["chrome"]["browserDirectory"] = serde_json::json!(program.to_string_lossy());
    value["targets"]["chrome"]["dataDirectory"] =
        serde_json::json!(root.join("Profiles").to_string_lossy());
    value["targets"]["chrome"]["profileDirectory"] =
        serde_json::json!(root.join("LegacyProfile").to_string_lossy());
    fs::write(&config_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    let loaded = store.load().unwrap();
    let state = AppState::new(loaded, store);
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();

    harness
        .get_by_role_and_label(Role::Button, "检查配置")
        .click();
    harness.run();

    harness.get_by_role_and_label(Role::Label, "检查配置");
    assert!(harness.query_by_label("检查结果：正常").is_some());
}

#[test]
fn global_settings_switch_shows_permission_guidance_when_access_denied() {
    let directory = tempdir().unwrap();
    let tool_root = directory.path().join("Tool");
    fs::create_dir_all(&tool_root).unwrap();
    let user_path = directory
        .path()
        .join("Local/browser-harbor/BrowserHarbor.json");
    let portable_path = tool_root.join("BrowserHarbor.json");
    let temp_file = tool_root.join("BrowserHarbor.json.tmp");
    fs::write(&temp_file, b"read-only-stub").unwrap();
    let mut permissions = fs::metadata(&temp_file).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&temp_file, permissions).unwrap();

    let state = AppState::with_config_paths(
        Settings::default(),
        ConfigStore::new(user_path.clone()),
        tool_root,
        user_path,
        portable_path,
    );
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness.run();
    harness.get_by_label("全局设置").click();
    harness.run();

    harness
        .get_by_role_and_label(Role::RadioButton, "程序目录（便携）")
        .scroll_to_me();
    harness.run();
    harness
        .get_by_role_and_label(Role::RadioButton, "程序目录（便携）")
        .click();
    harness.run();

    harness.get_by_label_contains("当前目录受系统权限保护");
}
#[test]
fn catsxp_identity_observation_keeps_metadata_checks_cancelable() {
    use crate::app::operation::OperationPhase;
    assert!(super::operation_cancelable(
        &OperationPhase::CatsxpIdentified { observation: None }
    ));
    assert!(!OperationPhase::CatsxpIdentified { observation: None }.is_terminal());
    assert!(
        OperationPhase::ChannelMismatch {
            current_version: "156.6.11.1.3".into(),
            current_channel: ReleaseChannel::Beta
        }
        .is_terminal()
    );
}

#[test]
fn self_update_flush_persists_dirty_settings_and_window_position_then_freezes() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));
    let mut app = BrowserHarborApp::new(state);
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    let position = WindowPosition { x: 321, y: 123 };
    app.observed_window_position = Some(position);
    app.pending_window_position = Some(position);
    app.window_position_changed_at = Some(std::time::Instant::now());

    app.flush_for_self_update().unwrap();

    assert!(app.state.is_write_frozen());
    assert_eq!(app.pending_window_position, None);
    assert_eq!(app.window_position_changed_at, None);
    assert_eq!(app.observed_window_position, Some(position));
    assert_eq!(app.state.draft(), app.state.saved());
    assert_eq!(app.state.last_error(), None);
    let persisted = ConfigStore::new(path).load().unwrap();
    assert_eq!(persisted.theme, ThemeMode::Dark);
    assert_eq!(persisted.window_position, Some(position));
    assert_eq!(&persisted, app.state.saved());
}

#[test]
fn frozen_ui_paths_cannot_change_config_window_position_or_save_error() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));
    let mut app = BrowserHarborApp::new(state);
    let position = WindowPosition { x: 50, y: 60 };
    app.observed_window_position = Some(position);
    app.flush_for_self_update().unwrap();
    assert!(app.state.is_write_frozen());

    let persisted_bytes = fs::read(&path).unwrap();
    let persisted = ConfigStore::new(path.clone()).load().unwrap();
    let saved_after_flush = app.state.saved().clone();
    let mut entries_before: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries_before.sort();

    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    assert!(!app.auto_save());
    let context = eframe::egui::Context::default();
    app.track_window_position(&context, Some(WindowPosition { x: 900, y: 700 }));
    assert_eq!(app.observed_window_position, Some(position));
    assert_eq!(app.pending_window_position, None);
    assert_eq!(app.window_position_changed_at, None);

    app.observed_window_position = Some(WindowPosition { x: 901, y: 701 });
    app.flush_window_position();
    eframe::App::on_exit(&mut app);

    let mut changed_config = app.state.draft().targets[&TargetId::Firefox].clone();
    changed_config.browser_root = Some(PathBuf::from(r"D:\must-not-write"));
    assert!(!app.update_target_config(TargetId::Firefox, changed_config));

    assert_eq!(app.state.draft().window_position, Some(position));
    assert_eq!(app.state.saved(), &saved_after_flush);
    assert_eq!(app.state.last_error(), None);
    assert_eq!(app.status_message, None);
    assert_eq!(fs::read(&path).unwrap(), persisted_bytes);
    assert_eq!(ConfigStore::new(path.clone()).load().unwrap(), persisted);
    let mut entries_after: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries_after.sort();
    assert_eq!(entries_after, entries_before);

    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::Config(crate::config::ConfigError::WriteFrozen { .. })
    ));
    assert_eq!(app.state.last_error(), None);
    assert_eq!(fs::read(&path).unwrap(), persisted_bytes);
}

#[test]
fn self_update_flush_failure_from_blocked_temp_keeps_ui_usable_and_unfrozen() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let store = ConfigStore::new(path.clone());
    store.save(&Settings::default()).unwrap();
    let blocked = directory.path().join("BrowserHarbor.json.tmp");
    fs::create_dir(&blocked).unwrap();
    let state = AppState::new(store.load().unwrap(), ConfigStore::new(path.clone()));
    let mut app = BrowserHarborApp::new(state);
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    let position = WindowPosition { x: 10, y: 20 };
    app.observed_window_position = Some(position);

    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::Config(crate::config::ConfigError::Write { .. })
    ));
    assert!(!app.state.is_write_frozen());
    assert_eq!(
        ConfigStore::new(path.clone()).load().unwrap().theme,
        ThemeMode::System
    );
    assert!(app.state.last_error().is_some());

    fs::remove_dir(&blocked).unwrap();
    assert!(app.auto_save());
    let persisted = ConfigStore::new(path).load().unwrap();
    assert_eq!(persisted.theme, ThemeMode::Dark);
    assert_eq!(persisted.window_position, Some(position));
    assert!(!app.state.is_write_frozen());

    app.flush_for_self_update().unwrap();
    assert!(app.state.is_write_frozen());
}

#[test]
fn self_update_flush_failure_from_invalid_draft_keeps_ui_usable_and_unfrozen() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));
    let mut app = BrowserHarborApp::new(state);
    let invalid = PathBuf::from(r"..\outside");
    app.state.update_draft(|settings| {
        settings.theme = ThemeMode::Dark;
        let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
        config.browser_root = Some(invalid.clone());
        config.browser_directory = None;
        config.data_directory = None;
        config.profile_directory = None;
        config.cache_directory = None;
    });
    let position = WindowPosition { x: 33, y: 44 };
    app.observed_window_position = Some(position);

    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::Config(crate::config::ConfigError::InvalidPath { path })
            if path == invalid
    ));
    assert!(!app.state.is_write_frozen());
    assert!(!path.exists());

    app.state.update_draft(|settings| {
        let root = directory.path().join("Firefox");
        let config = settings.targets.get_mut(&TargetId::Firefox).unwrap();
        config.browser_root = Some(root);
        config.derive_paths_from_root(TargetId::Firefox);
    });
    assert!(app.auto_save());
    let persisted = ConfigStore::new(path).load().unwrap();
    assert_eq!(persisted.theme, ThemeMode::Dark);
    assert_eq!(persisted.window_position, Some(position));
    assert!(!app.state.is_write_frozen());
}

#[test]
fn self_update_flush_rejects_active_operation_channel_observation_and_rebuilding() {
    use crate::domain::release::InstalledChannelIdentity;
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let config_path = directory.path().join("BrowserHarbor.json");
    let position = WindowPosition { x: 9, y: 10 };

    let (_sender, receiver) = std::sync::mpsc::channel();
    let mut app = app_with_operation_receiver(&directory, receiver);
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    app.observed_window_position = Some(position);
    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::ActiveOperation
    ));
    assert!(!app.state.is_write_frozen());
    assert!(!config_path.exists());
    assert_eq!(app.state.draft().window_position, None);
    assert_eq!(app.observed_window_position, Some(position));

    let state = AppState::new(Settings::default(), ConfigStore::new(config_path.clone()));
    let mut app = BrowserHarborApp::new(state);
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    app.observed_window_position = Some(position);
    let (_sender, receiver) = std::sync::mpsc::channel();
    app.channel_receiver = Some((
        TargetId::Firefox,
        directory.path().join("Firefox/App"),
        InstalledChannelIdentity {
            target: TargetId::Firefox,
            version: "159.0".to_owned(),
            channel: ReleaseChannel::Stable,
            executable_sha256: "00".repeat(32),
            core_sha256: "11".repeat(32),
        },
        receiver,
    ));
    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::ChannelObservation
    ));
    assert!(!app.state.is_write_frozen());
    assert!(!config_path.exists());
    assert_eq!(app.state.draft().window_position, None);

    let state = AppState::new(Settings::default(), ConfigStore::new(config_path.clone()));
    let mut app = BrowserHarborApp::new(state);
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    app.observed_window_position = Some(position);
    app.rebuilding_config = true;
    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::RebuildingConfig
    ));
    assert!(!app.state.is_write_frozen());
    assert!(!config_path.exists());
    assert_eq!(app.state.draft().window_position, None);
}

#[test]
fn self_update_flush_rejects_startup_error_and_pending_configuration_repair() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let config_path = directory.path().join("BrowserHarbor.json");
    let position = WindowPosition { x: 11, y: 12 };

    let state = AppState::new(Settings::default(), ConfigStore::new(config_path.clone()));
    let mut app = BrowserHarborApp::with_startup_error(state, "broken config");
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    app.observed_window_position = Some(position);
    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(error, super::SelfUpdateFlushError::StartupError));
    assert!(!app.state.is_write_frozen());
    assert!(!config_path.exists());
    assert_eq!(app.state.draft().window_position, None);

    let state = AppState::new(Settings::default(), ConfigStore::new(config_path.clone()));
    let mut app = BrowserHarborApp::new(state);
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    app.observed_window_position = Some(position);
    app.health_dialog = Some(super::HealthDialog {
        target: TargetId::Firefox,
        report: crate::services::health::HealthReport {
            state: crate::services::health::HealthState::Healthy,
            items: Vec::new(),
        },
        pending_relocation: None,
        relocation_warning: None,
        confirming_repair: true,
    });
    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::PendingConfigurationRepair
    ));
    assert!(!app.state.is_write_frozen());
    assert!(!config_path.exists());
    assert_eq!(app.state.draft().window_position, None);

    let state = AppState::new(Settings::default(), ConfigStore::new(config_path.clone()));
    let mut app = BrowserHarborApp::new(state);
    app.state
        .update_draft(|settings| settings.theme = ThemeMode::Dark);
    app.observed_window_position = Some(position);
    app.health_dialog = Some(super::HealthDialog {
        target: TargetId::Firefox,
        report: crate::services::health::HealthReport {
            state: crate::services::health::HealthState::Healthy,
            items: Vec::new(),
        },
        pending_relocation: Some(crate::domain::settings::TargetConfig::for_target(
            TargetId::Firefox,
        )),
        relocation_warning: None,
        confirming_repair: false,
    });
    let error = app.flush_for_self_update().unwrap_err();
    assert!(matches!(
        error,
        super::SelfUpdateFlushError::PendingConfigurationRepair
    ));
    assert!(!app.state.is_write_frozen());
    assert!(!config_path.exists());
    assert_eq!(app.state.draft().window_position, None);
}

#[test]
fn frozen_ui_disables_forms_and_persisting_controls_and_shows_pending_message() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let state = AppState::new(Settings::default(), ConfigStore::new(path.clone()));
    let mut harness = harness_for(BrowserHarborApp::new(state));
    harness
        .state_mut()
        .state
        .update_draft(|settings| settings.window_position = Some(WindowPosition { x: 4, y: 5 }));
    harness.state_mut().flush_for_self_update().unwrap();
    assert!(harness.state().state().is_write_frozen());
    let persisted_bytes = fs::read(&path).unwrap();

    harness.run();

    harness.get_by_label("自动保存已暂停");
    harness.get_by_label_contains("写入已暂停");
    for (role, label) in [
        (Role::TextInput, "浏览器根目录"),
        (Role::Button, "检查更新"),
        (Role::Button, "下载并安装"),
        (Role::Button, "界面语言: 中文"),
        (Role::Button, "外观：跟随系统"),
    ] {
        assert!(
            harness
                .get_by_role_and_label(role, label)
                .accesskit_node()
                .is_disabled(),
            "{label} must be disabled when configuration writes are frozen"
        );
    }

    harness
        .get_by_role_and_label(Role::TextInput, "浏览器根目录")
        .set_text_value_accesskit(r"D:\must-not-write");
    harness.run();

    assert_eq!(fs::read(&path).unwrap(), persisted_bytes);
    assert_eq!(
        harness.state().state().draft().window_position,
        Some(WindowPosition { x: 4, y: 5 })
    );
    assert_eq!(harness.state().state().last_error(), None);
}

#[test]
fn trial_frozen_ui_on_exit_does_not_persist_window_position_until_verified() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let path = directory.path().join("BrowserHarbor.json");
    let initial = WindowPosition { x: 10, y: 20 };
    let state = AppState::for_update_trial(
        Settings {
            window_position: Some(initial),
            ..Settings::default()
        },
        ConfigStore::new(path.clone()),
        directory.path().to_path_buf(),
        path.clone(),
        directory.path().join("portable/BrowserHarbor.json"),
    );
    let mut app = BrowserHarborApp::new(state);
    assert!(app.state.is_write_frozen());
    app.observed_window_position = Some(WindowPosition { x: 500, y: 400 });
    eframe::App::on_exit(&mut app);

    assert!(!path.exists());
    assert_eq!(app.state.draft().window_position, Some(initial));
    assert_eq!(app.state.last_error(), None);

    let proof = crate::infra::windows::app_update::TrialCommitVerified::fixture_for_app_state();
    app.state.unlock_for_verified_update(&proof);
    eframe::App::on_exit(&mut app);
    assert!(path.exists());
    assert_eq!(
        ConfigStore::new(path).load().unwrap().window_position,
        Some(WindowPosition { x: 500, y: 400 })
    );
}

#[test]
fn catsxp_downgrade_does_not_claim_an_equal_base_version() {
    let mut harness = harness();
    harness.state_mut().state.select(TargetId::Catsxp);
    harness.state_mut().same_version_prompt = Some(super::SameVersionPrompt {
        current_version: "156.6.12.1".into(),
        channel_change_confirmed: false,
        upstream: UpstreamCheck::fresh("156.6.11.1.3".into(), ReleaseChannel::Beta, CpuBuild::X64),
    });
    harness.run();
    harness.get_by_label("确认降级浏览器");
    assert!(harness.query_by_label("当前 EXE 的基础版本相同，但无法确认渠道或 Beta 修订。继续将安装当前选择的渠道和修订。").is_none());
}

use super::self_update::{
    SignedUpdatePhase,
    test_support::{FakeBackend, FakeFailure},
};
use crate::infra::windows::app_update::{OccupancyState, fixture_startup_occupancy};
use std::sync::atomic::Ordering;

fn install_fake_signed_update(
    app: &mut BrowserHarborApp,
    update_root: &std::path::Path,
    backend: &FakeBackend,
) {
    let occupancy = fixture_startup_occupancy(update_root).expect("synthetic startup occupancy");
    app.startup_occupancy = Some(occupancy);
    app.self_update
        .set_test_capability(Some(backend.capability()));
}

fn signed_update_harness(
    directory: &tempfile::TempDir,
    update_root: &tempfile::TempDir,
    settings: Settings,
    backend: &FakeBackend,
) -> Harness<'static, BrowserHarborApp> {
    let state = AppState::new(
        settings,
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut app = BrowserHarborApp::new(state);
    install_fake_signed_update(&mut app, update_root.path(), backend);
    harness_for(app)
}

fn pump_until(
    harness: &mut Harness<'static, BrowserHarborApp>,
    mut condition: impl FnMut(&BrowserHarborApp) -> bool,
) -> bool {
    for _ in 0..800 {
        if condition(harness.state()) {
            return true;
        }
        harness.step();
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    harness.step();
    condition(harness.state())
}

fn signed_update_available(harness: &mut Harness<'static, BrowserHarborApp>) {
    assert!(harness.state_mut().start_signed_update_check());
    assert!(
        pump_until(harness, |app| app.self_update.phase()
            == SignedUpdatePhase::Available),
        "signed check did not publish the candidate"
    );
}

fn open_version_menu(harness: &mut Harness<'static, BrowserHarborApp>) {
    // Let a transient dialog/footer layout from the previous interaction settle before
    // clicking the fixed footer version button.
    harness.step();
    harness.step();
    let label = format!("ver {}", env!("CARGO_PKG_VERSION"));
    harness.get_by_role_and_label(Role::Button, &label).click();
    harness.run();
}

fn open_signed_update_confirmation(harness: &mut Harness<'static, BrowserHarborApp>) {
    open_version_menu(harness);
    harness
        .get_by_role_and_label(Role::Button, "更新并重启")
        .click();
    harness.run();
}

fn confirm_signed_update_dialog(harness: &mut Harness<'static, BrowserHarborApp>) {
    harness
        .get_by_role_and_label(Role::Button, "确认更新并重启")
        .click();
    harness.step();
}

fn requests_close(harness: &Harness<'static, BrowserHarborApp>) -> bool {
    harness.output().viewport_output[&eframe::egui::ViewportId::ROOT]
        .commands
        .contains(&eframe::egui::ViewportCommand::Close)
}

fn staging_directories(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with(".browser-harbor-update-")
            })
        })
        .collect()
}

fn assert_manual_release_links(harness: &mut Harness<'static, BrowserHarborApp>) {
    harness.get_by_role_and_label(Role::Link, "GitHub 发布页");
    harness.get_by_role_and_label(Role::Link, "Gitee 发布页");
}

fn assert_no_signed_action(harness: &mut Harness<'static, BrowserHarborApp>) {
    open_version_menu(harness);
    assert!(
        harness
            .query_by_role_and_label(Role::Button, "更新并重启")
            .is_none(),
        "no signed update action may be offered"
    );
    assert_manual_release_links(harness);
}

#[test]
fn signed_update_action_absent_without_keys_and_manual_links_remain() {
    let mut harness = harness();
    harness.state_mut().available_app_update = Some(super::LatestAppRelease {
        version: "99.0.0".to_owned(),
    });
    harness.run();
    assert_eq!(
        harness.state().self_update.phase(),
        SignedUpdatePhase::Unavailable
    );
    assert!(!harness.state_mut().start_signed_update_check());

    let label = format!("ver {} ↑", env!("CARGO_PKG_VERSION"));
    harness.get_by_role_and_label(Role::Button, &label).click();
    harness.run();
    assert!(
        harness
            .query_by_role_and_label(Role::Button, "更新并重启")
            .is_none()
    );
    assert_manual_release_links(&mut harness);
}

#[test]
fn signed_update_action_absent_without_valid_candidate() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12").check_none();
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.state_mut().available_app_update = Some(super::LatestAppRelease {
        version: "99.0.0".to_owned(),
    });
    harness.run();
    assert!(harness.state_mut().start_signed_update_check());
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::NoCandidate));
    assert_eq!(counts.check.load(Ordering::SeqCst), 1);
    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 0);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 0);

    let label = format!("ver {} ↑", env!("CARGO_PKG_VERSION"));
    harness.get_by_role_and_label(Role::Button, &label).click();
    harness.run();
    assert!(
        harness
            .query_by_role_and_label(Role::Button, "更新并重启")
            .is_none()
    );
    assert_manual_release_links(&mut harness);
}

#[test]
fn signed_update_requires_confirmation_before_layout_or_download() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12").with_candidate("v0.9.13");
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);
    assert_eq!(counts.check.load(Ordering::SeqCst), 1);

    open_version_menu(&mut harness);
    let item = harness.get_by_role_and_label(Role::Button, "更新并重启");
    assert!(!item.accesskit_node().is_disabled());
    item.click();
    harness.run();

    harness.get_by_label("更新 Browser Harbor");
    harness.get_by_label("v0.9.12 → v0.9.13");
    harness.get_by_label_contains("保存当前配置后重启 Browser Harbor");
    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 0);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 0);
    assert_eq!(counts.refresh.load(Ordering::SeqCst), 0);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 0);
    assert!(
        staging_directories(update_root.path()).is_empty(),
        "confirmation must not create the staging directory or download"
    );

    harness.get_by_role_and_label(Role::Button, "取消").click();
    harness.run();
    assert_eq!(
        harness.state().self_update.phase(),
        SignedUpdatePhase::Available
    );
    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 0);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 0);
    assert!(harness.query_by_label("更新 Browser Harbor").is_none());
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("已取消 Browser Harbor 更新")
    );
}

#[test]
fn active_browser_operation_blocks_signed_update_start() {
    use std::sync::mpsc;

    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12").with_candidate("v0.9.13");
    let counts = backend.counts();
    let (_sender, receiver) = mpsc::channel();
    let mut app = app_with_operation_receiver(&directory, receiver);
    install_fake_signed_update(&mut app, update_root.path(), &backend);
    let mut harness = harness_for(app);
    signed_update_available(&mut harness);
    assert!(harness.state().operation.is_some());

    open_version_menu(&mut harness);
    let item = harness.get_by_role_and_label(Role::Button, "更新并重启");
    assert!(item.accesskit_node().is_disabled());
    harness.state_mut().request_signed_app_update();
    assert_eq!(
        harness.state().self_update.phase(),
        SignedUpdatePhase::Available
    );
    assert!(
        harness
            .state()
            .self_update
            .confirmation_candidate()
            .is_none()
    );
    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 0);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 0);
}

#[test]
fn signed_update_download_can_be_cancelled_without_accepting_partial_exe() {
    use crate::app::operation::OperationMode;

    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12")
        .with_candidate("v0.9.13")
        .prepare_wait_cancel();
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);

    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::Preparing));
    assert!(pump_until(&mut harness, |_| counts
        .prepare
        .load(Ordering::SeqCst)
        == 1));

    harness.step();
    harness.step();
    harness.get_by_label_contains("正在下载并校验 Browser Harbor 更新");
    assert!(
        harness
            .get_by_role_and_label(Role::TextInput, "浏览器根目录")
            .accesskit_node()
            .is_disabled()
    );
    harness
        .state_mut()
        .start_operation(OperationMode::Check, false);
    assert!(
        harness.state().operation.is_none(),
        "browser operations must be mutually exclusive with self-update"
    );
    let cancel = harness.get_by_role_and_label(Role::Button, "取消更新");
    assert!(!cancel.accesskit_node().is_disabled());
    cancel.click();
    harness.step();
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::Failed));
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 1);
    assert_eq!(counts.refresh.load(Ordering::SeqCst), 0);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 0);
    assert_eq!(counts.authorize.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Shared)
    );
    assert!(!harness.state().state().is_write_frozen());
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("已取消 Browser Harbor 更新")
    );
    assert!(!requests_close(&harness));
    assert!(
        !harness
            .get_by_role_and_label(Role::TextInput, "浏览器根目录")
            .accesskit_node()
            .is_disabled(),
        "old UI must be usable after cancel"
    );
    assert!(!harness.state().self_update.handoff_retained());
    assert_no_signed_action(&mut harness);

    let staging = staging_directories(update_root.path());
    assert!(
        staging
            .iter()
            .all(|path| !path.join("BrowserHarbor-0.9.13-x64.exe").exists()),
        "a cancelled download must not leave an accepted candidate executable"
    );
}

#[test]
fn signed_update_prepare_failure_keeps_old_ui_and_occupancy() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12")
        .with_candidate("v0.9.13")
        .prepare_fail(FakeFailure::AuthorizationChanged);
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);
    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::Failed));

    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 1);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 1);
    assert_eq!(counts.refresh.load(Ordering::SeqCst), 0);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 0);
    assert_eq!(counts.authorize.load(Ordering::SeqCst), 0);
    assert_eq!(counts.abort.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Shared)
    );
    assert!(!harness.state().state().is_write_frozen());
    assert!(!requests_close(&harness));
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("更新失败：授权或校验未通过，请稍后重试或手动下载")
    );
    assert!(
        !harness
            .get_by_role_and_label(Role::TextInput, "浏览器根目录")
            .accesskit_node()
            .is_disabled()
    );
    assert_no_signed_action(&mut harness);
}

#[test]
fn signed_update_refresh_failure_keeps_old_ui_and_occupancy() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12")
        .with_candidate("v0.9.13")
        .refresh_fail(FakeFailure::AuthorizationUnavailable);
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);
    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::Failed));

    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 1);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 1);
    assert_eq!(counts.refresh.load(Ordering::SeqCst), 1);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 0);
    assert_eq!(counts.authorize.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Shared)
    );
    assert!(!harness.state().state().is_write_frozen());
    assert!(!requests_close(&harness));
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("更新失败：授权已变化或不可用，请重新检查更新")
    );
    assert_no_signed_action(&mut harness);
}

#[test]
fn signed_update_layout_failure_keeps_old_ui_and_occupancy() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12")
        .with_candidate("v0.9.13")
        .layout_fail();
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);
    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::Failed));

    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 1);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 0);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Shared)
    );
    assert!(!harness.state().state().is_write_frozen());
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("无法准备更新：程序所在位置不支持自动更新，请使用手动下载")
    );
    assert_no_signed_action(&mut harness);
}

#[test]
fn signed_update_handoff_failure_retains_occupancy_and_old_ui() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12")
        .with_candidate("v0.9.13")
        .handoff_fail(FakeFailure::GateBusy);
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);
    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::Failed));

    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 1);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 1);
    assert_eq!(counts.refresh.load(Ordering::SeqCst), 1);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 1);
    assert_eq!(counts.authorize.load(Ordering::SeqCst), 0);
    assert_eq!(counts.abort.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Shared)
    );
    assert!(!harness.state().state().is_write_frozen());
    assert!(!requests_close(&harness));
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("无法启动更新程序：另一实例正在使用 Browser Harbor，请稍后重试")
    );
    assert!(!harness.state().self_update.handoff_retained());
    assert!(
        !harness
            .get_by_role_and_label(Role::TextInput, "浏览器根目录")
            .accesskit_node()
            .is_disabled()
    );
    assert_no_signed_action(&mut harness);
}

#[test]
fn signed_update_accepted_handoff_flushes_freezes_authorizes_and_requests_close() {
    use crate::domain::settings::WindowPosition;

    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12").with_candidate("v0.9.13");
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    let position = WindowPosition { x: 111, y: 222 };
    harness.state_mut().state.update_draft(|settings| {
        settings.theme = ThemeMode::Dark;
    });
    harness.state_mut().observed_window_position = Some(position);
    signed_update_available(&mut harness);

    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(
        pump_until(&mut harness, |app| app.state().is_write_frozen()
            && counts.authorize.load(Ordering::SeqCst) == 1),
        "accepted handoff must flush, freeze and authorize old exit"
    );
    assert_eq!(counts.create_layout.load(Ordering::SeqCst), 1);
    assert_eq!(counts.prepare.load(Ordering::SeqCst), 1);
    assert_eq!(counts.refresh.load(Ordering::SeqCst), 1);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 1);
    assert_eq!(counts.abort.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Released)
    );
    assert!(harness.state().self_update.handoff_retained());
    assert!(requests_close(&harness));
    assert!(harness.state().app_update_receiver.is_none());

    let config_path = directory.path().join("BrowserHarbor.json");
    let persisted = ConfigStore::new(config_path.clone()).load().unwrap();
    assert_eq!(persisted.theme, ThemeMode::Dark);
    assert_eq!(persisted.window_position, Some(position));

    let frozen_bytes = fs::read(&config_path).unwrap();
    harness.state_mut().observed_window_position = Some(WindowPosition { x: 555, y: 444 });
    let frozen_draft_position = harness.state().state().draft().window_position;
    eframe::App::on_exit(harness.state_mut());
    assert_eq!(
        fs::read(&config_path).unwrap(),
        frozen_bytes,
        "frozen on_exit must not write window position or config"
    );
    assert_eq!(
        harness.state().state().draft().window_position,
        frozen_draft_position
    );
    assert_eq!(harness.state().state().last_error(), None);
}

#[test]
fn signed_update_flush_failure_aborts_without_closing_and_stays_unfrozen() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let config_path = directory.path().join("BrowserHarbor.json");
    let store = ConfigStore::new(config_path.clone());
    store.save(&Settings::default()).unwrap();
    let blocked = directory.path().join("BrowserHarbor.json.tmp");
    fs::create_dir(&blocked).unwrap();
    let settings = store.load().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12").with_candidate("v0.9.13");
    let counts = backend.counts();
    let mut harness = signed_update_harness(&directory, &update_root, settings, &backend);
    harness.run();
    harness.state_mut().state.update_draft(|settings| {
        settings.theme = ThemeMode::Dark;
    });
    signed_update_available(&mut harness);

    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(
        pump_until(&mut harness, |_| counts.abort.load(Ordering::SeqCst) == 1),
        "flush failure must abort the accepted handoff"
    );
    assert_eq!(counts.authorize.load(Ordering::SeqCst), 0);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 1);
    assert!(!harness.state().state().is_write_frozen());
    assert!(!requests_close(&harness));
    assert!(harness.state().self_update.handoff_retained());
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Released)
    );
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("无法保存当前配置，更新已取消")
    );
    assert!(
        !harness
            .get_by_role_and_label(Role::TextInput, "浏览器根目录")
            .accesskit_node()
            .is_disabled(),
        "old UI must remain usable after flush failure"
    );
    assert!(ConfigStore::new(config_path.clone()).load().unwrap().theme == ThemeMode::System);
}

#[test]
fn unsupported_update_location_keeps_normal_app_running_without_signed_action() {
    let directory = tempdir().unwrap();
    let state = AppState::new(
        Settings::default(),
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut harness = harness_for(BrowserHarborApp::with_startup_occupancy(state, None));
    harness.run();
    assert_eq!(
        harness.state().self_update.phase(),
        SignedUpdatePhase::Unavailable
    );
    assert!(!harness.state_mut().start_signed_update_check());
    assert!(
        !harness
            .get_by_role_and_label(Role::Button, "检查更新")
            .accesskit_node()
            .is_disabled()
    );
    assert_no_signed_action(&mut harness);

    // Even if a startup occupancy exists, a missing capability (no keys or unsupported
    // location) disables only signed updates while the normal window remains usable.
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12").with_candidate("v0.9.13");
    let state = AppState::new(
        Settings::default(),
        ConfigStore::new(directory.path().join("BrowserHarbor.json")),
    );
    let mut app = BrowserHarborApp::new(state);
    app.startup_occupancy = Some(fixture_startup_occupancy(update_root.path()).unwrap());
    app.self_update.set_test_capability(None);
    let mut harness = harness_for(app);
    harness.run();
    assert_eq!(
        harness.state().self_update.phase(),
        SignedUpdatePhase::Unavailable
    );
    assert!(!harness.state_mut().start_signed_update_check());
    assert_no_signed_action(&mut harness);
    let _ = backend;
}

#[test]
fn signed_update_worker_panic_after_gate_release_closes_old_window() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12")
        .with_candidate("v0.9.13")
        .panic_after_gate_release();
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);
    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(pump_until(&mut harness, |app| {
        app.self_update.phase() == SignedUpdatePhase::Failed
    }));
    assert!(requests_close(&harness));

    assert_eq!(counts.handoff.load(Ordering::SeqCst), 1);
    assert_eq!(counts.authorize.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .state()
            .startup_occupancy
            .as_ref()
            .map(|occupancy| occupancy.state()),
        Some(OccupancyState::Released)
    );
    assert!(!harness.state().state().is_write_frozen());
    assert!(!harness.state().self_update.handoff_retained());
    assert!(!harness.state().signed_update_can_start());
}

#[test]
fn signed_update_worker_panic_recovers_occupancy_and_gate() {
    let directory = tempdir().unwrap();
    let update_root = tempdir().unwrap();
    let backend = FakeBackend::new(update_root.path(), "v0.9.12")
        .with_candidate("v0.9.13")
        .panic_in_prepare();
    let counts = backend.counts();
    let mut harness =
        signed_update_harness(&directory, &update_root, Settings::default(), &backend);
    harness.run();
    signed_update_available(&mut harness);
    open_signed_update_confirmation(&mut harness);
    confirm_signed_update_dialog(&mut harness);
    assert!(pump_until(&mut harness, |app| app.self_update.phase()
        == SignedUpdatePhase::Failed));

    assert_eq!(counts.prepare.load(Ordering::SeqCst), 1);
    assert_eq!(counts.refresh.load(Ordering::SeqCst), 0);
    assert_eq!(counts.handoff.load(Ordering::SeqCst), 0);
    assert_eq!(counts.authorize.load(Ordering::SeqCst), 0);
    let occupancy = harness
        .state()
        .startup_occupancy
        .as_ref()
        .expect("worker panic must restore the startup occupancy from its shared slot");
    assert_eq!(occupancy.state(), OccupancyState::Shared);
    assert!(
        occupancy.fixture_gate_held(),
        "restored occupancy must still hold the startup gate"
    );
    assert!(!harness.state().state().is_write_frozen());
    assert!(!requests_close(&harness));
    assert_eq!(
        harness.state().status_message.as_deref(),
        Some("更新失败，请稍后重试或手动下载")
    );
    assert!(!harness.state().self_update.handoff_retained());
    assert!(
        !harness
            .get_by_role_and_label(Role::TextInput, "浏览器根目录")
            .accesskit_node()
            .is_disabled()
    );
    assert_no_signed_action(&mut harness);
}
