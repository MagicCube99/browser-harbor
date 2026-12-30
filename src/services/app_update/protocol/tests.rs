use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use rand_core::OsRng;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[path = "review_tests.rs"]
mod review_tests;

const NOW: u64 = 1_798_156_800;
const DAY: u64 = 86_400;
const AUTH: &[u8] = b"BrowserHarbor.app-update.authorization.v1\0";
const LEASE: &[u8] = b"BrowserHarbor.app-update.lease.v1\0";
const HASH: &str = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

struct Fixture {
    auth: SigningKey,
    renewal: SigningKey,
    keys: UpdateKeys,
}

impl Fixture {
    fn new() -> Self {
        let auth = SigningKey::generate(&mut OsRng);
        let renewal = loop {
            let key = SigningKey::generate(&mut OsRng);
            if key.verifying_key() != auth.verifying_key() {
                break key;
            }
        };
        let keys = UpdateKeys::new(auth.verifying_key(), renewal.verifying_key()).unwrap();
        Self {
            auth,
            renewal,
            keys,
        }
    }

    fn pack(&self, auth: &Value, lease: Option<Value>) -> Vec<u8> {
        feed(&sign(&self.auth, AUTH, &serialize(auth)), lease)
    }

    fn pack_valid(&self, auth: &Value, sequence: u64) -> Vec<u8> {
        self.pack(auth, Some(self.signed_lease(&lease(auth, sequence))))
    }

    fn signed_lease(&self, payload: &Value) -> Value {
        sign(&self.renewal, LEASE, &serialize(payload))
    }

    fn decide(&self, inputs: &[Vec<u8>], prior: &UpdateWatermark, now: u64) -> FeedDecision {
        // The caller may discard unauthenticated hosts. Authenticated but unsupported
        // authorization must survive this exact aggregation pattern.
        let feeds: Vec<_> = inputs
            .iter()
            .filter_map(|bytes| authenticate_feed(bytes, &self.keys).ok())
            .collect();
        evaluate(&feeds, prior, "v0.9.12".parse().unwrap(), now).unwrap()
    }
}

fn authorization(revision: u64, version: &str) -> Value {
    json!({
        "schema": 1, "product": "browser-harbor", "channel": "stable", "platform": "windows-x64",
        "revision": revision, "issuedAt": NOW - 2 * DAY, "status": "enabled",
        "maxVersion": version, "maxNotAfter": NOW + 30 * DAY,
        "artifact": { "version": version, "name": format!("BrowserHarbor-{}-x64.exe", version.trim_start_matches('v')),
            "size": 1024, "sha256": HASH }
    })
}

fn disabled(revision: u64) -> Value {
    json!({"schema": 1, "product": "browser-harbor", "channel": "stable",
        "platform": "windows-x64", "revision": revision, "issuedAt": NOW - 2 * DAY,
        "status": "disabled", "maxVersion": "v0.9.13"})
}

fn lease(auth: &Value, sequence: u64) -> Value {
    json!({"schema": 1, "authorizationRevision": auth["revision"],
        "authorizationSha256": hex::encode(Sha256::digest(serialize(auth))),
        "sequence": sequence, "issuedAt": NOW - DAY, "expiresAt": NOW + DAY})
}

fn serialize(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn sign(key: &SigningKey, domain: &[u8], payload: &[u8]) -> Value {
    let signature = key.sign(&[domain, payload].concat());
    json!({"payload": STANDARD.encode(payload), "signature": STANDARD.encode(signature.to_bytes())})
}

fn feed(auth: &Value, lease: Option<Value>) -> Vec<u8> {
    serialize(&json!({"authorization": auth, "lease": lease}))
}

fn blocked(decision: &FeedDecision, reason: FeedBlock, revision: Option<u64>) {
    assert!(decision.candidate.is_none());
    assert_eq!(decision.block, Some(reason));
    assert_eq!(decision.watermark.authorization_revision(), revision);
}

#[test]
fn valid_candidate_has_exact_asset_identity() {
    let fixture = Fixture::new();
    let auth = authorization(1, "v0.9.13");
    let decision = fixture.decide(
        &[fixture.pack_valid(&auth, 2)],
        &UpdateWatermark::default(),
        NOW,
    );
    let candidate = decision.candidate.expect("valid signed update");
    assert_eq!(candidate.version(), "v0.9.13".parse().unwrap());
    assert_eq!(candidate.asset_name(), "BrowserHarbor-0.9.13-x64.exe");
    assert_eq!(candidate.size(), 1024);
    assert_eq!(&hex::encode(candidate.sha256()), HASH);
    assert_eq!(decision.block, None);
    assert_eq!(decision.watermark.authorization_revision(), Some(1));
    assert_eq!(decision.watermark.lease_sequence(), Some(2));
}

#[test]
fn signed_disable_beats_older_fresh_lease() {
    let fixture = Fixture::new();
    let old = fixture.pack_valid(&authorization(1, "v0.9.13"), 99);
    let stop = disabled(2);
    for appended in [None, Some(fixture.signed_lease(&lease(&stop, 1)))] {
        let expected = if appended.is_some() {
            FeedBlock::UnsupportedAuthorization
        } else {
            FeedBlock::Disabled
        };
        let decision = fixture.decide(
            &[old.clone(), fixture.pack(&stop, appended)],
            &UpdateWatermark::default(),
            NOW,
        );
        blocked(&decision, expected, Some(2));
        blocked(
            &fixture.decide(std::slice::from_ref(&old), &decision.watermark, NOW),
            FeedBlock::AuthorizationReplay,
            Some(2),
        );
    }
}

#[test]
fn new_authorization_without_lease_blocks_old() {
    let fixture = Fixture::new();
    let old = fixture.pack_valid(&authorization(1, "v0.9.13"), 5);
    let new = authorization(2, "v0.9.14");
    for (wire_lease, reason) in [
        (None, FeedBlock::NoLease),
        (
            Some(json!([1, 2, 3])),
            FeedBlock::InvalidLease(LeaseIssue::Malformed),
        ),
        (
            Some(json!({"payload": "!", "signature": "!"})),
            FeedBlock::InvalidLease(LeaseIssue::Encoding),
        ),
        (
            Some(sign(&fixture.auth, LEASE, &serialize(&lease(&new, 6)))),
            FeedBlock::InvalidLease(LeaseIssue::Signature),
        ),
    ] {
        let decision = fixture.decide(
            &[fixture.pack(&new, wire_lease), old.clone()],
            &UpdateWatermark::default(),
            NOW,
        );
        blocked(&decision, reason, Some(2));
        assert_eq!(decision.watermark.lease_sequence(), None);
        blocked(
            &fixture.decide(std::slice::from_ref(&old), &decision.watermark, NOW),
            FeedBlock::AuthorizationReplay,
            Some(2),
        );
    }
}

#[test]
fn renewal_key_cannot_change_artifact() {
    let fixture = Fixture::new();
    let auth = authorization(1, "v0.9.13");
    let signed = fixture.pack_valid(&auth, 1);
    let mut altered = auth.clone();
    altered["revision"] = json!(100);
    altered["artifact"]["size"] = json!(9999);
    let forged = feed(
        &sign(&fixture.renewal, AUTH, &serialize(&altered)),
        Some(fixture.signed_lease(&lease(&altered, 100))),
    );
    assert!(matches!(
        authenticate_feed(&forged, &fixture.keys),
        Err(FeedError::AuthorizationSignature)
    ));
    let decision = fixture.decide(&[forged, signed], &UpdateWatermark::default(), NOW);
    assert_eq!(decision.watermark.authorization_revision(), Some(1));
    assert_eq!(decision.candidate.unwrap().size(), 1024);
    let unbound = fixture.pack(&auth, Some(fixture.signed_lease(&lease(&altered, 100))));
    blocked(
        &fixture.decide(&[unbound], &decision.watermark, NOW),
        FeedBlock::InvalidLease(LeaseIssue::Binding),
        Some(1),
    );
    assert!(matches!(
        UpdateKeys::new(fixture.auth.verifying_key(), fixture.auth.verifying_key()),
        Err(FeedError::InvalidKeys)
    ));
}

#[test]
fn expired_lease_does_not_revive_old_authorization() {
    let fixture = Fixture::new();
    let old = fixture.pack_valid(&authorization(1, "v0.9.13"), 100);
    let auth = authorization(2, "v0.9.14");
    let mut expired = lease(&auth, 3);
    expired["expiresAt"] = json!(NOW); // exact equality: no expiry grace
    let new = fixture.pack(&auth, Some(fixture.signed_lease(&expired)));
    let fresh_lower_seq = fixture.pack_valid(&auth, 2);
    let decision = fixture.decide(
        &[old, new, fresh_lower_seq.clone()],
        &UpdateWatermark::default(),
        NOW,
    );
    blocked(&decision, FeedBlock::LeaseExpired, Some(2));
    assert_eq!(decision.watermark.lease_sequence(), Some(3));
    let replay = fixture.decide(&[fresh_lower_seq], &decision.watermark, NOW);
    blocked(&replay, FeedBlock::LeaseReplay, Some(2));
    assert_eq!(replay.watermark, decision.watermark);
}

#[test]
fn equal_signed_counters_with_different_payload_stop() {
    let fixture = Fixture::new();
    let auth = authorization(4, "v0.9.13");
    let mut different = auth.clone();
    different["issuedAt"] = json!(NOW - 3 * DAY);
    let a = fixture.pack_valid(&auth, 1);
    let b = fixture.pack_valid(&different, 99);
    for inputs in [[a.clone(), b.clone()], [b.clone(), a.clone()]] {
        let conflict = fixture.decide(&inputs, &UpdateWatermark::default(), NOW);
        blocked(&conflict, FeedBlock::AuthorizationConflict, Some(4));
        let state =
            serde_json::from_slice(&serde_json::to_vec(&conflict.watermark).unwrap()).unwrap();
        blocked(
            &fixture.decide(std::slice::from_ref(&a), &state, NOW),
            FeedBlock::AuthorizationConflict,
            Some(4),
        );
        let higher = fixture.pack_valid(&authorization(5, "v0.9.14"), 1);
        assert!(fixture.decide(&[higher], &state, NOW).candidate.is_some());
    }
    let mut other_lease = lease(&auth, 1);
    other_lease["expiresAt"] = json!(NOW + 42);
    let b = fixture.pack(&auth, Some(fixture.signed_lease(&other_lease)));
    let seen = fixture.decide(std::slice::from_ref(&a), &UpdateWatermark::default(), NOW);
    for inputs in [
        vec![a.clone(), b.clone()],
        vec![b.clone(), a.clone()],
        vec![b],
    ] {
        let conflict = fixture.decide(&inputs, &seen.watermark, NOW);
        blocked(&conflict, FeedBlock::LeaseConflict, Some(4));
        assert_eq!(conflict.watermark.lease_sequence(), Some(1));
        blocked(
            &fixture.decide(std::slice::from_ref(&a), &conflict.watermark, NOW),
            FeedBlock::LeaseConflict,
            Some(4),
        );
        assert!(
            fixture
                .decide(&[fixture.pack_valid(&auth, 2)], &conflict.watermark, NOW)
                .candidate
                .is_some()
        );
    }
}

#[test]
fn signed_future_schema_blocks_install() {
    let fixture = Fixture::new();
    let old = fixture.pack_valid(&authorization(1, "v0.9.13"), 1);
    let mut future = authorization(2, "v0.9.14");
    future["schema"] = json!(2);
    let f = fixture.pack(&future, Some(json!(false)));
    assert!(
        authenticate_feed(&f, &fixture.keys).is_ok(),
        "authenticated blockers are not discardable host errors"
    );
    let decision = fixture.decide(&[old.clone(), f], &UpdateWatermark::default(), NOW);
    blocked(&decision, FeedBlock::UnsupportedAuthorization, Some(2));
    blocked(
        &fixture.decide(std::slice::from_ref(&old), &decision.watermark, NOW),
        FeedBlock::AuthorizationReplay,
        Some(2),
    );
    let unparsable = feed(&sign(&fixture.auth, AUTH, b"not JSON"), None);
    blocked(
        &fixture.decide(&[old, unparsable], &UpdateWatermark::default(), NOW),
        FeedBlock::UnsupportedAuthorization,
        Some(1),
    );
}

#[test]
fn invalid_signatures_wrong_domain_and_oversized_inputs_are_discarded() {
    let fixture = Fixture::new();
    let auth = authorization(999, "v0.9.14");
    let payload = serialize(&auth);
    let wrong_domain = feed(&sign(&fixture.auth, LEASE, &payload), None);
    let mut tampered = sign(&fixture.auth, AUTH, &payload);
    tampered["payload"] = json!(STANDARD.encode(serialize(&authorization(1000, "v0.9.14"))));
    let tampered = feed(&tampered, None);
    for bytes in [&wrong_domain, &tampered] {
        assert!(matches!(
            authenticate_feed(bytes, &fixture.keys),
            Err(FeedError::AuthorizationSignature)
        ));
    }
    let too_large = vec![b' '; MAX_FEED_BYTES + 1];
    assert!(matches!(
        authenticate_feed(&too_large, &fixture.keys),
        Err(FeedError::TooLarge)
    ));
    let mut short_sig = sign(&fixture.auth, AUTH, &payload);
    short_sig["signature"] = json!(STANDARD.encode([0; 63]));
    assert!(matches!(
        authenticate_feed(&feed(&short_sig, None), &fixture.keys),
        Err(FeedError::AuthorizationEncoding)
    ));
    let valid = fixture.pack_valid(&authorization(1, "v0.9.13"), 1);
    let decision = fixture.decide(
        &[valid, wrong_domain, tampered, too_large],
        &UpdateWatermark::default(),
        NOW,
    );
    assert!(decision.candidate.is_some());
    assert_eq!(decision.watermark.authorization_revision(), Some(1));
}

#[test]
fn wrong_target_and_duplicate_fields_fail_closed() {
    let fixture = Fixture::new();
    let old = fixture.pack_valid(&authorization(1, "v0.9.13"), 1);
    let auth = authorization(2, "v0.9.14");
    for (key, value) in [
        ("product", "other"),
        ("channel", "beta"),
        ("platform", "windows-arm64"),
    ] {
        let mut wrong = auth.clone();
        wrong[key] = json!(value);
        let decision = fixture.decide(
            &[old.clone(), fixture.pack_valid(&wrong, 1)],
            &UpdateWatermark::default(),
            NOW,
        );
        blocked(&decision, FeedBlock::UnsupportedAuthorization, Some(2));
    }
    let duplicate = format!("{{\"status\":\"disabled\",{}", &auth.to_string()[1..]);
    let higher = feed(&sign(&fixture.auth, AUTH, duplicate.as_bytes()), None);
    blocked(
        &fixture.decide(&[old.clone(), higher], &UpdateWatermark::default(), NOW),
        FeedBlock::UnsupportedAuthorization,
        Some(2),
    );
    let envelope = sign(&fixture.auth, AUTH, &serialize(&auth));
    let duplicate = format!(r#"{{"authorization":{envelope},"authorization":{envelope}}}"#);
    assert!(matches!(
        authenticate_feed(duplicate.as_bytes(), &fixture.keys),
        Err(FeedError::Envelope(_))
    ));
    let signed_lease = fixture.signed_lease(&lease(&auth, 1));
    let duplicate =
        format!(r#"{{"authorization":{envelope},"lease":{signed_lease},"lease":{signed_lease}}}"#);
    blocked(
        &fixture.decide(
            &[old.clone(), duplicate.into_bytes()],
            &UpdateWatermark::default(),
            NOW,
        ),
        FeedBlock::InvalidLease(LeaseIssue::Malformed),
        Some(2),
    );
    let duplicate = format!(
        r#"{{"authorization":{envelope},"lease":{{"payload":"duplicate",{} }}"#,
        &signed_lease.to_string()[1..]
    );
    blocked(
        &fixture.decide(
            &[old, duplicate.into_bytes()],
            &UpdateWatermark::default(),
            NOW,
        ),
        FeedBlock::InvalidLease(LeaseIssue::Malformed),
        Some(2),
    );
}

#[test]
fn time_limits_and_future_issuance_are_exact() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let mut auth = authorization(1, "v0.9.13");
    auth["issuedAt"] = json!(NOW + 300);
    auth["maxNotAfter"] = json!(NOW + 300 + 365 * DAY);
    let mut renewal = lease(&auth, 1);
    renewal["issuedAt"] = json!(NOW + 300);
    renewal["expiresAt"] = json!(NOW + 300 + 14 * DAY);
    let check = |auth: &Value, renewal: &Value| {
        fixture.decide(
            &[fixture.pack(auth, Some(fixture.signed_lease(renewal)))],
            &prior,
            NOW,
        )
    };
    assert!(check(&auth, &renewal).candidate.is_some());
    renewal["expiresAt"] = json!(NOW + 301 + 14 * DAY);
    blocked(
        &check(&auth, &renewal),
        FeedBlock::InvalidLease(LeaseIssue::Policy),
        Some(1),
    );
    renewal["issuedAt"] = json!(NOW + 301);
    blocked(
        &check(&auth, &renewal),
        FeedBlock::LeaseNotYetValid,
        Some(1),
    );
    auth["issuedAt"] = json!(NOW + 301);
    blocked(
        &check(&auth, &renewal),
        FeedBlock::AuthorizationNotYetValid,
        Some(1),
    );
    auth["issuedAt"] = json!(NOW + 299);
    blocked(
        &check(&auth, &renewal),
        FeedBlock::UnsupportedAuthorization,
        Some(1),
    );
    auth["issuedAt"] = json!(NOW - DAY);
    auth["maxNotAfter"] = json!(NOW);
    blocked(
        &check(&auth, &renewal),
        FeedBlock::AuthorizationExpired,
        Some(1),
    );
    auth["maxNotAfter"] = json!(NOW + 600);
    let mut renewal = lease(&auth, 1);
    renewal["expiresAt"] = json!(NOW + 601);
    blocked(
        &check(&auth, &renewal),
        FeedBlock::InvalidLease(LeaseIssue::Policy),
        Some(1),
    );
    auth["issuedAt"] = json!(253_402_300_800_u64);
    blocked(
        &check(&auth, &renewal),
        FeedBlock::UnsupportedAuthorization,
        Some(1),
    );
}

#[test]
fn versions_artifact_limits_and_same_version_changes() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    for bad in [
        "0.9.13",
        "v00.9.13",
        "v0.9.013",
        "v0.9.13-rc1",
        "v0.9.13+meta",
        "v0.9.13.0",
        "v+0.9.13",
        "v0.9.18446744073709551616",
    ] {
        assert!(bad.parse::<StableVersion>().is_err(), "accepted {bad}");
    }
    assert!("v0.10.0".parse::<StableVersion>().unwrap() > "v0.9.99".parse().unwrap());
    let old = fixture.pack_valid(&authorization(1, "v0.9.12"), 1);
    blocked(
        &fixture.decide(&[old], &prior, NOW),
        FeedBlock::NotNewer,
        Some(1),
    );
    let mut auth = authorization(1, "v0.9.13");
    for (key, value) in [
        ("size", json!(0)),
        ("size", json!(MAX_ARTIFACT_BYTES + 1)),
        ("sha256", json!(HASH.to_uppercase())),
        ("name", json!("../other.exe")),
        ("name", json!("BrowserHarbor-v0.9.13-x64.exe")),
        ("url", json!("https://invalid.example/")),
    ] {
        let mut invalid = auth.clone();
        invalid["artifact"][key] = value;
        blocked(
            &fixture.decide(&[fixture.pack_valid(&invalid, 1)], &prior, NOW),
            FeedBlock::UnsupportedAuthorization,
            Some(1),
        );
    }
    auth["artifact"]["size"] = json!(MAX_ARTIFACT_BYTES);
    let first = fixture.pack(&auth, None); // identity still survives missing lease
    let observed = fixture.decide(std::slice::from_ref(&first), &prior, NOW);
    blocked(&observed, FeedBlock::NoLease, Some(1));
    auth["revision"] = json!(2);
    assert!(
        fixture
            .decide(&[fixture.pack_valid(&auth, 1)], &observed.watermark, NOW)
            .candidate
            .is_some()
    );
    let mut swapped = auth;
    swapped["artifact"]["sha256"] = json!("f".repeat(64));
    for (inputs, state) in [
        (vec![fixture.pack_valid(&swapped, 1)], observed.watermark),
        (vec![fixture.pack_valid(&swapped, 1), first], prior),
    ] {
        let changed = fixture.decide(&inputs, &state, NOW);
        blocked(&changed, FeedBlock::ArtifactConflict, Some(2));
        let downgrade = fixture.pack_valid(&authorization(3, "v0.9.12"), 1);
        blocked(
            &fixture.decide(&[downgrade], &changed.watermark, NOW),
            FeedBlock::VersionRegressed,
            Some(3),
        );
    }
}

#[test]
fn wire_objects_cannot_be_replaced_by_positional_arrays() {
    let fixture = Fixture::new();
    let auth = authorization(2, "v0.9.13");
    let signed = sign(&fixture.auth, AUTH, &serialize(&auth));
    assert!(matches!(
        authenticate_feed(
            &feed(&json!([signed["payload"], signed["signature"]]), None),
            &fixture.keys
        ),
        Err(FeedError::Envelope(_)),
    ));
    let renewal = fixture.signed_lease(&lease(&auth, 1));
    blocked(
        &fixture.decide(
            &[fixture.pack(
                &auth,
                Some(json!([renewal["payload"], renewal["signature"]])),
            )],
            &UpdateWatermark::default(),
            NOW,
        ),
        FeedBlock::InvalidLease(LeaseIssue::Malformed),
        Some(2),
    );
    let mut array_artifact = auth.clone();
    let artifact = &auth["artifact"];
    array_artifact["artifact"] = json!([
        artifact["version"],
        artifact["name"],
        artifact["size"],
        artifact["sha256"]
    ]);
    blocked(
        &fixture.decide(
            &[fixture.pack_valid(&array_artifact, 1)],
            &UpdateWatermark::default(),
            NOW,
        ),
        FeedBlock::UnsupportedAuthorization,
        Some(2),
    );
    let top_level_array = json!([
        1,
        "browser-harbor",
        "stable",
        "windows-x64",
        2,
        auth["issuedAt"],
        "enabled",
        auth["maxVersion"],
        auth["maxNotAfter"],
        artifact
    ]);
    blocked(
        &fixture.decide(
            &[
                fixture.pack_valid(&authorization(1, "v0.9.13"), 1),
                fixture.pack_valid(&top_level_array, 1),
            ],
            &UpdateWatermark::default(),
            NOW,
        ),
        FeedBlock::UnsupportedAuthorization,
        Some(1),
    );
}

#[test]
fn unsigned_extra_fields_cannot_hide_a_signed_higher_authorization() {
    let fixture = Fixture::new();
    let auth = authorization(2, "v0.9.14");
    let mut additional_field: Value =
        serde_json::from_slice(&fixture.pack_valid(&auth, 1)).unwrap();
    additional_field["injected"] = json!("invalid outer field");
    let decision = fixture.decide(
        &[
            fixture.pack_valid(&authorization(1, "v0.9.13"), 1),
            serialize(&additional_field),
        ],
        &UpdateWatermark::default(),
        NOW,
    );
    blocked(
        &decision,
        FeedBlock::InvalidLease(LeaseIssue::Malformed),
        Some(2),
    );
}

#[test]
fn matching_lease_conflicts_cannot_be_hidden_by_invalid_time_policy() {
    let fixture = Fixture::new();
    let auth = authorization(1, "v0.9.13");
    let mut renewal = lease(&auth, 1);
    renewal["expiresAt"] = json!(NOW + 20 * DAY);
    let tampered = fixture.pack(&auth, Some(fixture.signed_lease(&renewal)));
    let valid = fixture.pack_valid(&auth, 1);
    let first = fixture.decide(&[valid.clone(), tampered], &UpdateWatermark::default(), NOW);
    blocked(&first, FeedBlock::LeaseConflict, Some(1));
    blocked(
        &fixture.decide(&[valid], &first.watermark, NOW),
        FeedBlock::LeaseConflict,
        Some(1),
    );
}

#[test]
fn persisted_watermark_rejects_missing_or_inconsistent_state() {
    let fixture = Fixture::new();
    let source = fixture.pack_valid(&authorization(1, "v0.9.13"), 3);
    let seen = fixture.decide(&[source], &UpdateWatermark::default(), NOW);
    let valid = serde_json::to_value(&seen.watermark).unwrap();
    assert_eq!(
        serde_json::from_value::<UpdateWatermark>(valid.clone()).unwrap(),
        seen.watermark
    );
    for field in ["authorization", "latest_utc"] {
        let mut corrupted = valid.clone();
        corrupted[field] = Value::Null;
        assert!(
            serde_json::from_value::<UpdateWatermark>(corrupted).is_err(),
            "accepted null {field}"
        );
    }
    let mut corrupted = valid.clone();
    corrupted["approved"]["identity"]["size"] = json!(0);
    assert!(serde_json::from_value::<UpdateWatermark>(corrupted).is_err());
    let mut missing_field = valid;
    missing_field.as_object_mut().unwrap().remove("lease");
    assert!(serde_json::from_value::<UpdateWatermark>(missing_field).is_err());
    let mut orphaned_lease = serde_json::to_value(UpdateWatermark::default()).unwrap();
    orphaned_lease["lease"] = json!({"counter": 1, "digest": null});
    assert!(serde_json::from_value::<UpdateWatermark>(orphaned_lease).is_err());
}

#[test]
fn clock_rollback_cannot_install_or_erase_counter_progress() {
    let fixture = Fixture::new();
    let first = fixture.pack_valid(&authorization(1, "v0.9.13"), 1);
    let seen = fixture.decide(&[first], &UpdateWatermark::default(), NOW);
    let new = fixture.pack_valid(&authorization(2, "v0.9.14"), 1);
    let rollback = fixture.decide(&[new], &seen.watermark, NOW - 1);
    blocked(&rollback, FeedBlock::ClockRollback, Some(2));
    assert_eq!(rollback.watermark.lease_sequence(), Some(1));
}
