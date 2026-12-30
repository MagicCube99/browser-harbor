//! Fixture-only launch and child harness. The same parent test binary is copied into a
//! disposable directory and launched with an exact test filter; no application image or
//! installed instance participant is used.

use std::{fs, path::PathBuf, time::Duration};

use crate::{
    config::ConfigError,
    domain::{settings::WindowPosition, target::TargetId},
    infra::{storage, windows::single_instance::SingleInstance},
};

use super::{
    image::{self, Directory},
    preflight::{
        ChildEnd, FIXTURE_LOCATORS, Frame, ParentEnd, PinnedImage, PreflightError, Report, Role,
    },
};

const IMAGE_NAME: &str = "preflight 测试.exe";
const TRANSACTION: [u8; 16] = [7; 16];
const LIMIT: Duration = Duration::from_secs(8);

struct Fixture {
    directory: Directory,
    root: tempfile::TempDir,
}

fn long_temp_base(base: std::path::PathBuf) -> std::path::PathBuf {
    let canonical = std::fs::canonicalize(&base).unwrap_or(base);
    let text = canonical.to_string_lossy();
    std::path::PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("harbor preflight ")
            .tempdir_in(long_temp_base(std::env::temp_dir()))
            .unwrap();
        fs::copy(
            std::env::current_exe().unwrap(),
            root.path().join(IMAGE_NAME),
        )
        .unwrap();
        fs::create_dir(root.path().join("Profiles")).unwrap();
        fs::write(root.path().join("Profiles/sentinel"), b"profile unchanged").unwrap();
        fs::create_dir(root.path().join("local")).unwrap();
        let directory = Directory::open(root.path()).unwrap();
        Self { directory, root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn mutex(&self) -> String {
        format!(
            r"Local\BHPreflightTest-{}",
            self.root.path().file_name().unwrap().to_string_lossy()
        )
    }

    fn launch(&self, child_test: &str, channel: bool) -> ParentEnd {
        let path = self.path(IMAGE_NAME);
        let expected = image::identify(
            &mut image::open(
                &path,
                windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ,
                false,
            )
            .unwrap(),
            &path,
        )
        .unwrap();
        let pin = PinnedImage::open(&self.directory, IMAGE_NAME, expected).unwrap();
        ParentEnd::launch_fixture(pin, TRANSACTION, child_test, channel).unwrap()
    }

    fn assert_intact(&self, legacy: Option<&[u8]>) {
        if let Some(bytes) = legacy {
            assert_eq!(fs::read(self.path("manager.json")).unwrap(), bytes);
        }
        assert_eq!(
            fs::read(self.path("Profiles/sentinel")).unwrap(),
            b"profile unchanged"
        );
        let mut names: Vec<_> = fs::read_dir(self.root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        let mut expected: Vec<String> = ["local", "Profiles", IMAGE_NAME]
            .map(str::to_owned)
            .to_vec();
        if legacy.is_some() {
            expected.push("manager.json".to_owned());
        }
        expected.sort();
        assert_eq!(
            names,
            expected
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(fs::read_dir(self.path("local")).unwrap().count(), 0);
    }
}

fn child_endpoint() -> Result<ChildEnd, PreflightError> {
    ChildEnd::import_fixture(std::env::var_os(FIXTURE_LOCATORS).as_deref())
}

fn fixture_storage() -> storage::AppStorage {
    let executable = std::env::current_exe().unwrap();
    let local = executable.parent().unwrap().join("local");
    storage::resolve(&executable, Some(local.as_os_str()))
}

fn fixture_mutex() -> String {
    let executable = std::env::current_exe().unwrap();
    format!(
        r"Local\BHPreflightTest-{}",
        executable
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
    )
}

#[test]
fn child_config_legacy() {
    if std::env::var_os(FIXTURE_LOCATORS).is_none() {
        return;
    }
    let session = child_endpoint()
        .unwrap()
        .admit(Role::Trial, TRANSACTION)
        .unwrap();
    let loaded = session
        .run_config_preflight(&fixture_storage(), &fixture_mutex(), LIMIT)
        .unwrap()
        .expect("occupied");
    assert!(matches!(
        loaded,
        Ok(settings)
            if settings.selected_browser == TargetId::Vivaldi
                && settings.schema_version == 13
                && settings.window_position == Some(WindowPosition { x: 180, y: 120 })
    ));
}

#[test]
fn child_config_malformed() {
    if std::env::var_os(FIXTURE_LOCATORS).is_none() {
        return;
    }
    let session = child_endpoint()
        .unwrap()
        .admit(Role::Trial, TRANSACTION)
        .unwrap();
    let loaded = session
        .run_config_preflight(&fixture_storage(), &fixture_mutex(), LIMIT)
        .unwrap()
        .expect("occupied");
    assert!(matches!(loaded, Err(ConfigError::InvalidJson { .. })));
}

#[test]
fn child_config_busy() {
    if std::env::var_os(FIXTURE_LOCATORS).is_none() {
        return;
    }
    let session = child_endpoint()
        .unwrap()
        .admit(Role::Trial, TRANSACTION)
        .unwrap();
    assert!(
        session
            .run_config_preflight(&fixture_storage(), &fixture_mutex(), LIMIT)
            .unwrap()
            .is_none()
    );
}

#[test]
fn child_wrong_role() {
    if std::env::var_os(FIXTURE_LOCATORS).is_none() {
        return;
    }
    child_endpoint()
        .unwrap()
        .fixture_reply(
            TRANSACTION,
            |frame| Frame {
                role: Role::Helper,
                ..frame
            },
            LIMIT,
        )
        .unwrap();
}

#[test]
fn child_wrong_transaction() {
    if std::env::var_os(FIXTURE_LOCATORS).is_none() {
        return;
    }
    child_endpoint()
        .unwrap()
        .fixture_reply(
            TRANSACTION,
            |frame| Frame {
                transaction: [8; 16],
                ..frame
            },
            LIMIT,
        )
        .unwrap();
}

#[test]
fn child_without_reply() {
    if std::env::var_os(FIXTURE_LOCATORS).is_none() {
        return;
    }
    drop(child_endpoint().unwrap());
}

#[test]
fn child_timeout() {
    if std::env::var_os(FIXTURE_LOCATORS).is_none() {
        return;
    }
    let session = child_endpoint()
        .unwrap()
        .admit(Role::Trial, TRANSACTION)
        .unwrap();
    std::thread::sleep(Duration::from_millis(600));
    let loaded = session
        .run_config_preflight(&fixture_storage(), &fixture_mutex(), LIMIT)
        .unwrap()
        .expect("occupied");
    assert!(matches!(
        loaded,
        Ok(settings) if settings.selected_browser == TargetId::Firefox
    ));
}

#[test]
fn child_without_transport() {
    assert!(matches!(
        child_endpoint(),
        Err(PreflightError::MissingTransport)
    ));
}

#[test]
fn real_trial_reads_legacy_and_rejects_malformed_config_and_busy_scope() {
    let fixture = Fixture::new();
    let legacy =
        br#"{"schemaVersion":5,"selectedBrowser":"vivaldi","windowPosition":{"x":180,"y":120}}"#;
    fs::write(fixture.path("manager.json"), legacy).unwrap();
    let mut parent = fixture.launch("child_config_legacy", true);
    assert_eq!(parent.report(LIMIT).unwrap(), Report::ConfigReadable);
    assert_eq!(parent.reap(LIMIT).unwrap(), Some(0));
    fixture.assert_intact(Some(legacy));

    let guard = SingleInstance::acquire(&fixture.mutex()).unwrap().unwrap();
    let mut parent = fixture.launch("child_config_busy", true);
    assert_eq!(parent.report(LIMIT).unwrap(), Report::InstanceOccupied);
    assert_eq!(parent.reap(LIMIT).unwrap(), Some(0));
    drop(guard);
    fixture.assert_intact(Some(legacy));

    let malformed = b"not JSON";
    fs::write(fixture.path("manager.json"), malformed).unwrap();
    let mut parent = fixture.launch("child_config_malformed", true);
    assert_eq!(parent.report(LIMIT).unwrap(), Report::ConfigRejected);
    assert_eq!(parent.reap(LIMIT).unwrap(), Some(0));
    fixture.assert_intact(Some(malformed));
}

#[test]
fn real_peer_checks_role_transaction_exit_deadline_and_missing_transport() {
    let fixture = Fixture::new();
    fixture.assert_intact(None);

    for child in ["child_wrong_role", "child_wrong_transaction"] {
        let mut parent = fixture.launch(child, true);
        assert!(matches!(
            parent.report(LIMIT),
            Err(PreflightError::InvalidFrame)
        ));
        assert_eq!(parent.reap(LIMIT).unwrap(), Some(0));
    }
    for (child, channel) in [
        ("child_without_reply", true),
        ("child_without_transport", false),
    ] {
        let mut parent = fixture.launch(child, channel);
        assert!(matches!(
            parent.report(LIMIT),
            Err(PreflightError::PeerExited)
        ));
        assert_eq!(parent.reap(LIMIT).unwrap(), Some(0));
    }
    let mut parent = fixture.launch("child_timeout", true);
    assert!(matches!(
        parent.report(Duration::ZERO),
        Err(PreflightError::Timeout)
    ));
    assert!(matches!(parent.report(LIMIT), Err(PreflightError::Closed)));
    assert_eq!(parent.reap(LIMIT).unwrap(), Some(0));
    fixture.assert_intact(None);
}
