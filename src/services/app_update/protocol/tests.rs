use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use rand_core::OsRng;
use serde_json::{Value, json};

const NOW: u64 = 1_798_156_800;
const DAY: u64 = 86_400;
const HASH_A: &str = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
const HASH_B: &str = "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890";

struct Fixture {
    key: SigningKey,
    keys: UpdateKeys,
}

impl Fixture {
    fn new() -> Self {
        let key = SigningKey::generate(&mut OsRng);
        let keys = UpdateKeys::new(key.verifying_key()).unwrap();
        Self { key, keys }
    }

    fn signed(&self, payload: &Value, domain: &[u8]) -> Vec<u8> {
        let payload = serde_json::to_vec(payload).unwrap();
        let mut message = Vec::from(domain);
        message.extend_from_slice(&payload);
        let signature = self.key.sign(&message).to_bytes();
        serde_json::to_vec(&json!({
            "authorization": {
                "payload": STANDARD.encode(&payload),
                "signature": STANDARD.encode(signature),
            }
        }))
        .unwrap()
    }

    fn pack(&self, payload: &Value) -> Vec<u8> {
        self.signed(payload, AUTHORIZATION_DOMAIN)
    }

    fn decide(&self, inputs: &[Vec<u8>], prior: &UpdateWatermark, now: u64) -> FeedDecision {
        let feeds: Vec<_> = inputs
            .iter()
            .filter_map(|bytes| authenticate_feed(bytes, &self.keys).ok())
            .collect();
        evaluate(&feeds, prior, "v0.9.12".parse().unwrap(), now).unwrap()
    }
}

fn authorization(revision: u64, version: &str, sha: &str) -> Value {
    json!({
        "schema": 1, "product": "browser-harbor", "channel": "stable", "platform": "windows-x64",
        "revision": revision, "issuedAt": NOW - 2 * DAY, "status": "enabled",
        "maxVersion": version, "maxNotAfter": NOW + 30 * DAY,
        "artifact": {
            "version": version,
            "name": format!("BrowserHarbor-{}-x64.exe", version.trim_start_matches('v')),
            "size": 1024,
            "sha256": sha
        }
    })
}

fn disabled(revision: u64) -> Value {
    json!({
        "schema": 1, "product": "browser-harbor", "channel": "stable", "platform": "windows-x64",
        "revision": revision, "issuedAt": NOW - 2 * DAY, "status": "disabled",
        "maxVersion": "v0.9.13"
    })
}

#[test]
fn valid_authorization_yields_candidate_and_persists_watermark() {
    let fixture = Fixture::new();
    let feed = fixture.pack(&authorization(1, "v0.9.13", HASH_A));
    let decision = fixture.decide(
        std::slice::from_ref(&feed),
        &UpdateWatermark::default(),
        NOW,
    );
    assert!(decision.block.is_none());
    let candidate = decision.candidate.expect("candidate");
    assert_eq!(candidate.version(), "v0.9.13".parse().unwrap());
    assert_eq!(candidate.asset_name(), "BrowserHarbor-0.9.13-x64.exe");
    assert_eq!(candidate.size(), 1024);
    assert_eq!(decision.watermark.authorization_revision(), Some(1));
    let saved = serde_json::to_vec(&decision.watermark).unwrap();
    let loaded: UpdateWatermark = serde_json::from_slice(&saved).unwrap();
    assert_eq!(loaded, decision.watermark);

    let authenticated = authenticate_feed(
        &fixture.pack(&authorization(1, "v0.9.13", HASH_A)),
        &fixture.keys,
    )
    .unwrap();
    let same = evaluate(
        &[authenticated],
        &decision.watermark,
        "v0.9.13".parse().unwrap(),
        NOW + 1,
    )
    .unwrap();
    assert!(same.candidate.is_none());
    assert_eq!(same.block, Some(FeedBlock::NotNewer));
}

#[test]
fn expired_not_yet_valid_and_clock_rollback_are_reported() {
    let fixture = Fixture::new();
    let feed = fixture.pack(&authorization(1, "v0.9.13", HASH_A));
    let expired = fixture.decide(
        std::slice::from_ref(&feed),
        &UpdateWatermark::default(),
        NOW + 31 * DAY,
    );
    assert_eq!(expired.block, Some(FeedBlock::AuthorizationExpired));
    let early = fixture.decide(
        std::slice::from_ref(&feed),
        &UpdateWatermark::default(),
        NOW - 2 * DAY - ISSUANCE_TOLERANCE - 1,
    );
    assert_eq!(early.block, Some(FeedBlock::AuthorizationNotYetValid));

    let first = fixture.decide(
        std::slice::from_ref(&feed),
        &UpdateWatermark::default(),
        NOW,
    );
    let rollback = fixture.decide(std::slice::from_ref(&feed), &first.watermark, NOW - 1);
    assert_eq!(rollback.block, Some(FeedBlock::ClockRollback));
}

#[test]
fn revision_replay_and_same_revision_conflict_block() {
    let fixture = Fixture::new();
    let first = fixture.pack(&authorization(2, "v0.9.13", HASH_A));
    let prior = fixture
        .decide(
            std::slice::from_ref(&first),
            &UpdateWatermark::default(),
            NOW,
        )
        .watermark;
    let replay = fixture.decide(
        &[fixture.pack(&authorization(1, "v0.9.13", HASH_A))],
        &prior,
        NOW,
    );
    assert_eq!(replay.block, Some(FeedBlock::AuthorizationReplay));

    let conflicting = fixture.pack(&authorization(2, "v0.9.13", HASH_B));
    let conflict = fixture.decide(&[first, conflicting], &UpdateWatermark::default(), NOW);
    assert_eq!(conflict.block, Some(FeedBlock::AuthorizationConflict));
}

#[test]
fn disabled_revokes_sets_floor_and_blocks_same_version() {
    let fixture = Fixture::new();
    let prior = fixture
        .decide(
            &[fixture.pack(&authorization(1, "v0.9.13", HASH_A))],
            &UpdateWatermark::default(),
            NOW,
        )
        .watermark;
    let disabled_decision = fixture.decide(&[fixture.pack(&disabled(2))], &prior, NOW);
    assert_eq!(disabled_decision.block, Some(FeedBlock::Disabled));
    assert!(disabled_decision.candidate.is_none());

    let blocked = fixture.decide(
        &[fixture.pack(&authorization(3, "v0.9.13", HASH_A))],
        &disabled_decision.watermark,
        NOW,
    );
    assert_eq!(blocked.block, Some(FeedBlock::VersionRegressed));
    let allowed = fixture.decide(
        &[fixture.pack(&authorization(4, "v0.9.14", HASH_A))],
        &disabled_decision.watermark,
        NOW,
    );
    assert_eq!(
        allowed.candidate.expect("newer version").version(),
        "v0.9.14".parse().unwrap()
    );
}

#[test]
fn same_version_with_different_artifact_is_rejected() {
    let fixture = Fixture::new();
    let prior = fixture
        .decide(
            &[fixture.pack(&authorization(1, "v0.9.13", HASH_A))],
            &UpdateWatermark::default(),
            NOW,
        )
        .watermark;
    let decision = fixture.decide(
        &[fixture.pack(&authorization(2, "v0.9.13", HASH_B))],
        &prior,
        NOW,
    );
    assert_eq!(decision.block, Some(FeedBlock::ArtifactConflict));
}

#[test]
fn strict_operator_verification_rejects_extra_fields_and_tampering() {
    let fixture = Fixture::new();
    let feed = fixture.pack(&authorization(1, "v0.9.13", HASH_A));
    let verified = verify_feed_strict(&feed, &fixture.keys).unwrap();
    assert_eq!(verified.authorization().revision(), 1);
    let OperatorStatus::Enabled {
        artifact,
        max_not_after,
    } = verified.authorization().status()
    else {
        panic!("expected enabled authorization");
    };
    assert_eq!(artifact.name(), "BrowserHarbor-0.9.13-x64.exe");
    assert_eq!(*max_not_after, NOW + 30 * DAY);

    let text = String::from_utf8(feed.clone()).unwrap();
    let with_lease = text.replacen("}}", "},\"lease\":null}", 1);
    assert_eq!(
        verify_feed_strict(with_lease.as_bytes(), &fixture.keys).unwrap_err(),
        OperatorFeedError::EnvelopeShape
    );
    let other = SigningKey::generate(&mut OsRng);
    let other_keys = UpdateKeys::new(other.verifying_key()).unwrap();
    assert_eq!(
        verify_feed_strict(&feed, &other_keys).unwrap_err(),
        OperatorFeedError::AuthorizationSignature
    );
    let mut tampered = feed;
    let start = String::from_utf8(tampered.clone())
        .unwrap()
        .find("\"payload\":\"")
        .unwrap()
        + 11;
    tampered[start] = if tampered[start] == b'A' { b'B' } else { b'A' };
    assert!(verify_feed_strict(&tampered, &fixture.keys).is_err());
}

#[test]
fn malformed_and_wrong_domain_inputs_are_rejected() {
    let fixture = Fixture::new();
    assert!(matches!(
        authenticate_feed(b"{}", &fixture.keys),
        Err(FeedError::Envelope(_))
    ));
    assert!(
        authenticate_feed(
            &fixture.pack(&authorization(1, "v0.9.13", HASH_A)),
            &fixture.keys
        )
        .is_ok()
    );
    let wrong_domain = fixture.signed(&authorization(1, "v0.9.13", HASH_A), b"wrong-domain");
    assert!(matches!(
        authenticate_feed(&wrong_domain, &fixture.keys),
        Err(FeedError::AuthorizationSignature)
    ));
    let mut feed = fixture.pack(&authorization(1, "v0.9.13", HASH_A));
    feed.extend_from_slice(b"x");
    assert!(verify_feed_strict(&feed, &fixture.keys).is_err());
}

#[test]
fn watermark_rejects_inconsistent_legacy_shapes() {
    let legacy = json!({
        "authorization": null,
        "lease": null,
        "approved": null,
        "withdrawnThrough": null,
        "latestUtc": null
    });
    assert!(serde_json::from_value::<UpdateWatermark>(legacy).is_err());
    let approved_without_clock = json!({
        "authorization": {"counter": 1, "digest": [1, 1, 1]},
        "approved": {"version": "v0.9.13", "identity": null, "ambiguous": false, "revision": 1},
        "withdrawnThrough": "v0.9.13",
        "latestUtc": null
    });
    assert!(serde_json::from_value::<UpdateWatermark>(approved_without_clock).is_err());
}
