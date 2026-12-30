use std::{
    fs,
    path::Path,
    sync::{Arc, Barrier, Mutex, atomic::Ordering, mpsc},
    thread,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use rand_core::OsRng;
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use super::*;
use crate::services::download::test_server::{TestServer, read_request, write_all};

const BYTES: &[u8] = b"synthetic application artifact";
const FEED_BUDGET: Duration = Duration::from_secs(3);

struct Signs(SigningKey, SigningKey);

impl Signs {
    fn new() -> Self {
        Self(
            SigningKey::generate(&mut OsRng),
            SigningKey::generate(&mut OsRng),
        )
    }

    fn keys(&self) -> UpdateKeys {
        UpdateKeys::new(self.0.verifying_key(), self.1.verifying_key()).unwrap()
    }

    fn authorization(&self, revision: u64, version: &str) -> Value {
        let now = unix_utc().unwrap();
        json!({"schema": 1, "product": "browser-harbor", "channel": "stable",
            "platform": "windows-x64", "revision": revision, "issuedAt": now - 60,
            "status": "enabled", "maxVersion": version, "maxNotAfter": now + 10_000,
            "artifact": {"version": version, "name": format!("BrowserHarbor-{}-x64.exe", &version[1..]),
                "size": BYTES.len(), "sha256": hex::encode(Sha256::digest(BYTES))}})
    }

    fn disable(&self, revision: u64) -> Vec<u8> {
        self.feed(
            &json!({"schema": 1, "product": "browser-harbor", "channel": "stable",
            "platform": "windows-x64", "revision": revision, "issuedAt": unix_utc().unwrap() - 60,
            "status": "disabled", "maxVersion": "v0.9.13"}),
            None,
        )
    }

    fn feed(&self, authorization: &Value, sequence: Option<u64>) -> Vec<u8> {
        self.feed_at(authorization, sequence, unix_utc().unwrap())
    }

    fn feed_at(&self, authorization: &Value, sequence: Option<u64>, now: u64) -> Vec<u8> {
        fn sign(key: &SigningKey, domain: &[u8], payload: &[u8]) -> Value {
            let sig = key.sign(&[domain, payload].concat());
            json!({"payload": STANDARD.encode(payload), "signature": STANDARD.encode(sig.to_bytes())})
        }
        let auth = serde_json::to_vec(authorization).unwrap();
        let lease = sequence.map(|sequence| {
            let payload = serde_json::to_vec(&json!({"schema": 1,
                "authorizationRevision": authorization["revision"],
                "authorizationSha256": hex::encode(Sha256::digest(&auth)),
                "sequence": sequence, "issuedAt": now, "expiresAt": now + 3600}))
            .unwrap();
            sign(&self.1, b"BrowserHarbor.app-update.lease.v1\0", &payload)
        });
        serde_json::to_vec(&json!({"authorization": sign(&self.0,
            b"BrowserHarbor.app-update.authorization.v1\0", &auth), "lease": lease}))
        .unwrap()
    }
}

fn response(body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn handler(callback: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> TestServer {
    TestServer::start(move |mut socket| {
        let request = read_request(&mut socket).unwrap();
        let request = std::str::from_utf8(&request).unwrap();
        let path = request.split_ascii_whitespace().nth(1).unwrap();
        let _ = write_all(&mut socket, &callback(path));
    })
    .unwrap()
}

fn endpoint(server: &TestServer, path: &str) -> Url {
    format!("http://{}{path}", server.address())
        .parse()
        .unwrap()
}

fn updater(keys: UpdateKeys, root: &Path, primary: &TestServer, mirror: &TestServer) -> AppUpdater {
    AppUpdater::fixture(
        keys,
        root,
        [endpoint(primary, "/feed"), endpoint(mirror, "/feed")],
        vec![endpoint(primary, "/asset")],
        FEED_BUDGET,
    )
    .unwrap()
}

fn primary(feed: Arc<Mutex<Vec<u8>>>, artifact: Arc<Mutex<Vec<u8>>>) -> TestServer {
    handler(move |path| match path {
        "/feed" => response(&feed.lock().unwrap()),
        "/asset" => artifact.lock().unwrap().clone(),
        _ => panic!("unexpected loopback path: {path}"),
    })
}

fn installed() -> StableVersion {
    "v0.9.12".parse().unwrap()
}

pub(super) fn test_candidate() -> VerifiedCandidate {
    let signs = Signs::new();
    let feed = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let authenticated = authenticate_feed(&feed, &signs.keys()).unwrap();
    evaluate(
        &[authenticated],
        &protocol::UpdateWatermark::default(),
        installed(),
        unix_utc().unwrap(),
    )
    .unwrap()
    .candidate
    .unwrap()
}

fn persist_retained(client: &AppUpdater, feeds: &[&[u8]], now: u64) -> Option<VerifiedCandidate> {
    let feeds: Vec<_> = feeds
        .iter()
        .map(|bytes| authenticate_feed(bytes, &client.keys).unwrap())
        .collect();
    client
        .store
        .update(true, |prior| {
            let decision = evaluate(&feeds, prior, installed(), now)?;
            Ok((decision.watermark, decision.candidate))
        })
        .unwrap()
}

#[test]
fn post_exit_never_initializes_an_absent_store() {
    let signs = Signs::new();
    let source = handler(|_| panic!("post-exit check must not contact a feed"));
    let user = tempdir().unwrap();
    let client = updater(signs.keys(), user.path(), &source, &source);
    let retained = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let check = || client.with_post_exit_authorization(&retained, installed(), |_| ());
    assert!(
        check().is_err(),
        "first use cannot be initialized from handoff"
    );
    assert!(!user.path().join("browser-harbor").exists());
    let now = unix_utc().unwrap();
    assert!(persist_retained(&client, &[&retained], now).is_some());
    let dir = user.path().join("browser-harbor/app-update");
    let marker = dir.join("watermark.initialized");
    let state = dir.join("watermark.json");
    let original_marker = fs::read(&marker).unwrap();
    fs::remove_file(&marker).unwrap();
    assert!(check().is_err());
    fs::write(&marker, b"corrupted marker").unwrap();
    assert!(check().is_err());
    fs::write(&marker, &original_marker).unwrap();
    let pending = dir.join("watermark.pending");
    fs::write(&pending, b"interrupted write").unwrap();
    assert!(check().is_err());
    fs::remove_file(&pending).unwrap();
    fs::remove_file(&state).unwrap();
    assert!(check().is_err());
    fs::write(&state, b"{}").unwrap();
    assert!(check().is_err());
    fs::remove_file(&state).unwrap();
    fs::remove_file(&marker).unwrap();
    assert!(
        check().is_err(),
        "loss of both required files is not first use"
    );
    assert!(!marker.exists() && !state.exists());
}

#[test]
fn post_exit_requires_the_same_persisted_authorization_lease_and_artifact() {
    let signs = Signs::new();
    let source = handler(|_| panic!("post-exit check must not contact a feed"));
    let user = tempdir().unwrap();
    let client = updater(signs.keys(), user.path(), &source, &source);
    let auth = signs.authorization(3, "v0.9.13");
    let now = unix_utc().unwrap();
    let retained = signs.feed_at(&auth, Some(4), now);
    let newer_lease = signs.feed_at(&auth, Some(5), now);
    let newer_auth = signs.feed(&signs.authorization(4, "v0.9.14"), Some(1));
    let same_bytes_new_auth = signs.feed(&signs.authorization(4, "v0.9.13"), Some(1));
    assert!(persist_retained(&client, &[&retained], now).is_some());
    let check = |feed: &[u8], at| {
        client.check_retained(
            feed,
            installed(),
            || Ok(at),
            |candidate| candidate.version(),
        )
    };
    assert_eq!(
        check(&retained, now + 1).unwrap(),
        "v0.9.13".parse().unwrap()
    );
    assert!(
        check(&newer_lease, now + 1).is_err(),
        "handoff cannot advance the lease"
    );
    assert!(
        check(&newer_auth, now + 1).is_err(),
        "handoff cannot advance the authorization"
    );
    assert!(
        check(&same_bytes_new_auth, now + 1).is_err(),
        "identical bytes do not substitute for matching authorization"
    );
    let renewal_conflict = signs.feed_at(&auth, Some(4), now + 1);
    assert!(
        check(&renewal_conflict, now + 1).is_err(),
        "equal lease counter with different signed digest"
    );
    let mut changed_auth = auth.clone();
    changed_auth["maxNotAfter"] = json!(now + 9_000);
    let auth_conflict = signs.feed_at(&changed_auth, Some(4), now);
    assert!(
        check(&auth_conflict, now + 1).is_err(),
        "equal authorization counter with different signed digest"
    );
    let state = user.path().join("browser-harbor/app-update/watermark.json");
    let saved = fs::read(&state).unwrap();
    let mut missing_artifact: Value = serde_json::from_slice(&saved).unwrap();
    missing_artifact["approved"] = Value::Null;
    fs::write(&state, serde_json::to_vec(&missing_artifact).unwrap()).unwrap();
    assert!(
        check(&retained, now + 1).is_err(),
        "must not infer the missing artifact floor"
    );
    fs::write(&state, &saved).unwrap();
    assert!(check(&retained, now + 1).is_ok());
    assert_eq!(
        fs::read(&state).unwrap(),
        saved,
        "post-exit check must not write state"
    );
    assert!(
        check(&retained, now - 1).is_err(),
        "handoff must honor clock floor"
    );
    assert!(
        check(&retained, now + 3600).is_err(),
        "expiry has no grace period"
    );
    assert!(
        client
            .check_retained(&retained, "v0.9.13".parse().unwrap(), || Ok(now), |_| ())
            .is_err()
    );
    let wrong_root = updater(Signs::new().keys(), user.path(), &source, &source);
    assert!(matches!(
        wrong_root.check_retained(&retained, installed(), || Ok(now), |_| ()),
        Err(AppUpdateError::Protocol(FeedError::AuthorizationSignature))
    ));
    assert!(persist_retained(&client, &[&newer_lease], now + 1).is_some());
    assert!(
        check(&retained, now + 1).is_err(),
        "persisted newer lease blocks replay"
    );
    assert!(check(&newer_lease, now + 1).is_ok());
    assert!(persist_retained(&client, &[&signs.disable(4)], now + 2).is_none());
    assert!(
        check(&newer_lease, now + 2).is_err(),
        "persisted withdrawal blocks replay"
    );
}

#[test]
fn post_exit_holds_the_same_lock_through_replacement() {
    let signs = Signs::new();
    let source = handler(|_| panic!("post-exit check must not contact a feed"));
    let user = tempdir().unwrap();
    let client = updater(signs.keys(), user.path(), &source, &source);
    let retained = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let now = unix_utc().unwrap();
    assert!(persist_retained(&client, &[&retained], now).is_some());
    let lock_path = user.path().join("browser-harbor/app-update/watermark.lock");
    let competitor = || {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap()
    };
    client
        .check_retained(
            &retained,
            installed(),
            || Ok(now),
            |_| {
                assert!(matches!(
                    competitor().try_lock(),
                    Err(fs::TryLockError::WouldBlock)
                ));
            },
        )
        .unwrap();
    assert!(competitor().try_lock().is_ok());
}

#[test]
fn post_exit_rechecks_future_and_conflicting_controls_at_persisted_counters() {
    let signs = Signs::new();
    let source = handler(|_| panic!("post-exit check must not contact a feed"));
    let user = tempdir().unwrap();
    let client = updater(signs.keys(), user.path(), &source, &source);
    let mut auth = signs.authorization(1, "v0.9.13");
    let now = unix_utc().unwrap();
    auth["issuedAt"] = json!(now + 600);
    let future = signs.feed_at(&auth, Some(1), now + 600);
    assert!(persist_retained(&client, &[&future], now).is_none());
    let check = |feed: &[u8], at| client.check_retained(feed, installed(), || Ok(at), |_| ());
    assert!(
        check(&future, now).is_err(),
        "future persisted counters are not an authorization"
    );
    assert!(
        check(&future, now + 600).is_err(),
        "becoming fresh cannot establish absent durable identity"
    );
    assert!(persist_retained(&client, &[&future], now + 600).is_some());
    let conflicting_lease = signs.feed_at(&auth, Some(1), now + 601);
    assert!(persist_retained(&client, &[&future, &conflicting_lease], now + 601).is_none());
    assert!(
        check(&future, now + 601).is_err(),
        "persisted lease equivocation cannot be healed by a single retained feed"
    );
}

#[tokio::test]
async fn wrong_digest_on_first_asset_falls_back_to_exact_signed_bytes() {
    let candidate = test_candidate();
    let request_order = Arc::new(Mutex::new(Vec::new()));
    let order = request_order.clone();
    let source = handler(move |path| {
        order.lock().unwrap().push(path.to_owned());
        match path {
            "/mirror" => response(&[b'x'; BYTES.len()]),
            "/primary" => response(BYTES),
            _ => panic!("unexpected loopback path: {path}"),
        }
    });
    let transport = Transport::fixture(
        [endpoint(&source, "/feed"), endpoint(&source, "/unused")],
        vec![endpoint(&source, "/mirror"), endpoint(&source, "/primary")],
        FEED_BUDGET,
    )
    .unwrap();
    let temp = tempdir().unwrap();
    let staged = transport
        .download(
            &candidate,
            &StagingArea::fixture(temp.path()),
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
    assert_eq!(*request_order.lock().unwrap(), ["/mirror", "/primary"]);
    assert_eq!(staged, temp.path().join(candidate.asset_name()));
    assert_eq!(fs::read(&staged).unwrap(), BYTES);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn faster_mirror_cannot_hide_signed_disable() {
    let signs = Signs::new();
    let older = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let disabled = signs.disable(2);
    let fast = handler(move |_| response(&older));
    let slow = handler(move |_| {
        thread::sleep(Duration::from_millis(120));
        response(&disabled)
    });
    let root = tempdir().unwrap();
    let client = updater(signs.keys(), root.path(), &slow, &fast);
    assert!(client.check(installed()).await.unwrap().is_none());
    let older = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let earlier = handler(move |_| response(&older));
    let later = updater(signs.keys(), root.path(), &earlier, &fast);
    assert!(
        later.check(installed()).await.unwrap().is_none(),
        "the blocked decision must outrank an older feed after restart"
    );
}

#[tokio::test]
async fn watermark_survives_exe_relocation_and_refuses_corruption() {
    let signs = Signs::new();
    let feed = Arc::new(Mutex::new(
        signs.feed(&signs.authorization(2, "v0.9.14"), Some(1)),
    ));
    let source = primary(feed.clone(), Arc::new(Mutex::new(response(BYTES))));
    let mirror = handler(|_| response(b"invalid"));
    let user = tempdir().unwrap();
    let app_locations = tempdir().unwrap();
    let original = app_locations.path().join("original.exe");
    fs::write(&original, BYTES).unwrap();
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(client.check(installed()).await.unwrap().is_some());
    drop(client);
    fs::rename(original, app_locations.path().join("moved.exe")).unwrap();
    *feed.lock().unwrap() = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(client.check(installed()).await.unwrap().is_none());
    let state_file = user.path().join("browser-harbor/app-update/watermark.json");
    fs::write(&state_file, b"{\"watermark\":").unwrap();
    assert!(matches!(
        client.check(installed()).await,
        Err(AppUpdateError::StateDecode { .. })
    ));
    assert_eq!(fs::read(&state_file).unwrap(), b"{\"watermark\":");
}

#[tokio::test]
async fn cancel_or_bad_hash_never_stages_exe() {
    let signs = Signs::new();
    let artifact = Arc::new(Mutex::new(response(BYTES)));
    let source = primary(
        Arc::new(Mutex::new(
            signs.feed(&signs.authorization(1, "v0.9.13"), Some(1)),
        )),
        artifact.clone(),
    );
    let mirror = handler(|_| response(b"invalid"));
    let user = tempdir().unwrap();
    let stage = tempdir().unwrap();
    let staging = StagingArea::fixture(stage.path());
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    let candidate = client.check(installed()).await.unwrap().unwrap();
    let cancel = AtomicBool::new(true);
    assert!(matches!(
        client.prepare(&candidate, &staging, &cancel).await,
        Err(AppUpdateError::Cancelled)
    ));
    cancel.store(false, Ordering::Relaxed);
    for bad in [response(&vec![b'x'; BYTES.len()]), response(b"short"),
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\nshort", BYTES.len()).into_bytes(),
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n", BYTES.len() + 1, "z".repeat(BYTES.len() + 1)).into_bytes()] {
        *artifact.lock().unwrap() = bad;
        assert!(client.prepare(&candidate, &staging, &cancel).await.is_err());
        assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0);
    }
    *artifact.lock().unwrap() = response(BYTES);
    let prepared = client.prepare(&candidate, &staging, &cancel).await.unwrap();
    assert_eq!(fs::read(prepared.staged_path()).unwrap(), BYTES);
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn redirect_not_allowlisted_is_rejected() {
    let signs = Signs::new();
    let good = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let visited = Arc::new(AtomicBool::new(false));
    let marker = visited.clone();
    let source = handler(move |path| {
        if path == "/feed" {
            b"HTTP/1.1 302 Found\r\nLocation: /different-route\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        } else {
            marker.store(true, Ordering::Relaxed);
            response(&good)
        }
    });
    let mirror = handler(|_| response(b"invalid"));
    let user = tempdir().unwrap();
    assert!(
        updater(signs.keys(), user.path(), &source, &mirror)
            .check(installed())
            .await
            .is_err()
    );
    assert!(!visited.load(Ordering::Relaxed));
}

#[tokio::test]
async fn confirmed_candidate_cannot_silently_change() {
    let signs = Signs::new();
    let authorization = signs.authorization(1, "v0.9.13");
    let feed = Arc::new(Mutex::new(signs.feed(&authorization, Some(1))));
    let older = feed.lock().unwrap().clone();
    let source = primary(feed.clone(), Arc::new(Mutex::new(response(BYTES))));
    let mirror = handler(move |_| response(&older));
    let user = tempdir().unwrap();
    let stage = tempdir().unwrap();
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    let candidate = client.check(installed()).await.unwrap().unwrap();
    let prepared = client
        .prepare(
            &candidate,
            &StagingArea::fixture(stage.path()),
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
    // A lease-only renewal is valid even while the other mirror is one lease behind.
    *feed.lock().unwrap() = signs.feed(&authorization, Some(2));
    let handoff = client.refresh_authorization(&prepared).await.unwrap();
    assert_eq!(handoff.staged_path(), prepared.staged_path());
    assert_ne!(handoff.candidate().signed_feed(), candidate.signed_feed());
    // Simultaneous same-byte reauthorization is still a new human approval.
    *feed.lock().unwrap() = signs.feed(&signs.authorization(2, "v0.9.13"), Some(1));
    assert!(matches!(
        client.refresh_authorization(&prepared).await,
        Err(AppUpdateError::AuthorizationChanged)
    ));
    // A newer authorization with a temporarily absent lease cannot fall back.
    *feed.lock().unwrap() = signs.feed(&signs.authorization(3, "v0.9.14"), None);
    assert!(matches!(
        client.refresh_authorization(&prepared).await,
        Err(AppUpdateError::AuthorizationUnavailable)
    ));
    *feed.lock().unwrap() = b"unavailable".to_vec();
    assert!(client.refresh_authorization(&prepared).await.is_err());
}

#[tokio::test]
async fn shared_deadline_includes_both_streamed_bodies() {
    let signs = Signs::new();
    let good = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let (headers_tx, headers_rx) = mpsc::sync_channel(1);
    let (finish_tx, finish_rx) = mpsc::sync_channel(1);
    let finish_rx = Mutex::new(finish_rx);
    let primary = TestServer::start(move |mut socket| {
        let _ = read_request(&mut socket).unwrap();
        write_all(
            &mut socket,
            b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{",
        )
        .unwrap();
        headers_tx.send(()).unwrap();
        let _ = finish_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5));
    })
    .unwrap();
    let headers_rx = Mutex::new(headers_rx);
    let mirror = handler(move |_| {
        headers_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        response(&good)
    });
    let root = tempdir().unwrap();
    let client = AppUpdater::fixture(
        signs.keys(),
        root.path(),
        [endpoint(&primary, "/feed"), endpoint(&mirror, "/feed")],
        vec![],
        Duration::from_millis(700),
    )
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), client.check(installed())).await;
    finish_tx.send(()).unwrap();
    assert!(result.unwrap().unwrap().is_some());
}

#[tokio::test]
async fn oversized_chunked_feed_is_rejected_before_body_finishes() {
    let signs = Signs::new();
    let (finish_tx, finish_rx) = mpsc::sync_channel(1);
    let finish_rx = Mutex::new(finish_rx);
    let source = TestServer::start(move |mut socket| {
        let _ = read_request(&mut socket).unwrap();
        let count = protocol::MAX_FEED_BYTES + 1;
        let payload = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{count:x}\r\n{}\r\n",
            "x".repeat(count)
        );
        write_all(&mut socket, payload.as_bytes()).unwrap();
        let _ = finish_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5));
    })
    .unwrap();
    let mirror = handler(|_| response(b"invalid"));
    let user = tempdir().unwrap();
    let result = updater(signs.keys(), user.path(), &source, &mirror)
        .check(installed())
        .await;
    finish_tx.send(()).unwrap();
    assert!(
        matches!(result, Err(AppUpdateError::NoAuthenticatedFeed { source: Some(source) })
        if matches!(*source, AppUpdateError::FeedTooLarge))
    );
}

#[tokio::test]
async fn cancellation_interrupts_stalled_artifact_body() {
    let signs = Signs::new();
    let feed = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Mutex::new(Some(started_tx));
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let release_rx = Mutex::new(release_rx);
    let source = TestServer::start(move |mut socket| {
        let request = read_request(&mut socket).unwrap();
        if request.starts_with(b"GET /feed ") {
            write_all(&mut socket, &response(&feed)).unwrap();
        } else {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", BYTES.len());
            write_all(&mut socket, head.as_bytes()).unwrap();
            write_all(&mut socket, &BYTES[..1]).unwrap();
            started_tx.lock().unwrap().take().unwrap().send(()).unwrap();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    })
    .unwrap();
    let mirror = handler(|_| response(b"invalid"));
    let user = tempdir().unwrap();
    let stage = tempdir().unwrap();
    let staging = StagingArea::fixture(stage.path());
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    let candidate = client.check(installed()).await.unwrap().unwrap();
    let cancel = AtomicBool::new(false);
    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(client.prepare(&candidate, &staging, &cancel), async {
            started_rx.await.unwrap();
            cancel.store(true, Ordering::Relaxed);
        })
    })
    .await
    .unwrap();
    release_tx.send(()).unwrap();
    assert!(matches!(result, Err(AppUpdateError::Cancelled)));
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0);
}

#[test]
fn independently_opened_state_stores_serialize_read_modify_write() {
    let temp = tempdir().unwrap();
    let first = StateStore::fixture(temp.path());
    let second = StateStore::fixture(temp.path());
    let signs = Signs::new();
    let feed = signs.disable(2);
    let keys = signs.keys();
    let overlap = Barrier::new(2);
    thread::scope(|scope| {
        let (release, held) = mpsc::sync_channel(0);
        let first = &first;
        let overlap = &overlap;
        let writer = scope.spawn(move || {
            first
                .update(false, |prior| {
                    assert_eq!(prior.authorization_revision(), None);
                    overlap.wait();
                    held.recv_timeout(Duration::from_secs(3)).unwrap();
                    let feed = authenticate_feed(&feed, &keys).unwrap();
                    let decision =
                        evaluate(&[feed], prior, installed(), unix_utc().unwrap()).unwrap();
                    Ok((decision.watermark, ()))
                })
                .unwrap();
        });
        overlap.wait();
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (observed_tx, observed_rx) = mpsc::sync_channel(1);
        let reader = scope.spawn(move || {
            entered_tx.send(()).unwrap();
            second
                .update(false, |prior| {
                    observed_tx.send(prior.authorization_revision()).unwrap();
                    Ok((prior.clone(), ()))
                })
                .unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            observed_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release.send(()).unwrap();
        assert_eq!(
            observed_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            Some(2)
        );
        writer.join().unwrap();
        reader.join().unwrap();
    });
    assert!(
        temp.path()
            .join("browser-harbor/app-update/watermark.lock")
            .is_file()
    );
}

#[tokio::test]
async fn initialized_store_refuses_missing_watermark_after_reopen() {
    let signs = Signs::new();
    let feed = Arc::new(Mutex::new(b"unavailable".to_vec()));
    let source = primary(feed.clone(), Arc::new(Mutex::new(response(BYTES))));
    let mirror = handler(|_| response(b"unavailable"));
    let user = tempdir().unwrap();
    let dir = user.path().join("browser-harbor/app-update");
    let state = dir.join("watermark.json");
    let marker = dir.join("watermark.initialized");
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(matches!(
        client.check(installed()).await,
        Err(AppUpdateError::NoAuthenticatedFeed { .. })
    ));
    assert!(!state.exists());
    assert!(!marker.exists());

    *feed.lock().unwrap() = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    assert!(
        client.check(installed()).await.unwrap().is_some(),
        "a genuinely fresh store must initialize"
    );
    drop(client);
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(client.check(installed()).await.unwrap().is_some());
    drop(client);

    fs::remove_file(&state).unwrap();
    let reopened = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(
        matches!(reopened.check(installed()).await, Err(AppUpdateError::InvalidState { path }) if path == state),
        "missing watermark in an initialized store must not authorize a candidate"
    );
    assert!(!state.exists());
    assert!(marker.is_file());
}

#[tokio::test]
async fn missing_or_malformed_init_marker_blocks_an_existing_watermark() {
    let signs = Signs::new();
    let authorization = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let source = primary(
        Arc::new(Mutex::new(authorization)),
        Arc::new(Mutex::new(response(BYTES))),
    );
    let mirror = handler(|_| response(b"unavailable"));
    let user = tempdir().unwrap();
    let dir = user.path().join("browser-harbor/app-update");
    let state = dir.join("watermark.json");
    let marker = dir.join("watermark.initialized");
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(client.check(installed()).await.unwrap().is_some());

    let original = fs::read(&state).unwrap();
    fs::write(&marker, b"interrupted marker").unwrap();
    assert!(
        matches!(client.check(installed()).await, Err(AppUpdateError::InvalidState { path }) if path == marker)
    );
    assert_eq!(fs::read(&marker).unwrap(), b"interrupted marker");
    fs::remove_file(&marker).unwrap();
    assert!(
        matches!(client.check(installed()).await, Err(AppUpdateError::InvalidState { path }) if path == marker)
    );
    assert!(!marker.exists());
    assert_eq!(fs::read(&state).unwrap(), original);
}

#[tokio::test]
async fn interrupted_first_marker_write_leaves_store_manual_only() {
    let signs = Signs::new();
    let authorization = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let source = primary(
        Arc::new(Mutex::new(authorization)),
        Arc::new(Mutex::new(response(BYTES))),
    );
    let mirror = handler(|_| response(b"unavailable"));
    let user = tempdir().unwrap();
    let dir = user.path().join("browser-harbor/app-update");
    fs::create_dir_all(&dir).unwrap();
    let pending = dir.join("watermark.initialized.pending");
    fs::write(&pending, b"incomplete").unwrap();
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(
        matches!(client.check(installed()).await, Err(AppUpdateError::InvalidState { path }) if path == pending)
    );
    assert_eq!(fs::read(&pending).unwrap(), b"incomplete");
    assert!(!dir.join("watermark.json").exists());
    assert!(!dir.join("watermark.initialized").exists());
}

#[tokio::test]
async fn pending_oversized_and_unwritable_state_never_release_candidate() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let signs = Signs::new();
    let authorization = signs.feed(&signs.authorization(1, "v0.9.13"), Some(1));
    let source = primary(
        Arc::new(Mutex::new(authorization)),
        Arc::new(Mutex::new(response(BYTES))),
    );
    let mirror = handler(|_| response(b"invalid"));
    let user = tempdir().unwrap();
    let directory = user.path().join("browser-harbor/app-update");
    let state = directory.join("watermark.json");
    let pending = directory.join("watermark.pending");
    let client = updater(signs.keys(), user.path(), &source, &mirror);
    assert!(client.check(installed()).await.unwrap().is_some());
    let original = fs::read(&state).unwrap();
    assert!(!pending.exists());
    // This handle allows reading old state but forbids replacement on Windows.
    // Use the same feed to cover checks with no change to the persisted counters.
    let occupied = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&state)
        .unwrap();
    assert!(matches!(
        client.check(installed()).await,
        Err(AppUpdateError::Io { .. })
    ));
    drop(occupied);
    assert_eq!(fs::read(&state).unwrap(), original);
    assert!(pending.exists());
    assert!(matches!(
        client.check(installed()).await,
        Err(AppUpdateError::InvalidState { .. })
    ));
    fs::remove_file(pending).unwrap();
    fs::write(state, vec![b' '; 16 * 1024]).unwrap();
    assert!(matches!(
        client.check(installed()).await,
        Err(AppUpdateError::InvalidState { .. })
    ));
}
