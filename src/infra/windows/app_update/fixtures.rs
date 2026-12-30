//! Offline Windows transaction checks. The integration test includes these private modules
//! directly so there is no fixture constructor or fault injection in the product API.

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use super::{
    access::User,
    bootstrap::{
        BOOTSTRAP_MARKER, BootstrapError, CONTROL_SCHEMA, Control, FEED_LEN, HelperChannels, Kind,
        Role, STATUS_LEN, Section, SectionKind, StatusFrame, TrialChannels, admit_helper,
        admit_trial,
    },
    gate::{Exclusive, Gate},
    image,
    image::Directory,
    peer::{Child, Event, OldProcess, inherit, spawn_fixture, spawn_old_fixture},
    preflight::PinnedImage,
    transaction::{Outcome, Transaction, TrialLife},
};

const TARGET: &str = "synthetic 更新.exe";
const TRIAL_LIMIT: Duration = Duration::from_secs(4);
const WAIT: Duration = Duration::from_secs(6);
const OLD: &[u8] = b"MZ synthetic old image: not executable";
const NEW: &[u8] = b"MZ synthetic new image: not executable";
const UNKNOWN: &[u8] = b"MZ unknown image: must not overwrite";

struct Fixture {
    directory: Directory,
    staging: Directory,
    _root: tempfile::TempDir,
}

fn long_temp_base(base: std::path::PathBuf) -> std::path::PathBuf {
    let canonical = std::fs::canonicalize(&base).unwrap_or(base);
    let text = canonical.to_string_lossy();
    std::path::PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
}

impl Fixture {
    fn new() -> Self {
        Self::named(TARGET)
    }

    fn named(target: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix("harbor transaction 空格 ")
            .tempdir_in(long_temp_base(std::env::temp_dir()))
            .unwrap();
        fs::write(root.path().join(target), OLD).unwrap();
        let stage = root
            .path()
            .join(format!(".browser-harbor-update-{}", Gate::key(target)));
        User::fixture_current()
            .unwrap()
            .create_private_directory(&stage)
            .unwrap();
        let staging = Directory::open(&stage).unwrap();
        fs::write(stage.join("candidate.exe"), NEW).unwrap();
        fs::write(root.path().join("BrowserHarbor.json"), b"unchanged config").unwrap();
        fs::create_dir(root.path().join("Profiles")).unwrap();
        fs::write(root.path().join("Profiles/sentinel"), b"unchanged profile").unwrap();
        let directory = Directory::open(root.path()).unwrap();
        Self {
            directory,
            staging,
            _root: root,
        }
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.directory.path().join(name)
    }

    fn staged(&self, name: &str) -> std::path::PathBuf {
        self.staging.path().join(name)
    }

    fn assert_bytes(&self, path: impl AsRef<Path>, bytes: &[u8]) {
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(
            fs::read(self.path("BrowserHarbor.json")).unwrap(),
            b"unchanged config"
        );
        assert_eq!(
            fs::read(self.path("Profiles/sentinel")).unwrap(),
            b"unchanged profile"
        );
    }

    fn compile_peer(path: &Path, early_exit: bool) {
        Self::compile_peer_mode(path, early_exit.then_some("early_exit"));
    }

    fn compile_peer_mode(path: &Path, mode: Option<&str>) {
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/infra/windows/app_update/peer_fixture.rs");
        let mut command = std::process::Command::new(compiler);
        command
            .arg(source)
            .args(["--edition=2024", "-D", "warnings", "-o"])
            .arg(path);
        if let Some(mode) = mode {
            command.args(["--cfg", mode]);
        }
        assert!(command.status().unwrap().success());
    }

    fn compile_bootstrap_fixture(path: &Path, probe_omitted: bool) {
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/infra/windows/app_update/bootstrap_fixture.rs");
        let mut command = std::process::Command::new(compiler);
        command
            .arg(source)
            .args(["--edition=2024", "-D", "warnings", "-o"])
            .arg(path);
        if probe_omitted {
            command.args(["--cfg", "probe_omitted"]);
        }
        assert!(command.status().unwrap().success());
    }

    fn pin(&self, name: &str) -> PinnedImage<'_> {
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let path = self.path(name);
        let mut file = image::open(&path, FILE_SHARE_READ, false).unwrap();
        let expected = image::identify(&mut file, &path).unwrap();
        PinnedImage::open(&self.directory, name, expected).unwrap()
    }

    fn sample_control(&self, role: Role, feed_len: u32) -> Control {
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let target = self.path(TARGET);
        let mut file = image::open(&target, FILE_SHARE_READ, false).unwrap();
        let old = image::identify(&mut file, &target).unwrap();
        Control {
            schema: CONTROL_SCHEMA,
            role,
            transaction: [0x11; 16],
            nonce: image::random_bytes::<16>().unwrap(),
            target: target.to_string_lossy().into_owned(),
            old,
            new: image::Image {
                id: old.id,
                len: old.len + 1,
                digest: [9; 32],
            },
            feed_len,
        }
    }

    fn transaction(&self) -> Transaction<'_> {
        Transaction::fixture(&self.directory, &self.staging, TARGET, "candidate.exe").unwrap()
    }

    fn exclusive(&self) -> Exclusive {
        let gate = Gate::new(&self.directory, TARGET);
        gate.upgrade(gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap()
    }

    fn spawn_old(&self, gate: &Exclusive, transaction: [u8; 16], events: &Events) -> OldProcess {
        spawn_old_fixture(
            &self.directory,
            TARGET,
            gate,
            transaction,
            &events.ready,
            &events.release,
            &events.omitted,
        )
        .unwrap()
    }

    fn exited_old(&self, gate: &Exclusive) -> OldProcess {
        self.exited_old_for(gate, [1; 16])
    }

    fn exited_old_for(&self, gate: &Exclusive, transaction: [u8; 16]) -> OldProcess {
        let events = Events::new();
        let old = self.spawn_old(gate, transaction, &events);
        events.release.signal().unwrap();
        assert_eq!(old.wait_fixture(WAIT).unwrap(), Some(0));
        assert!(old.consent_fixture().unwrap());
        old
    }
}

fn image_at(path: &Path) -> image::Image {
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let mut file = image::open(path, FILE_SHARE_READ, false).unwrap();
    image::identify(&mut file, path).unwrap()
}

fn lock_path(directory: &Directory, target: &str) -> std::path::PathBuf {
    directory
        .path()
        .join(format!(".browser-harbor-update-{}.lock", Gate::key(target)))
}

fn create_junction(link: &Path, target: &Path) -> bool {
    std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn alternate_volume_tempdir(same_volume: u64) -> Option<tempfile::TempDir> {
    let mut candidates: Vec<std::path::PathBuf> = ('D'..='Z')
        .map(|letter| std::path::PathBuf::from(format!("{letter}:\\")))
        .collect();
    let manifest_target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    if manifest_target.is_dir() {
        candidates.push(manifest_target);
    }
    for root in candidates {
        let Ok(temp) = tempfile::Builder::new()
            .prefix("harbor volume ")
            .tempdir_in(long_temp_base(root))
        else {
            continue;
        };
        let Ok(directory) = Directory::open(temp.path()) else {
            continue;
        };
        if directory.id().volume != same_volume {
            return Some(temp);
        }
    }
    None
}

struct Events {
    ready: Event,
    release: Event,
    omitted: Event,
}

impl Events {
    fn new() -> Self {
        Self {
            ready: Event::new().unwrap(),
            release: Event::new().unwrap(),
            omitted: Event::new().unwrap(),
        }
    }
}

#[test]
fn held_handle_never_swaps() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&target)
        .unwrap();
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::OldIntact(Some(32))
    );
    fixture.assert_bytes(&target, &old_bytes);
    fixture.assert_bytes(fixture.staged("candidate.exe"), NEW);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    drop(lock);
}

#[test]
fn startup_gate_blocks_concurrent_session() {
    let fixture = Fixture::new();
    let gate = Gate::new(&fixture.directory, TARGET);
    let own = gate.shared().unwrap().unwrap();
    let other = gate.shared().unwrap().unwrap();
    assert!(gate.upgrade(own).unwrap().is_none());
    let own = gate.shared().unwrap().unwrap();
    drop(other);
    let exclusive = gate.upgrade(own).unwrap().unwrap();
    assert!(gate.shared().unwrap().is_none());
    let transferred = exclusive.try_clone().unwrap();
    drop(exclusive);
    assert!(gate.shared().unwrap().is_none());
    Fixture::compile_peer(&fixture.path("synthetic-peer.exe"), false);
    let ready = Event::new().unwrap();
    let release = Event::new().unwrap();
    let omitted = Event::new().unwrap();
    let child = spawn_fixture(
        &fixture.directory,
        "synthetic-peer.exe",
        &transferred,
        &ready,
        &release,
        &omitted,
    )
    .unwrap();
    drop(transferred);
    let ready_seen = ready.wait(Duration::from_secs(2)).unwrap();
    let blocked = gate.shared().unwrap().is_none();
    // Release before assertions and let the child exit naturally, even on a failed assertion.
    release.signal().unwrap();
    assert_eq!(child.wait(Duration::from_secs(6)).unwrap(), Some(0));
    assert!(ready_seen && blocked);
    assert!(
        !omitted.wait(Duration::ZERO).unwrap(),
        "omitted event must not be inherited"
    );
    // The child explicitly closed its copy before exit, but NTFS cleanup can complete
    // asynchronously. Allow a bounded observation window; this is not a replacement retry.
    let until = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if gate.shared().unwrap().is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "gate did not release after child exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn old_exit_without_authorization_leaves_original() {
    for (mode, authorized, exit_code) in [
        (Some("no_consent"), false, Some(0)),
        (Some("early_exit"), true, Some(23)),
        (None, true, None),
        (None, true, Some(0)),
    ] {
        let fixture = Fixture::new();
        let target = fixture.path(TARGET);
        Fixture::compile_peer_mode(&target, mode);
        let old_bytes = fs::read(&target).unwrap();
        let gate = fixture.exclusive();
        let tx = fixture.transaction();
        let events = Events::new();
        let old = fixture.spawn_old(&gate, [1; 16], &events);
        if let Some(code) = exit_code {
            events.release.signal().unwrap();
            assert_eq!(old.wait_fixture(WAIT).unwrap(), Some(code));
        } else {
            assert!(events.ready.wait(Duration::from_secs(2)).unwrap());
            assert_eq!(old.wait_fixture(Duration::ZERO).unwrap(), None);
        }
        assert_eq!(old.consent_fixture().unwrap(), authorized);
        let mut controlled = tx.control(gate).unwrap();
        let outcome = controlled.replace_fixture(&old);
        if exit_code.is_none() {
            events.release.signal().unwrap();
            assert_eq!(old.wait_fixture(WAIT).unwrap(), Some(0));
        }
        let expected = authorized && exit_code == Some(0);
        assert_eq!(
            outcome.unwrap(),
            if expected {
                Outcome::NewInPlace(None)
            } else {
                Outcome::NotAuthorized
            }
        );
        fixture.assert_bytes(&target, if expected { NEW } else { &old_bytes });
        fixture.assert_bytes(tx.recovery(), &old_bytes);
    }
}

#[test]
fn gate_and_old_exit_must_match_the_transaction() {
    let fixture = Fixture::new();
    let foreign = Fixture::new();
    Fixture::compile_peer(&foreign.path(TARGET), false);
    let other_gate = foreign.exclusive();
    let old = foreign.exited_old(&other_gate);
    let tx = fixture.transaction();
    assert!(
        tx.control(other_gate).is_err(),
        "an unrelated gate is not authority"
    );
    let mut controlled = tx.control(fixture.exclusive()).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NotAuthorized
    );
    fixture.assert_bytes(fixture.path(TARGET), OLD);
    fixture.assert_bytes(tx.recovery(), OLD);
}

#[test]
fn old_exit_evidence_cannot_cross_transactions_on_the_same_image() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old_for(&gate, [2; 16]);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NotAuthorized,
        "exit for a different transaction cannot authorize identical file and gate"
    );
    fixture.assert_bytes(&target, &old_bytes);
}

#[test]
fn old_exit_evidence_cannot_cross_reservations_on_the_same_lock_file() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let tx = fixture.transaction();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    drop(gate);
    let gate = Gate::new(&fixture.directory, TARGET);
    let until = std::time::Instant::now() + Duration::from_secs(2);
    let new_reservation = loop {
        if let Some(shared) = gate.shared().unwrap()
            && let Some(exclusive) = gate.upgrade(shared).unwrap()
        {
            break exclusive;
        }
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut controlled = tx.control(new_reservation).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NotAuthorized
    );
    fixture.assert_bytes(&target, &old_bytes);
}

#[test]
fn early_exit_restores_verified_backup() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    Fixture::compile_peer(&fixture.staged("candidate.exe"), true);
    let old_bytes = fs::read(&target).unwrap();
    let new = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    assert_eq!(controlled.restore().unwrap(), Outcome::TrialExitUnproven);
    fixture.assert_bytes(&target, &new);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    let events = Events::new();
    controlled
        .launch_fixture(&events.release, false, TRIAL_LIMIT)
        .unwrap();
    assert_eq!(controlled.wait_trial_fixture(WAIT).unwrap(), Some(23));
    assert!(!controlled.wait_trial_ready_fixture(Duration::ZERO).unwrap());
    assert_eq!(controlled.restore().unwrap(), Outcome::Restored);
    fixture.assert_bytes(&target, &old_bytes);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    fixture.assert_bytes(fixture.staged("uncommitted.exe"), &new);
}

#[test]
fn rollback_sharing_error_preserves_all_known_images() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    // Synthetic fixture-only splice. The product build returns RollbackUnprotected
    // before any present-target overwrite; this covers the verified-backup handling.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    Fixture::compile_peer(&fixture.staged("candidate.exe"), true);
    let old_bytes = fs::read(&target).unwrap();
    let new = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    let events = Events::new();
    controlled
        .launch_fixture(&events.release, false, TRIAL_LIMIT)
        .unwrap();
    assert_eq!(controlled.wait_trial_fixture(WAIT).unwrap(), Some(23));
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&target)
        .unwrap();
    assert_eq!(controlled.restore().unwrap(), Outcome::RestoreFailed(32));
    drop(lock);
    assert_eq!(
        controlled.restore().unwrap(),
        Outcome::Uncertain,
        "do not retry a failed replacement"
    );
    fixture.assert_bytes(&target, &new);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    fixture.assert_bytes(fixture.staged("replace-backup.exe"), &old_bytes);
    fixture.assert_bytes(fixture.staged("rollback.part"), &old_bytes);
}

#[test]
fn replacefile_partial_state_keeps_recovery_copy() {
    // Documented outcomes, injected; do not claim Win32 produced 1175–1177.
    for (code, missing) in [(1175, false), (1176, false), (1177, true)] {
        let fixture = Fixture::new();
        let tx = fixture.transaction();
        if missing {
            fs::rename(fixture.path(TARGET), fixture.staged("replace-backup.exe")).unwrap();
        }
        let outcome = tx.observe_injected(code).unwrap();
        assert_eq!(
            outcome,
            if missing {
                Outcome::Missing(Some(code))
            } else {
                Outcome::OldIntact(Some(code))
            }
        );
        fixture.assert_bytes(tx.recovery(), OLD);
    }
}

#[test]
fn missing_original_recovery_never_overwrites_new_arrival() {
    for race in [false, true] {
        let fixture = Fixture::new();
        let target = fixture.path(TARGET);
        Fixture::compile_peer(&target, false);
        let old_bytes = fs::read(&target).unwrap();
        let gate = fixture.exclusive();
        let old = fixture.exited_old(&gate);
        let tx = fixture.transaction();
        let mut controlled = tx.control(gate).unwrap();
        assert_eq!(
            controlled
                .replace_partial_fixture(&old, || {
                    fs::rename(&target, fixture.staged("replace-backup.exe")).unwrap();
                })
                .unwrap(),
            Outcome::Missing(Some(1177))
        );
        let outcome = controlled
            .restore_racing_fixture(|| {
                if race {
                    fs::write(&target, UNKNOWN).unwrap();
                }
            })
            .unwrap();
        assert_eq!(
            outcome,
            if race {
                Outcome::Uncertain
            } else {
                Outcome::Restored
            }
        );
        fixture.assert_bytes(&target, if race { UNKNOWN } else { &old_bytes });
        fixture.assert_bytes(tx.recovery(), &old_bytes);
    }
}

#[test]
fn fixture_receipt_requires_the_durable_commit() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    Fixture::compile_peer(&fixture.staged("candidate.exe"), false);
    let old_bytes = fs::read(&target).unwrap();
    let new = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    assert!(
        controlled.record_commit_fixture(|| {}).is_err(),
        "no trial handle"
    );
    let events = Events::new();
    controlled
        .launch_fixture(&events.release, true, TRIAL_LIMIT)
        .unwrap();
    assert!(
        controlled
            .wait_trial_ready_fixture(Duration::from_secs(2))
            .unwrap()
    );
    assert_eq!(controlled.wait_trial_fixture(Duration::ZERO).unwrap(), None);
    assert!(
        controlled.acknowledge_trial_fixture().is_err(),
        "no durable record yet"
    );
    assert!(!controlled.trial_received_fixture().unwrap());
    controlled.record_commit_fixture(|| {}).unwrap();
    assert!(fixture.staged("committed.json").is_file());
    assert!(
        !controlled.trial_received_fixture().unwrap(),
        "commit without receipt does not acknowledge"
    );
    assert!(controlled.restore().is_err());
    events.release.signal().unwrap();
    controlled.acknowledge_trial_fixture().unwrap();
    assert!(controlled.trial_received_fixture().unwrap());
    assert_eq!(controlled.wait_trial_fixture(WAIT).unwrap(), Some(0));
    assert!(controlled.restore().is_err());
    fixture.assert_bytes(&target, &new);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
}

#[test]
fn signaled_trial_that_exited_before_observation_cannot_commit() {
    let fixture = Fixture::new();
    Fixture::compile_peer(&fixture.path(TARGET), false);
    Fixture::compile_peer(&fixture.staged("candidate.exe"), false);
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    let events = Events::new();
    controlled
        .launch_fixture(&events.release, false, TRIAL_LIMIT)
        .unwrap();
    events.release.signal().unwrap();
    assert_eq!(controlled.wait_trial_fixture(WAIT).unwrap(), Some(0));
    assert!(controlled.wait_trial_ready_fixture(Duration::ZERO).unwrap());
    assert!(controlled.record_commit_fixture(|| {}).is_err());
    assert!(!fixture.staged("committed.json").exists());
}

#[test]
fn trial_exit_after_intent_sync_preserves_intent_without_commit_or_receipt() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    Fixture::compile_peer(&fixture.staged("candidate.exe"), false);
    let old_bytes = fs::read(&target).unwrap();
    let new = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    let events = Events::new();
    controlled
        .launch_fixture(&events.release, false, TRIAL_LIMIT)
        .unwrap();
    assert!(
        controlled
            .wait_trial_ready_fixture(Duration::from_secs(2))
            .unwrap()
    );
    assert!(
        controlled
            .record_commit_fixture(|| {
                assert!(fixture.staged("commit.part").is_file());
                events.release.signal().unwrap();
                assert_eq!(controlled.wait_trial_fixture(WAIT).unwrap(), Some(0));
            })
            .is_err()
    );
    assert!(fixture.staged("commit.part").is_file());
    assert!(!fixture.staged("committed.json").exists());
    assert!(controlled.acknowledge_trial_fixture().is_err());
    assert!(controlled.restore().is_err());
    fixture.assert_bytes(&target, &new);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
}

#[test]
fn running_trial_timeout_and_late_signal_keep_both_images() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    Fixture::compile_peer_mode(&fixture.staged("candidate.exe"), Some("late_ready"));
    let new = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    let events = Events::new();
    // Inject a zero limit at launch. The child is real, and its late ready signal
    // is gated by the release event; it then stays alive waiting for a receipt.
    controlled
        .launch_fixture(&events.release, true, Duration::ZERO)
        .unwrap();
    assert_eq!(controlled.wait_trial_fixture(Duration::ZERO).unwrap(), None);
    assert!(!controlled.wait_trial_ready_fixture(Duration::ZERO).unwrap());
    assert!(controlled.record_commit_fixture(|| {}).is_err());
    assert_eq!(controlled.restore().unwrap(), Outcome::TrialExitUnproven);
    assert!(!fixture.staged("rollback.part").exists());
    assert!(
        Gate::new(&fixture.directory, TARGET)
            .shared()
            .unwrap()
            .is_none()
    );
    events.release.signal().unwrap();
    assert!(
        controlled
            .wait_trial_ready_fixture(Duration::from_secs(2))
            .unwrap()
    );
    assert_eq!(controlled.wait_trial_fixture(Duration::ZERO).unwrap(), None);
    assert!(
        controlled.record_commit_fixture(|| {}).is_err(),
        "late ready cannot reopen the deadline"
    );
    assert!(!controlled.trial_received_fixture().unwrap());
    assert!(!fixture.staged("committed.json").exists());
    fixture.assert_bytes(&target, &new);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    // The fixture exits naturally after its bounded receipt wait; never kill it.
    assert_eq!(controlled.wait_trial_fixture(WAIT).unwrap(), Some(82));
    assert_eq!(controlled.restore().unwrap(), Outcome::Restored);
    fixture.assert_bytes(&target, &old_bytes);
}

#[test]
fn uncommitted_rollback_removes_known_new_and_preserves_recovery() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    assert_eq!(controlled.restore_uncommitted().unwrap(), Outcome::Restored);
    fixture.assert_bytes(&target, &old_bytes);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    fixture.assert_bytes(fixture.staged("replace-backup.exe"), &old_bytes);
    assert!(fixture.staged("pending.json").is_file());
    assert!(!fixture.staged("committed.json").exists());
    assert!(!fixture.staged("rollback.part").exists());
    assert_eq!(fs::read(fixture.staged("uncommitted.exe")).ok(), None);
}

#[test]
fn uncommitted_missing_target_restores_without_overwriting_arrivals() {
    // Missing target with no arrival restores the verified recovery copy.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled
            .replace_partial_fixture(&old, || {
                fs::rename(&target, fixture.staged("replace-backup.exe")).unwrap();
            })
            .unwrap(),
        Outcome::Missing(Some(1177))
    );
    assert_eq!(controlled.restore_uncommitted().unwrap(), Outcome::Restored);
    fixture.assert_bytes(&target, &old_bytes);
    fixture.assert_bytes(tx.recovery(), &old_bytes);

    // An unknown file present before the rollback is never overwritten.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled
            .replace_partial_fixture(&old, || {
                fs::rename(&target, fixture.staged("replace-backup.exe")).unwrap();
            })
            .unwrap(),
        Outcome::Missing(Some(1177))
    );
    fs::write(&target, UNKNOWN).unwrap();
    assert_eq!(
        controlled.restore_uncommitted().unwrap(),
        Outcome::Uncertain
    );
    fixture.assert_bytes(&target, UNKNOWN);
    fixture.assert_bytes(tx.recovery(), &old_bytes);

    // A new file arriving between observation and the no-overwrite move also wins.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled
            .replace_partial_fixture(&old, || {
                fs::rename(&target, fixture.staged("replace-backup.exe")).unwrap();
            })
            .unwrap(),
        Outcome::Missing(Some(1177))
    );
    assert_eq!(
        controlled
            .restore_uncommitted_racing_fixture(|| fs::write(&target, UNKNOWN).unwrap())
            .unwrap(),
        Outcome::Uncertain
    );
    fixture.assert_bytes(&target, UNKNOWN);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    fixture.assert_bytes(fixture.staged("rollback.part"), &old_bytes);
}

#[test]
fn uncommitted_rollback_detects_unknown_or_locked_target() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    // Unknown replacement at the target path blocks rollback entirely.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    fs::remove_file(&target).unwrap();
    fs::write(&target, UNKNOWN).unwrap();
    assert_eq!(
        controlled.restore_uncommitted().unwrap(),
        Outcome::Uncertain
    );
    fixture.assert_bytes(&target, UNKNOWN);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    assert!(!fixture.staged("rollback.part").exists());

    // A reader without delete sharing blocks verified deletion; nothing is overwritten or
    // retried, and every known image is preserved.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let new_bytes = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&target)
        .unwrap();
    assert_eq!(
        controlled.restore_uncommitted().unwrap(),
        Outcome::RestoreFailed(32)
    );
    drop(lock);
    assert_eq!(
        controlled.restore_uncommitted().unwrap(),
        Outcome::Uncertain
    );
    fixture.assert_bytes(&target, &new_bytes);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    fixture.assert_bytes(fixture.staged("replace-backup.exe"), &old_bytes);
    fixture.assert_bytes(fixture.staged("rollback.part"), &old_bytes);
}

#[test]
fn uncommitted_rollback_refuses_commit_intent_or_committed_record() {
    // Torn commit intent is ambiguous: no commit is marked and no rollback occurs.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let new = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    fs::write(fixture.staged("commit.part"), b"torn record").unwrap();
    assert_eq!(
        controlled.restore_uncommitted().unwrap(),
        Outcome::Uncertain
    );
    fixture.assert_bytes(&target, &new);
    fixture.assert_bytes(fixture.staged("commit.part"), b"torn record");
    assert!(!fixture.staged("committed.json").exists());
    assert!(!fixture.staged("rollback.part").exists());

    // A committed record without a trial receipt is durable: no rollback and no re-marking.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    Fixture::compile_peer(&fixture.staged("candidate.exe"), false);
    let old_bytes = fs::read(&target).unwrap();
    let new = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    let events = Events::new();
    controlled
        .launch_fixture(&events.release, true, TRIAL_LIMIT)
        .unwrap();
    assert!(
        controlled
            .wait_trial_ready_fixture(Duration::from_secs(2))
            .unwrap()
    );
    controlled.record_commit_fixture(|| {}).unwrap();
    assert!(fixture.staged("committed.json").is_file());
    assert!(
        !controlled.trial_received_fixture().unwrap(),
        "durable commit exists before the receipt signal"
    );
    assert_eq!(
        controlled.restore_uncommitted().unwrap(),
        Outcome::Uncertain
    );
    fixture.assert_bytes(&target, &new);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    assert!(fixture.staged("committed.json").is_file());
    assert!(!fixture.staged("rollback.part").exists());
    events.release.signal().unwrap();
    controlled.acknowledge_trial_fixture().unwrap();
    assert!(controlled.trial_received_fixture().unwrap());
    assert_eq!(controlled.wait_trial_fixture(WAIT).unwrap(), Some(0));
}

#[test]
fn launch_trial_requires_authorized_new_in_place_state() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    // OldIntact (ReplaceFileW failure with the original still in place).
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&target)
        .unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::OldIntact(Some(32))
    );
    drop(lock);
    assert!(controlled.launch_trial(Duration::from_millis(50)).is_err());
    fixture.assert_bytes(&target, &old_bytes);

    // Missing (partial replacement).
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled
            .replace_partial_fixture(&old, || {
                fs::rename(&target, fixture.staged("replace-backup.exe")).unwrap();
            })
            .unwrap(),
        Outcome::Missing(Some(1177))
    );
    assert!(controlled.launch_trial(Duration::from_millis(50)).is_err());
    assert!(!target.exists());
    assert_eq!(fs::read(fixture.staged("candidate.exe")).unwrap(), NEW);

    // Uncertain (staged candidate no longer matches).
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled
            .replace_partial_fixture(&old, || {
                fs::write(fixture.staged("candidate.exe"), UNKNOWN).unwrap();
            })
            .unwrap(),
        Outcome::Uncertain
    );
    assert!(controlled.launch_trial(Duration::from_millis(50)).is_err());
    fixture.assert_bytes(&target, &old_bytes);
}

#[test]
fn production_trial_launch_failure_and_commit_predicate_leave_old_restorable() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    let old_bytes = fs::read(&target).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    // Production commit has no test callback and no production trial was launched.
    assert!(controlled.record_commit().is_err());
    assert!(!fixture.staged("commit.part").exists());
    assert!(!fixture.staged("committed.json").exists());
    // The replacement bytes are not a valid executable: CreateProcessW must fail and the
    // production path must not record a trial until launch succeeds.
    assert!(controlled.launch_trial(Duration::from_millis(50)).is_err());
    assert_eq!(controlled.trial_life().unwrap(), TrialLife::NotLaunched);
    assert_eq!(controlled.restore_uncommitted().unwrap(), Outcome::Restored);
    fixture.assert_bytes(&target, &old_bytes);
    fixture.assert_bytes(tx.recovery(), &old_bytes);
    assert!(!fixture.staged("rollback.part").exists());
    assert!(!fixture.staged("committed.json").exists());
}

#[test]
fn post_spawn_validation_failure_keeps_spawned_trial_tracked() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    Fixture::compile_peer(&target, false);
    Fixture::compile_peer(&fixture.staged("candidate.exe"), false);
    let new_bytes = fs::read(fixture.staged("candidate.exe")).unwrap();
    let gate = fixture.exclusive();
    let old = fixture.exited_old(&gate);
    let tx = fixture.transaction();
    let mut controlled = tx.control(gate).unwrap();
    assert_eq!(
        controlled.replace_fixture(&old).unwrap(),
        Outcome::NewInPlace(None)
    );
    assert!(
        controlled
            .launch_trial_failing_validation_fixture(Duration::from_secs(5))
            .is_err()
    );
    assert_ne!(
        controlled.trial_life().unwrap(),
        TrialLife::NotLaunched,
        "a process created before validation failed must remain tracked"
    );
    // If the rejected child is still alive, rollback must refuse to treat it as unlaunched.
    if controlled.trial_life().unwrap() == TrialLife::Alive {
        assert_eq!(
            controlled.restore_uncommitted().unwrap(),
            Outcome::TrialExitUnproven
        );
        fixture.assert_bytes(&target, &new_bytes);
    }
}

#[test]
fn prepare_rechecks_target_candidate_and_recovery_without_replacement() {
    // Target no longer matches the authorized old image.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let old = image_at(&target);
    let new = image_at(&fixture.staged("candidate.exe"));
    fs::write(&target, UNKNOWN).unwrap();
    assert!(
        Transaction::prepare(
            &fixture.directory,
            &fixture.staging,
            TARGET,
            "candidate.exe",
            [1; 16],
            old,
            new,
        )
        .is_err()
    );
    fixture.assert_bytes(&target, UNKNOWN);
    assert!(!fixture.staged("pending.json").exists());
    assert!(!fixture.staged("recovery.exe").exists());

    // Staged candidate bytes no longer match the authorized new image.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let old = image_at(&target);
    let new = image_at(&fixture.staged("candidate.exe"));
    fs::write(fixture.staged("candidate.exe"), UNKNOWN).unwrap();
    assert!(
        Transaction::prepare(
            &fixture.directory,
            &fixture.staging,
            TARGET,
            "candidate.exe",
            [1; 16],
            old,
            new,
        )
        .is_err()
    );
    fixture.assert_bytes(&target, OLD);
    fixture.assert_bytes(fixture.staged("candidate.exe"), UNKNOWN);
    assert!(!fixture.staged("pending.json").exists());
    assert!(!fixture.staged("recovery.exe").exists());

    // Recovery copy path already occupied: prepare fails before any journal or replacement.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let old = image_at(&target);
    let new = image_at(&fixture.staged("candidate.exe"));
    fs::write(fixture.staged("recovery.exe"), b"collision").unwrap();
    assert!(
        Transaction::prepare(
            &fixture.directory,
            &fixture.staging,
            TARGET,
            "candidate.exe",
            [1; 16],
            old,
            new,
        )
        .is_err()
    );
    fixture.assert_bytes(&target, OLD);
    fixture.assert_bytes(fixture.staged("recovery.exe"), b"collision");
    assert!(!fixture.staged("pending.json").exists());

    // Reserved or equal names and a non-derived staging path are rejected before writes.
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let old = image_at(&target);
    let new = image_at(&fixture.staged("candidate.exe"));
    for (candidate, directory, staging) in [
        ("recovery.exe", &fixture.directory, &fixture.staging),
        (TARGET, &fixture.directory, &fixture.staging),
        ("candidate.exe", &fixture.directory, &fixture.directory),
    ] {
        assert!(
            Transaction::prepare(directory, staging, TARGET, candidate, [1; 16], old, new,)
                .is_err()
        );
    }
    fixture.assert_bytes(&target, OLD);
    assert!(!fixture.staged("pending.json").exists());
    assert!(!fixture.staged("recovery.exe").exists());
}

#[test]
fn path_checks_reject_alias_hard_link_and_unsafe_permissions() {
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let fixture = Fixture::new();
    let user = User::fixture_current().unwrap();
    let private = fixture.path("private stage");
    user.create_private_directory(&private).unwrap();
    let stage = Directory::open(&private).unwrap();
    user.check_private_leaf(&stage).unwrap();
    let root = Directory::open(fixture.directory.path().ancestors().last().unwrap()).unwrap();
    // A volume root is not a protected per-user staging directory.
    assert!(user.check_private_leaf(&root).is_err());
    if let Err(super::WinUpdateError::UnsafePath { path }) = user.check_directory(&stage, true) {
        assert!(private.starts_with(&path));
    }
    let old = fixture.path(TARGET);
    let file = image::open(&old, FILE_SHARE_READ, false).unwrap();
    // Query the file security descriptor without attempting to change any ACLs.
    let _file_admission = user.check_file(&file, &old);
    drop(file);
    fs::hard_link(&old, fixture.path("alias.exe")).unwrap();
    let file = image::open(&old, FILE_SHARE_READ, false).unwrap();
    assert!(image::inspect(&file, &old, false).is_err());
    let alias = fixture
        .directory
        .path()
        .join(r"private stage\..\private stage");
    assert!(Directory::open(&alias).is_err());
    assert!(image::disk_path(Path::new(r"C:\foo\program.exe:ads")).is_err());
    assert!(image::disk_path(Path::new(r"\\server\share\program.exe")).is_err());
}

fn sample_feed(control: &Control) -> Vec<u8> {
    let mut feed = vec![0u8; control.feed_len as usize];
    feed[..16].copy_from_slice(b"BHFEED-SYNTHETIC");
    feed
}

fn slot_args(slots: &[usize]) -> Vec<std::ffi::OsString> {
    std::iter::once(std::ffi::OsString::from(BOOTSTRAP_MARKER))
        .chain(
            slots
                .iter()
                .map(|slot| std::ffi::OsString::from(slot.to_string())),
        )
        .collect()
}

fn wait_gate_shared(gate: &Gate) {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        if gate.shared().unwrap().is_some() {
            return;
        }
        assert!(Instant::now() < until, "gate did not release after exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_narrowed_process(process: &Child) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, GetLastError},
        System::{
            Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx},
            Threading::{GetProcessId, TerminateProcess},
        },
    };
    let raw = process.handle().as_raw_handle();
    // SAFETY: `raw` is the live narrowed child process handle owned by `process`. Queries and
    // two negative operation checks only; a regression can affect only this fixture child.
    unsafe {
        assert_ne!(GetProcessId(raw), 0);
        let terminated = TerminateProcess(raw, 0);
        let terminate_error = GetLastError();
        assert_eq!(terminated, 0, "narrowed handle must not allow terminate");
        assert_eq!(terminate_error, ERROR_ACCESS_DENIED);
        let allocation = VirtualAllocEx(
            raw,
            std::ptr::null(),
            1,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        let allocate_error = GetLastError();
        assert!(
            allocation.is_null(),
            "narrowed handle must not allow VM operations"
        );
        assert_eq!(allocate_error, ERROR_ACCESS_DENIED);
    }
    assert_eq!(process.wait(Duration::ZERO).unwrap(), None);
}

fn assert_not_inheritable(handle: &std::os::windows::io::OwnedHandle) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
    let mut flags = 0u32;
    // SAFETY: live owned handle owned by the caller.
    assert_ne!(
        unsafe { GetHandleInformation(handle.as_raw_handle(), &mut flags) },
        0
    );
    assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
}

fn helper_slots(fixture: &Fixture, gate: &Exclusive) -> [usize; 8] {
    let channels = HelperChannels::create().unwrap();
    let control = fixture.sample_control(Role::Helper, 64);
    channels.publish(&control, &sample_feed(&control)).unwrap();
    channels.export(gate).unwrap().into_raw_slots()
}

fn trial_slots(fixture: &Fixture, gate: &Exclusive) -> [usize; 6] {
    let channels = TrialChannels::create().unwrap();
    let control = fixture.sample_control(Role::Trial, 0);
    channels.publish(&control).unwrap();
    channels.export(gate).unwrap().into_raw_slots()
}

fn inherited_raw(handle: windows_sys::Win32::Foundation::HANDLE, rights: Option<u32>) -> usize {
    use std::os::windows::io::IntoRawHandle;
    inherit(handle, rights).unwrap().into_raw_handle() as usize
}

fn replace_slot<const N: usize>(slots: &mut [usize; N], index: usize, raw: usize) {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    // SAFETY: close the exported raw handle this test is replacing; only `slots` refers to it.
    assert_ne!(unsafe { CloseHandle(slots[index] as HANDLE) }, 0);
    slots[index] = raw;
}

#[test]
fn bootstrap_helper_launch_inherits_exact_slots_and_reports() {
    let fixture = Fixture::new();
    let name = "helper-slot.exe";
    let path = fixture.path(name);
    Fixture::compile_bootstrap_fixture(&path, false);
    let pinned = fixture.pin(name);
    assert!(
        std::fs::OpenOptions::new().write(true).open(&path).is_err(),
        "pinned image handle must keep the image write-denied while launching"
    );
    let channels = HelperChannels::create().unwrap();
    let control = fixture.sample_control(Role::Helper, 64);
    channels.publish(&control, &sample_feed(&control)).unwrap();
    let gate = fixture.exclusive();
    let handoff = channels.launch_helper(&pinned, &gate).unwrap();
    drop(gate);
    let probe = Gate::new(&fixture.directory, TARGET);
    assert!(
        probe.shared().unwrap().is_none(),
        "child gate handle must retain the exclusive share reservation"
    );
    assert_narrowed_process(&handoff.process);
    handoff
        .channels
        .helper_ready()
        .wait(Instant::now() + Duration::from_secs(5))
        .unwrap();
    let frame =
        StatusFrame::decode(&handoff.channels.reply().read::<STATUS_LEN>().unwrap()).unwrap();
    assert_eq!(
        frame,
        StatusFrame {
            role: Role::Helper,
            kind: Kind::BootAccepted,
            code: 0,
            transaction: control.transaction,
            nonce: control.nonce,
            sequence: 1,
        }
    );
    assert!(
        handoff
            .channels
            .old_abort()
            .wait(Instant::now() + Duration::from_millis(1))
            .is_err()
    );
    handoff.channels.old_frozen().signal().unwrap();
    assert_eq!(
        handoff.process.wait(Duration::from_secs(6)).unwrap(),
        Some(0)
    );
    wait_gate_shared(&probe);
    assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
}

#[test]
fn bootstrap_trial_launch_inherits_exact_slots_and_reports() {
    let fixture = Fixture::new();
    let name = "trial-slot.exe";
    let path = fixture.path(name);
    Fixture::compile_bootstrap_fixture(&path, false);
    let pinned = fixture.pin(name);
    let channels = TrialChannels::create().unwrap();
    let control = fixture.sample_control(Role::Trial, 0);
    channels.publish(&control).unwrap();
    let gate = fixture.exclusive();
    let handoff = channels.launch_trial(&pinned, &gate).unwrap();
    drop(gate);
    let probe = Gate::new(&fixture.directory, TARGET);
    assert!(
        probe.shared().unwrap().is_none(),
        "trial gate handle must retain the exclusive share reservation"
    );
    assert_narrowed_process(&handoff.process);
    handoff
        .channels
        .trial_status()
        .wait(Instant::now() + Duration::from_secs(5))
        .unwrap();
    let frame =
        StatusFrame::decode(&handoff.channels.status().read::<STATUS_LEN>().unwrap()).unwrap();
    assert_eq!(
        frame,
        StatusFrame {
            role: Role::Trial,
            kind: Kind::TrialReady,
            code: 0,
            transaction: control.transaction,
            nonce: control.nonce,
            sequence: 1,
        }
    );
    handoff.channels.commit_receipt().signal().unwrap();
    assert_eq!(
        handoff.process.wait(Duration::from_secs(6)).unwrap(),
        Some(0)
    );
    wait_gate_shared(&probe);
}

#[test]
fn bootstrap_admission_accepts_exported_handles_in_process() {
    let fixture = Fixture::new();
    let gate = fixture.exclusive();

    let channels = HelperChannels::create().unwrap();
    let control = fixture.sample_control(Role::Helper, 64);
    channels.publish(&control, &sample_feed(&control)).unwrap();
    let raw = channels.export(&gate).unwrap().into_raw_slots();
    let child = admit_helper(slot_args(&raw)).unwrap();
    assert_eq!(child.control, control);
    assert_eq!(
        child.feed.read::<FEED_LEN>().unwrap()[..16],
        *b"BHFEED-SYNTHETIC"
    );
    let frame = StatusFrame {
        role: Role::Helper,
        kind: Kind::BootAccepted,
        code: 0,
        transaction: control.transaction,
        nonce: control.nonce,
        sequence: 1,
    };
    child.reply.write(&frame.encode().unwrap()).unwrap();
    child.helper_ready.signal().unwrap();
    channels
        .helper_ready()
        .wait(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert!(matches!(
        child
            .old_frozen
            .wait(Instant::now() + Duration::from_millis(1)),
        Err(BootstrapError::Timeout)
    ));
    channels.old_frozen().signal().unwrap();
    child
        .old_frozen
        .wait(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert!(matches!(
        child
            .old_abort
            .wait(Instant::now() + Duration::from_millis(1)),
        Err(BootstrapError::Timeout)
    ));
    assert_eq!(child.old_process.pid().unwrap(), std::process::id());
    assert_not_inheritable(child.gate.handle());
    assert!(
        Gate::new(&fixture.directory, TARGET)
            .shared()
            .unwrap()
            .is_none()
    );
    let _helper_gate = child.gate;

    let trial_channels = TrialChannels::create().unwrap();
    let trial_control = fixture.sample_control(Role::Trial, 0);
    trial_channels.publish(&trial_control).unwrap();
    let raw = trial_channels.export(&gate).unwrap().into_raw_slots();
    let trial_child = admit_trial(slot_args(&raw)).unwrap();
    assert_eq!(trial_child.control, trial_control);
    let trial_frame = StatusFrame {
        role: Role::Trial,
        kind: Kind::TrialReady,
        code: 0,
        transaction: trial_control.transaction,
        nonce: trial_control.nonce,
        sequence: 1,
    };
    trial_child
        .status
        .write(&trial_frame.encode().unwrap())
        .unwrap();
    trial_child.trial_status.signal().unwrap();
    trial_channels
        .trial_status()
        .wait(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        StatusFrame::decode(&trial_channels.status().read::<STATUS_LEN>().unwrap()).unwrap(),
        trial_frame
    );
    assert!(matches!(
        trial_child
            .commit_receipt
            .wait(Instant::now() + Duration::from_millis(1)),
        Err(BootstrapError::Timeout)
    ));
    trial_channels.commit_receipt().signal().unwrap();
    trial_child
        .commit_receipt
        .wait(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        trial_child.helper_process.pid().unwrap(),
        std::process::id()
    );
    assert_not_inheritable(trial_child.gate.handle());
    let _trial_gate = trial_child.gate;
}

#[test]
fn bootstrap_admission_rejects_wrong_arguments_and_non_inheritable_slots() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE};

    let fixture = Fixture::new();
    let gate = fixture.exclusive();
    assert!(matches!(
        admit_helper(slot_args(&[1, 2, 3, 4, 5, 6])),
        Err(BootstrapError::WrongRole)
    ));
    assert!(matches!(
        admit_trial(slot_args(&[1, 2, 3, 4, 5, 6, 7, 8])),
        Err(BootstrapError::WrongRole)
    ));
    assert!(matches!(
        admit_trial(slot_args(&[1, 2, 3, 4, 5])),
        Err(BootstrapError::ArgumentCount)
    ));
    assert!(matches!(
        admit_trial(slot_args(&[1, 2, 3, 4, 5, 6, 7])),
        Err(BootstrapError::ArgumentCount)
    ));
    assert!(matches!(
        admit_trial(slot_args(&[1, 2, 3, 4, 5, 5])),
        Err(BootstrapError::DuplicateSlot)
    ));
    assert!(matches!(
        admit_trial(Vec::new()),
        Err(BootstrapError::InvalidMarker)
    ));

    let mut slots = helper_slots(&fixture, &gate);
    let event = super::bootstrap::Event::create().unwrap();
    let raw_event = event.handle().as_raw_handle() as usize;
    replace_slot(&mut slots, 7, raw_event);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotNotInheritable)
    ));
    let mut flags = 0u32;
    // SAFETY: rejected non-inheritable slot was not closed by admission; it is still our event.
    assert_ne!(
        unsafe { GetHandleInformation(raw_event as HANDLE, &mut flags) },
        0
    );
}

#[test]
fn bootstrap_admission_rejects_missing_excess_and_wrong_kind_slots() {
    use std::os::windows::io::{AsRawHandle, IntoRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, SYNCHRONIZE};
    use windows_sys::Win32::System::{
        Memory::{FILE_MAP_READ, FILE_MAP_WRITE},
        Threading::EVENT_MODIFY_STATE,
    };

    let fixture = Fixture::new();
    let gate = fixture.exclusive();
    let control = fixture.sample_control(Role::Helper, 64);

    // Missing read right in the control slot.
    let mut slots = helper_slots(&fixture, &gate);
    let section = Section::create(SectionKind::Control).unwrap();
    section.write(&control.encode().unwrap()).unwrap();
    let raw = inherited_raw(section.handle().as_raw_handle(), Some(FILE_MAP_WRITE));
    replace_slot(&mut slots, 0, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotAccess)
    ));
    drop(section);

    // Excess write right in the control slot.
    let mut slots = helper_slots(&fixture, &gate);
    let section = Section::create(SectionKind::Control).unwrap();
    section.write(&control.encode().unwrap()).unwrap();
    let raw = inherited_raw(
        section.handle().as_raw_handle(),
        Some(FILE_MAP_READ | FILE_MAP_WRITE),
    );
    replace_slot(&mut slots, 0, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotExcess)
    ));
    drop(section);

    // Wrong kind: read-only section in the reply status slot cannot be written.
    let mut slots = helper_slots(&fixture, &gate);
    let section = Section::create(SectionKind::Status).unwrap();
    let raw = inherited_raw(section.handle().as_raw_handle(), Some(FILE_MAP_READ));
    replace_slot(&mut slots, 2, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotAccess)
    ));
    drop(section);

    // Wrong kind: gate file handle in the signal-event slot fails ResetEvent.
    let mut slots = helper_slots(&fixture, &gate);
    let raw = gate.child_handle(true).unwrap().into_raw_handle() as usize;
    replace_slot(&mut slots, 3, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotAccess)
    ));

    // Excess rights: wait-only event carrying EVENT_MODIFY_STATE.
    let mut slots = helper_slots(&fixture, &gate);
    let event = super::bootstrap::Event::create().unwrap();
    let raw = inherited_raw(
        event.handle().as_raw_handle(),
        Some(EVENT_MODIFY_STATE | SYNCHRONIZE),
    );
    replace_slot(&mut slots, 4, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotExcess)
    ));

    // Wrong kind: event handle in the process slot fails GetProcessId.
    let mut slots = helper_slots(&fixture, &gate);
    let event = super::bootstrap::Event::create().unwrap();
    let raw = inherited_raw(event.handle().as_raw_handle(), Some(SYNCHRONIZE));
    replace_slot(&mut slots, 6, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotAccess)
    ));

    // Wrong kind: event handle in the gate slot fails GetFileType.
    let mut slots = helper_slots(&fixture, &gate);
    let event = super::bootstrap::Event::create().unwrap();
    let raw = inherited_raw(
        event.handle().as_raw_handle(),
        Some(FILE_READ_ATTRIBUTES | SYNCHRONIZE),
    );
    replace_slot(&mut slots, 7, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotAccess)
    ));

    // Wrong kind: file handle in a wait-only event slot fails GetFileType.
    let mut slots = helper_slots(&fixture, &gate);
    let raw = gate.child_handle(true).unwrap().into_raw_handle() as usize;
    replace_slot(&mut slots, 5, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotAccess)
    ));

    // Excess write rights on the disk file in the gate slot fail write denial.
    let mut slots = helper_slots(&fixture, &gate);
    let raw = inherited_raw(gate.file().as_raw_handle(), None);
    replace_slot(&mut slots, 7, raw);
    assert!(matches!(
        admit_helper(slot_args(&slots)),
        Err(BootstrapError::SlotExcess)
    ));

    // Trial: missing write right in the status slot.
    let mut slots = trial_slots(&fixture, &gate);
    let section = Section::create(SectionKind::Status).unwrap();
    let raw = inherited_raw(section.handle().as_raw_handle(), Some(FILE_MAP_READ));
    replace_slot(&mut slots, 1, raw);
    assert!(matches!(
        admit_trial(slot_args(&slots)),
        Err(BootstrapError::SlotAccess)
    ));
    drop(section);
}

#[test]
fn bootstrap_omitted_inheritable_probe_is_not_inherited() {
    use std::os::windows::io::AsRawHandle;

    let fixture = Fixture::new();
    let name = "probe-helper.exe";
    let path = fixture.path(name);
    Fixture::compile_bootstrap_fixture(&path, true);
    let pinned = fixture.pin(name);
    let channels = HelperChannels::create().unwrap();
    let control = fixture.sample_control(Role::Helper, 64);
    let mut feed = sample_feed(&control);
    let probe_event = super::bootstrap::Event::create().unwrap();
    let omitted = inherit(probe_event.handle().as_raw_handle(), None).unwrap();
    let raw_probe = omitted.as_raw_handle() as usize;
    feed[16..24].copy_from_slice(&(raw_probe as u64).to_le_bytes());
    channels.publish(&control, &feed).unwrap();
    let gate = fixture.exclusive();
    let handoff = channels.launch_helper(&pinned, &gate).unwrap();
    drop(gate);
    handoff
        .channels
        .helper_ready()
        .wait(Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert!(
        probe_event
            .wait(Instant::now() + Duration::from_millis(1))
            .is_err(),
        "omitted inheritable probe must not be inherited or signaled"
    );
    handoff.channels.old_frozen().signal().unwrap();
    assert_eq!(
        handoff.process.wait(Duration::from_secs(6)).unwrap(),
        Some(0)
    );
    drop(omitted);
}

#[test]
fn bootstrap_launch_failure_closes_handles_and_keeps_gate_reservation_clear() {
    let fixture = Fixture::new();
    // TARGET holds non-executable bytes; PinnedImage verifies identity but CreateProcessW
    // rejects the image format.
    let pinned = fixture.pin(TARGET);
    let channels = HelperChannels::create().unwrap();
    let control = fixture.sample_control(Role::Helper, 64);
    channels.publish(&control, &sample_feed(&control)).unwrap();
    let gate = fixture.exclusive();
    let error = match channels.launch_helper(&pinned, &gate) {
        Ok(_) => panic!("non-executable image must fail process creation"),
        Err(error) => error,
    };
    assert!(
        matches!(error, BootstrapError::Windows(_)),
        "unexpected launch error: {error:?}"
    );
    drop(gate);
    let probe = Gate::new(&fixture.directory, TARGET);
    wait_gate_shared(&probe);
}

#[test]
fn inherited_gate_handle_is_adopted_and_keeps_exclusive_share() {
    let fixture = Fixture::new();
    let probe = Gate::new(&fixture.directory, TARGET);
    let parent = fixture.exclusive();
    let child = parent.child_handle(true).unwrap();
    parent.recheck(&fixture.directory, TARGET).unwrap();
    drop(parent);
    assert!(
        probe.shared().unwrap().is_none(),
        "inherited child handle alone must keep share=0"
    );

    let adopted = Gate::admit_child(
        super::gate::ChildHandle::fixture(child),
        &fixture.directory,
        TARGET,
    )
    .unwrap();
    adopted.recheck(&fixture.directory, TARGET).unwrap();
    assert!(
        probe.shared().unwrap().is_none(),
        "adopted handle must keep share=0"
    );
    drop(adopted);
    wait_gate_shared(&probe);
}

#[test]
fn gate_adoption_rejects_non_exclusive_missing_reparse_and_foreign_handles() {
    use std::os::windows::{fs::OpenOptionsExt, io::OwnedHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let fixture = Fixture::new();
    let lock = lock_path(&fixture.directory, TARGET);
    let gate = Gate::new(&fixture.directory, TARGET);
    drop(gate.shared().unwrap().unwrap());
    assert!(lock.is_file());

    // Non-exclusive ordinary handles at the lock path and at a different path.
    for path in [&lock, &fixture.path(TARGET)] {
        let ordinary = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .unwrap();
        assert!(
            Gate::admit_child(
                super::gate::ChildHandle::fixture(OwnedHandle::from(ordinary)),
                &fixture.directory,
                TARGET
            )
            .is_err()
        );
    }
    fixture.assert_bytes(fixture.path(TARGET), OLD);
    assert!(
        gate.shared().unwrap().is_some(),
        "rejected handles must close their own copies"
    );
    drop(gate.shared().unwrap().unwrap());

    // An exclusive handle at a different path when the expected lock path is missing.
    let missing_gate = Fixture::new();
    let target_path = missing_gate.path(TARGET);
    let exclusive_target = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&target_path)
        .unwrap();
    assert!(
        Gate::admit_child(
            super::gate::ChildHandle::fixture(OwnedHandle::from(exclusive_target)),
            &missing_gate.directory,
            TARGET
        )
        .is_err()
    );
    missing_gate.assert_bytes(&target_path, OLD);

    // A gate handle from a different directory or a different target name.
    let foreign = Fixture::new();
    let foreign_gate = foreign.exclusive();
    let child = foreign_gate.child_handle(true).unwrap();
    assert!(
        Gate::admit_child(
            super::gate::ChildHandle::fixture(child),
            &fixture.directory,
            TARGET
        )
        .is_err()
    );
    foreign_gate.recheck(&foreign.directory, TARGET).unwrap();
    assert!(
        Gate::new(&foreign.directory, TARGET)
            .shared()
            .unwrap()
            .is_none()
    );

    let other_target = "other-target.exe";
    let other_gate = Gate::new(&fixture.directory, other_target);
    let other = other_gate
        .upgrade(other_gate.shared().unwrap().unwrap())
        .unwrap()
        .unwrap();
    let child = other.child_handle(true).unwrap();
    assert!(
        Gate::admit_child(
            super::gate::ChildHandle::fixture(child),
            &fixture.directory,
            TARGET
        )
        .is_err()
    );
    other.recheck(&fixture.directory, other_target).unwrap();
    drop(other);

    // Invalid target names are rejected.
    let parent = fixture.exclusive();
    for bad in ["", r"..\bad.exe", "bad/name.exe", "bad.exe:ads"] {
        let child = parent.child_handle(true).unwrap();
        assert!(
            Gate::admit_child(
                super::gate::ChildHandle::fixture(child),
                &fixture.directory,
                bad
            )
            .is_err()
        );
    }
    parent.recheck(&fixture.directory, TARGET).unwrap();

    // A handle to a replaced old file object is rejected and the replacement survives.
    let replaced = Fixture::new();
    let replaced_lock = lock_path(&replaced.directory, TARGET);
    let replaced_gate = Gate::new(&replaced.directory, TARGET);
    drop(replaced_gate.shared().unwrap().unwrap());
    let old = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&replaced_lock)
        .unwrap();
    std::fs::remove_file(&replaced_lock).unwrap();
    std::fs::write(&replaced_lock, b"replacement").unwrap();
    assert!(
        Gate::admit_child(
            super::gate::ChildHandle::fixture(OwnedHandle::from(old)),
            &replaced.directory,
            TARGET
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&replaced_lock).unwrap(), b"replacement");
    assert!(replaced_gate.shared().unwrap().is_some());

    // A reparse-point lock path is rejected without touching its target.
    let reparse = Fixture::new();
    let reparse_lock = lock_path(&reparse.directory, TARGET);
    let link_target = reparse.path("link-target.exe");
    std::fs::write(&link_target, OLD).unwrap();
    match std::os::windows::fs::symlink_file(&link_target, &reparse_lock) {
        Ok(()) => {
            let link = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&reparse_lock)
                .unwrap();
            assert!(
                Gate::admit_child(
                    super::gate::ChildHandle::fixture(OwnedHandle::from(link)),
                    &reparse.directory,
                    TARGET
                )
                .is_err()
            );
            assert!(
                std::fs::symlink_metadata(&reparse_lock)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&link_target).unwrap(), OLD);
        }
        // ERROR_PRIVILEGE_NOT_HELD: without a privilege the fixture is skipped cleanly.
        Err(error) if error.raw_os_error() == Some(1314) => (),
        Err(error) => panic!("unexpected symlink creation error: {error:?}"),
    }

    // A handle from a different volume is rejected.
    if let Some(temp) = alternate_volume_tempdir(fixture.directory.id().volume) {
        let other_directory = Directory::open(temp.path()).unwrap();
        assert_ne!(other_directory.id().volume, fixture.directory.id().volume);
        let other_gate = Gate::new(&other_directory, TARGET);
        let other = other_gate
            .upgrade(other_gate.shared().unwrap().unwrap())
            .unwrap()
            .unwrap();
        let child = other.child_handle(true).unwrap();
        assert!(
            Gate::admit_child(
                super::gate::ChildHandle::fixture(child),
                &fixture.directory,
                TARGET
            )
            .is_err()
        );
        other.recheck(&other_directory, TARGET).unwrap();
    }
}

#[test]
fn verified_delete_removes_only_the_exact_known_file() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let expected = image_at(&target);
    image::delete_verified_by_handle(&target, expected).unwrap();
    let error = std::fs::symlink_metadata(&target).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(2));
    assert!(!target.exists());
    fixture.assert_bytes(fixture.staged("candidate.exe"), NEW);
    assert!(!fixture.path("rollback.part").exists());
}

#[test]
fn verified_delete_rejects_mismatched_and_missing_targets_without_change() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let expected = image_at(&target);

    let mut wrong_digest = expected;
    wrong_digest.digest[0] ^= 1;
    let mut wrong_len = expected;
    wrong_len.len += 1;
    let mut wrong_id = expected;
    wrong_id.id.file[0] ^= 1;
    let mut wrong_volume = expected;
    wrong_volume.id.volume ^= 1;
    let unknown = image::Image {
        id: expected.id,
        len: expected.len,
        digest: [0xA5; 32],
    };
    for wrong in [wrong_digest, wrong_len, wrong_id, wrong_volume, unknown] {
        assert!(image::delete_verified_by_handle(&target, wrong).is_err());
        fixture.assert_bytes(&target, OLD);
    }

    // Same-length in-place modification after the snapshot is detected by digest.
    let mut modified = OLD.to_vec();
    modified[3] ^= 0xFF;
    std::fs::write(&target, &modified).unwrap();
    assert!(image::delete_verified_by_handle(&target, expected).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), modified);

    // A different unknown file at the target path survives a mismatch.
    std::fs::write(&target, UNKNOWN).unwrap();
    assert!(image::delete_verified_by_handle(&target, expected).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), UNKNOWN);

    // Directories and missing paths are rejected without creating or removing anything.
    let directory = fixture.path("directory.exe");
    std::fs::create_dir(&directory).unwrap();
    assert!(image::delete_verified_by_handle(&directory, expected).is_err());
    assert!(directory.is_dir());
    let missing = fixture.path("missing.exe");
    assert!(image::delete_verified_by_handle(&missing, expected).is_err());
    assert!(!missing.exists());
}

#[test]
#[allow(
    clippy::permissions_set_readonly_false,
    reason = "Windows fixture restores the original non-readonly attribute"
)]
fn verified_delete_rejects_hard_links_and_open_handles_without_mutation() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let expected = image_at(&target);

    let alias = fixture.path("alias.exe");
    std::fs::hard_link(&target, &alias).unwrap();
    assert!(image::delete_verified_by_handle(&target, expected).is_err());
    fixture.assert_bytes(&target, OLD);
    assert_eq!(std::fs::read(&alias).unwrap(), OLD);
    std::fs::remove_file(&alias).unwrap();

    // A read-only attribute makes the OS reject the disposition; bytes stay intact.
    let mut permissions = std::fs::metadata(&target).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&target, permissions).unwrap();
    assert!(image::delete_verified_by_handle(&target, expected).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), OLD);
    let mut permissions = std::fs::metadata(&target).unwrap().permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(&target, permissions).unwrap();

    // A read-only opener without delete sharing blocks the delete at open.
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&target)
        .unwrap();
    assert!(image::delete_verified_by_handle(&target, expected).is_err());
    fixture.assert_bytes(&target, OLD);
    drop(reader);

    // A writer holding write access blocks the open and keeps the bytes intact.
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&target)
        .unwrap();
    assert!(image::delete_verified_by_handle(&target, expected).is_err());
    fixture.assert_bytes(&target, OLD);
    drop(writer);
    assert!(image::delete_verified_by_handle(&target, expected).is_ok());
    assert!(!target.exists());
}

#[test]
fn verified_delete_rejects_reparse_path_without_touching_target() {
    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let expected = image_at(&target);
    let link = fixture.path("link.exe");
    match std::os::windows::fs::symlink_file(&target, &link) {
        Ok(()) => {
            assert!(image::delete_verified_by_handle(&link, expected).is_err());
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            fixture.assert_bytes(&target, OLD);
        }
        // ERROR_PRIVILEGE_NOT_HELD: without a privilege the fixture is skipped cleanly.
        Err(error) if error.raw_os_error() == Some(1314) => (),
        Err(error) => panic!("unexpected symlink creation error: {error:?}"),
    }
}

#[test]
fn verified_delete_rejects_junction_ancestor_without_touching_target() {
    let fixture = Fixture::new();
    let real = fixture.path("real-dir");
    std::fs::create_dir(&real).unwrap();
    let inside = real.join("target.exe");
    std::fs::write(&inside, OLD).unwrap();
    let expected = image_at(&inside);
    let junction = fixture.path("junction-dir");
    if !create_junction(&junction, &real) {
        return;
    }
    // A pinned Directory rejects a reparse-point ancestor path.
    assert!(Directory::open(&junction).is_err());
    let through = junction.join("target.exe");
    assert!(image::delete_verified_by_handle(&through, expected).is_err());
    assert_eq!(std::fs::read(&inside).unwrap(), OLD);
    assert_eq!(std::fs::read(fixture.path(TARGET)).unwrap(), OLD);
    assert!(junction.is_dir());
}

#[test]
fn verified_delete_with_delete_sharing_reader_defers_name_removal() {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let fixture = Fixture::new();
    let target = fixture.path(TARGET);
    let expected = image_at(&target);
    let mut reader = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&target)
        .unwrap();
    // NTFS accepts the delete disposition when every other open handle granted
    // FILE_SHARE_DELETE. The name stays delete-pending and readable until the last
    // handle closes, so the primitive does not wait or retry; callers must not treat
    // `Ok` as proof that the name is already absent while another handle remains.
    image::delete_verified_by_handle(&target, expected).unwrap();
    assert!(target.exists());
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, OLD);
    drop(reader);
    let error = std::fs::symlink_metadata(&target).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(2));
}

#[test]
fn gate_child_handle_preserves_exclusive_share_and_restricts_writes() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, GetHandleInformation, GetLastError, HANDLE_FLAG_INHERIT,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
            SetEndOfFile,
        },
    };

    let fixture = Fixture::new();
    let gate = fixture.exclusive();
    let child = gate.child_handle(true).unwrap();
    let private = gate.child_handle(false).unwrap();
    let mut flags = 0u32;
    let raw = child.as_raw_handle();
    // SAFETY: live owned duplicated gate handles in this test.
    unsafe {
        assert_ne!(GetHandleInformation(raw, &mut flags), 0);
        assert_ne!(flags & HANDLE_FLAG_INHERIT, 0);
        let mut private_flags = 0u32;
        assert_ne!(
            GetHandleInformation(private.as_raw_handle(), &mut private_flags),
            0
        );
        assert_eq!(private_flags & HANDLE_FLAG_INHERIT, 0);
        assert_eq!(GetFileType(raw), FILE_TYPE_DISK);
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        assert_ne!(GetFileInformationByHandle(raw, &mut info), 0);
        assert_eq!(SetEndOfFile(raw), 0);
        assert_eq!(GetLastError(), ERROR_ACCESS_DENIED);
    }
    drop(gate);
    let probe = Gate::new(&fixture.directory, TARGET);
    assert!(probe.shared().unwrap().is_none());
    drop(private);
    assert!(
        probe.shared().unwrap().is_none(),
        "remaining child copy still holds share=0"
    );
    drop(child);
    wait_gate_shared(&probe);
}
