use super::*;

#[test]
fn conflict_keeps_schema_one_version_history_from_an_unsupported_envelope() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let supported = fixture.pack_valid(&authorization(2, "v0.9.13"), 1);
    let higher = authorization(2, "v0.9.15");
    let mut wire = sign(&fixture.auth, AUTH, &serialize(&higher));
    wire["schema"] = json!(2);
    let unsupported = feed(&wire, Some(fixture.signed_lease(&lease(&higher, 1))));
    blocked(
        &fixture.decide(std::slice::from_ref(&unsupported), &prior, NOW),
        FeedBlock::UnsupportedAuthorization,
        Some(2),
    );

    let mut first = None;
    for inputs in [
        [supported.clone(), unsupported.clone()],
        [unsupported, supported.clone()],
    ] {
        let conflict = fixture.decide(&inputs, &prior, NOW);
        blocked(&conflict, FeedBlock::AuthorizationConflict, Some(2));
        let restored: UpdateWatermark =
            serde_json::from_slice(&serde_json::to_vec(&conflict.watermark).unwrap()).unwrap();
        if let Some(first) = &first {
            assert_eq!(&restored, first);
        }
        first = Some(restored.clone());
        for (version, reason) in [
            ("v0.9.14", FeedBlock::VersionRegressed),
            ("v0.9.15", FeedBlock::ArtifactConflict),
        ] {
            blocked(
                &fixture.decide(
                    &[fixture.pack_valid(&authorization(3, version), 1)],
                    &restored,
                    NOW,
                ),
                reason,
                Some(3),
            );
        }
        assert!(
            fixture
                .decide(
                    &[fixture.pack_valid(&authorization(3, "v0.9.16"), 1)],
                    &restored,
                    NOW
                )
                .candidate
                .is_some()
        );
    }

    for (field, value) in [("schema", json!(2)), ("issuedAt", json!(NOW + 301))] {
        let mut ineligible = higher.clone();
        ineligible[field] = value;
        let mut signed = sign(&fixture.auth, AUTH, &serialize(&ineligible));
        signed["schema"] = json!(2);
        let conflict = fixture.decide(&[supported.clone(), feed(&signed, None)], &prior, NOW);
        blocked(&conflict, FeedBlock::AuthorizationConflict, Some(2));
        assert!(
            fixture
                .decide(
                    &[fixture.pack_valid(&authorization(3, "v0.9.14"), 1)],
                    &conflict.watermark,
                    NOW
                )
                .candidate
                .is_some()
        );
    }
}

#[test]
fn a_resolved_but_unusable_authorization_still_records_its_matching_lease() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let auth = authorization(2, "v0.9.14");
    let mut envelope = sign(&fixture.auth, AUTH, &serialize(&auth));
    envelope["schema"] = json!(2);
    let unsupported = feed(&envelope, Some(fixture.signed_lease(&lease(&auth, 7))));
    let mut unrelated = lease(&auth, 99);
    unrelated["authorizationRevision"] = json!(1);
    let unrelated = feed(&envelope, Some(fixture.signed_lease(&unrelated)));
    let first = fixture.decide(&[unrelated, unsupported.clone()], &prior, NOW);
    blocked(&first, FeedBlock::UnsupportedAuthorization, Some(2));
    assert_eq!(first.watermark.lease_sequence(), Some(7));
    let restored = serde_json::from_slice(&serde_json::to_vec(&first.watermark).unwrap()).unwrap();
    let older = fixture.pack_valid(&auth, 6);
    blocked(
        &fixture.decide(&[older], &restored, NOW),
        FeedBlock::LeaseReplay,
        Some(2),
    );
    assert!(
        fixture
            .decide(&[fixture.pack_valid(&auth, 7)], &restored, NOW)
            .candidate
            .is_some()
    );

    let conflict = fixture.pack_valid(&authorization(2, "v0.9.15"), 100);
    let unresolved = fixture.decide(&[unsupported, conflict], &prior, NOW);
    blocked(&unresolved, FeedBlock::AuthorizationConflict, Some(2));
    assert_eq!(unresolved.watermark.lease_sequence(), None);

    let stop = disabled(3);
    let observed = fixture.decide(&[fixture.pack_valid(&stop, 8)], &prior, NOW);
    blocked(&observed, FeedBlock::UnsupportedAuthorization, Some(3));
    assert_eq!(observed.watermark.lease_sequence(), Some(8));
}

#[test]
fn a_revision_conflict_preserves_the_highest_observed_release_floor() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let a = fixture.pack_valid(&authorization(2, "v0.9.13"), 1);
    let b = fixture.pack_valid(&authorization(2, "v0.9.15"), 1);
    let prior_release = fixture.pack_valid(&authorization(1, "v0.9.14"), 1);
    let seen = fixture.decide(&[prior_release], &prior, NOW);
    let mut first = None;
    for inputs in [[a.clone(), b.clone()], [b.clone(), a.clone()]] {
        let conflict = fixture.decide(&inputs, &seen.watermark, NOW);
        blocked(&conflict, FeedBlock::AuthorizationConflict, Some(2));
        let restored: UpdateWatermark =
            serde_json::from_slice(&serde_json::to_vec(&conflict.watermark).unwrap()).unwrap();
        if let Some(first) = &first {
            assert_eq!(&restored, first);
        }
        first = Some(restored.clone());
        blocked(
            &fixture.decide(
                &[fixture.pack_valid(&authorization(1, "v0.9.16"), 1)],
                &restored,
                NOW,
            ),
            FeedBlock::AuthorizationReplay,
            Some(2),
        );
        for version in ["v0.9.13", "v0.9.14"] {
            blocked(
                &fixture.decide(
                    &[fixture.pack_valid(&authorization(3, version), 1)],
                    &restored,
                    NOW,
                ),
                FeedBlock::VersionRegressed,
                Some(3),
            );
        }
        blocked(
            &fixture.decide(
                &[fixture.pack_valid(&authorization(3, "v0.9.15"), 1)],
                &restored,
                NOW,
            ),
            FeedBlock::ArtifactConflict,
            Some(3),
        );
        assert!(
            fixture
                .decide(
                    &[fixture.pack_valid(&authorization(3, "v0.9.16"), 1)],
                    &restored,
                    NOW
                )
                .candidate
                .is_some()
        );
    }

    let mut future = authorization(2, "v0.9.16");
    future["issuedAt"] = json!(NOW + 301);
    let latest = fixture.pack_valid(&authorization(3, "v0.9.16"), 1);
    let historical = fixture.decide(
        &[a, fixture.pack(&future, None), latest],
        &seen.watermark,
        NOW,
    );
    assert!(
        historical.candidate.is_some(),
        "future issuance must not establish a version floor"
    );
}

#[test]
fn nested_authorization_extensions_cannot_hide_a_higher_signed_revision() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let old = fixture.pack_valid(&authorization(1, "v0.9.13"), 1);
    let auth = authorization(2, "v0.9.14");
    let mut wire = sign(&fixture.auth, AUTH, &serialize(&auth));
    wire["schema"] = json!(2);
    let renewal = fixture.signed_lease(&lease(&auth, 1));
    let unsupported = feed(&wire, Some(renewal.clone()));
    for inputs in [
        [old.clone(), unsupported.clone()],
        [unsupported, old.clone()],
    ] {
        let decision = fixture.decide(&inputs, &prior, NOW);
        blocked(&decision, FeedBlock::UnsupportedAuthorization, Some(2));
        assert!(
            fixture
                .decide(&[fixture.pack_valid(&auth, 1)], &decision.watermark, NOW)
                .candidate
                .is_some()
        );
    }

    for key in ["payload", "signature"] {
        let duplicate = format!(
            r#"{{"authorization":{{"{key}":{},{} ,"lease":{renewal}}}"#,
            wire[key],
            &wire.to_string()[1..]
        );
        assert!(matches!(
            authenticate_feed(duplicate.as_bytes(), &fixture.keys),
            Err(FeedError::Envelope(_))
        ));
    }
    // Struct arrays remain unsupported; only a named, unambiguous pair is extracted.
    let array = feed(&json!([wire["payload"], wire["signature"]]), None);
    assert!(matches!(
        authenticate_feed(&array, &fixture.keys),
        Err(FeedError::Envelope(_))
    ));
}

#[test]
fn signed_bound_future_lease_blocks_lower_sequence_and_conflicts_stick() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let auth = authorization(1, "v0.9.13");
    let current = fixture.pack_valid(&auth, 2);
    let mut future = lease(&auth, 3);
    future["schema"] = json!(2);
    future["expiresAt"] = json!("unsupported clock format");
    future["extension"] = json!({"value": true});
    for renewal in [
        future.clone(),
        json!({"schema": 1, "sequence": 3, "authorizationRevision": 1,
            "authorizationSha256": future["authorizationSha256"], "issuedAt": -1, "expiresAt": NOW}),
    ] {
        let newer = fixture.pack(&auth, Some(fixture.signed_lease(&renewal)));
        let decision = fixture.decide(&[current.clone(), newer.clone()], &prior, NOW);
        blocked(
            &decision,
            FeedBlock::InvalidLease(LeaseIssue::Malformed),
            Some(1),
        );
        assert_eq!(decision.watermark.lease_sequence(), Some(3));
        blocked(
            &fixture.decide(std::slice::from_ref(&current), &decision.watermark, NOW),
            FeedBlock::LeaseReplay,
            Some(1),
        );

        let supported_same = fixture.pack_valid(&auth, 3);
        let conflict = fixture.decide(
            std::slice::from_ref(&supported_same),
            &decision.watermark,
            NOW,
        );
        blocked(&conflict, FeedBlock::LeaseConflict, Some(1));
        let restored =
            serde_json::from_value(serde_json::to_value(&conflict.watermark).unwrap()).unwrap();
        blocked(
            &fixture.decide(&[supported_same, newer], &restored, NOW),
            FeedBlock::LeaseConflict,
            Some(1),
        );
        assert!(
            fixture
                .decide(&[fixture.pack_valid(&auth, 4)], &restored, NOW)
                .candidate
                .is_some()
        );
    }

    let wrong_role = sign(&fixture.auth, LEASE, &serialize(&future));
    let mut nonmatching = future.clone();
    nonmatching["authorizationSha256"] = json!("f".repeat(64));
    let mut wrong_revision = future.clone();
    wrong_revision["authorizationRevision"] = json!(2);
    let mut zero = future.clone();
    zero["sequence"] = json!(0);
    let duplicate = format!("{{\"sequence\":100,{}", &future.to_string()[1..]);
    for invalid in [
        wrong_role,
        fixture.signed_lease(&nonmatching),
        fixture.signed_lease(&wrong_revision),
        fixture.signed_lease(&zero),
        sign(&fixture.renewal, LEASE, duplicate.as_bytes()),
    ] {
        let decision = fixture.decide(
            &[current.clone(), fixture.pack(&auth, Some(invalid))],
            &prior,
            NOW,
        );
        assert_eq!(decision.watermark.lease_sequence(), Some(2));
        assert!(decision.candidate.is_some());
    }
}

#[test]
fn same_revision_identity_ambiguity_survives_new_revision_and_serialization() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let a = authorization(2, "v0.9.13");
    let mut b = a.clone();
    b["artifact"]["sha256"] = json!("f".repeat(64));
    let source_a = fixture.pack_valid(&a, 1);
    let source_b = fixture.pack_valid(&b, 1);
    let seen_a = fixture.decide(std::slice::from_ref(&source_a), &prior, NOW);
    let batches = [
        (vec![source_a.clone(), source_b.clone()], &prior),
        (vec![source_b.clone(), source_a.clone()], &prior),
        (vec![source_b.clone()], &seen_a.watermark),
    ];
    let mut expected = None;
    for (sources, state) in batches {
        let conflict = fixture.decide(&sources, state, NOW);
        blocked(&conflict, FeedBlock::AuthorizationConflict, Some(2));
        let restored: UpdateWatermark =
            serde_json::from_value(serde_json::to_value(&conflict.watermark).unwrap()).unwrap();
        if sources.len() > 1 {
            if let Some(expected) = &expected {
                assert_eq!(&restored, expected);
            }
            expected = Some(restored.clone());
        }
        for identity in [&a, &b] {
            let mut same_version = identity.clone();
            same_version["revision"] = json!(3);
            blocked(
                &fixture.decide(&[fixture.pack_valid(&same_version, 1)], &restored, NOW),
                FeedBlock::ArtifactConflict,
                Some(3),
            );
        }
        let higher = fixture.pack_valid(&authorization(3, "v0.9.14"), 1);
        assert!(
            fixture
                .decide(&[higher], &restored, NOW)
                .candidate
                .is_some()
        );
    }

    let mut trusted = a.clone();
    trusted["revision"] = json!(1);
    let seen = fixture.decide(&[fixture.pack_valid(&trusted, 1)], &prior, NOW);
    let disputed = fixture.decide(&[source_a.clone(), source_b.clone()], &seen.watermark, NOW);
    let mut reapproval = a;
    reapproval["revision"] = json!(3);
    let next = fixture.pack_valid(&reapproval, 1);
    let stable = fixture.decide(std::slice::from_ref(&next), &disputed.watermark, NOW);
    assert!(
        stable.candidate.is_some(),
        "a prior established identity must not be overwritten"
    );
    assert!(
        fixture
            .decide(&[source_a, source_b, next], &stable.watermark, NOW)
            .candidate
            .is_some(),
        "lower replays must not rewrite release history"
    );
}

#[test]
fn future_disable_advances_revision_without_withdrawing_before_tolerance() {
    let fixture = Fixture::new();
    let prior = UpdateWatermark::default();
    let older = fixture.pack_valid(&authorization(1, "v0.9.13"), 1);
    let mut stop = disabled(2);
    let next = fixture.pack_valid(&authorization(3, "v0.9.13"), 1);
    stop["issuedAt"] = json!(NOW + 301);
    let future = fixture.pack(&stop, None);
    let blocked_now = fixture.decide(&[older.clone(), future.clone()], &prior, NOW);
    blocked(&blocked_now, FeedBlock::AuthorizationNotYetValid, Some(2));
    blocked(
        &fixture.decide(&[older], &blocked_now.watermark, NOW),
        FeedBlock::AuthorizationReplay,
        Some(2),
    );
    assert!(
        fixture
            .decide(&[future.clone(), next.clone()], &prior, NOW)
            .candidate
            .is_some(),
        "a future historical disable must not withdraw"
    );
    assert!(
        fixture
            .decide(std::slice::from_ref(&next), &blocked_now.watermark, NOW)
            .candidate
            .is_some(),
        "future disable does not persist a withdrawal"
    );
    let now_effective = fixture.decide(
        std::slice::from_ref(&future),
        &blocked_now.watermark,
        NOW + 1,
    );
    blocked(&now_effective, FeedBlock::Disabled, Some(2));
    blocked(
        &fixture.decide(
            std::slice::from_ref(&next),
            &now_effective.watermark,
            NOW + 1,
        ),
        FeedBlock::VersionRegressed,
        Some(3),
    );
    blocked(
        &fixture.decide(&[future, next.clone()], &blocked_now.watermark, NOW + 1),
        FeedBlock::VersionRegressed,
        Some(3),
    );
    stop["issuedAt"] = json!(NOW + 300);
    let effective = fixture.pack(&stop, None);
    blocked(
        &fixture.decide(std::slice::from_ref(&effective), &prior, NOW),
        FeedBlock::Disabled,
        Some(2),
    );
    blocked(
        &fixture.decide(&[effective, next], &prior, NOW),
        FeedBlock::VersionRegressed,
        Some(3),
    );
}
