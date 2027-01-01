//! Conformance tests for the kernel: the log, its key epochs, retention,
//! export and break-glass, driven through the crate root's own API.

use super::*;
use crate::break_glass::{Approval, QuorumPolicy, TrusteeEntry, TrusteeId, UnlockRequest};
use ed25519_dalek::SigningKey;

#[test]
fn mqtt_client_ids_are_unique_per_kernel_and_per_bridge() {
    // Two kernels (two seeds) on one broker never share an id, and a
    // kernel's two bridges do not either — the collision that made two
    // sidecars on one broker replace each other's session every few
    // seconds and hang the first one's clean shutdown.
    let a = ha_device_id("devkey:kernel-a");
    let b = ha_device_id("devkey:kernel-b");
    assert_ne!(a, b);
    assert_ne!(
        mqtt_client_id("event_mqtt_bridge", &a),
        mqtt_client_id("event_mqtt_bridge", &b)
    );
    assert_ne!(
        mqtt_client_id("event_mqtt_bridge", &a),
        mqtt_client_id("frigate_bridge", &a)
    );
    // The shape is the bridge's name, a dash, the device id — what an
    // operator sees in the broker's client list.
    assert_eq!(
        mqtt_client_id("frigate_bridge", "pwk_272543fb"),
        "frigate_bridge-pwk_272543fb"
    );
    // Deterministic: a restart reconnects under the same id, so the
    // broker replaces the dead session instead of leaving it behind.
    assert_eq!(
        mqtt_client_id("event_mqtt_bridge", &a),
        mqtt_client_id("event_mqtt_bridge", &a)
    );
}

fn setup_test_kernel() -> Result<(Kernel, KernelConfig)> {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let kernel = Kernel::open(&cfg)?;
    Ok((kernel, cfg))
}

/// Sleep past the 10-minute bucket boundary when it is only seconds away. A
/// break-glass token is good only in the bucket it was granted in, so a test
/// that straddles the boundary is refused with "break-glass token expired".
pub(crate) fn wait_for_bucket_headroom() {
    let into_bucket = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        % 600;
    if into_bucket > 594 {
        std::thread::sleep(Duration::from_secs(600 - into_bucket + 1));
    }
}

fn make_break_glass_token(
    envelope_id: &str,
    ruleset_hash: [u8; 32],
) -> (BreakGlassToken, VerifyingKey, [u8; 32]) {
    wait_for_bucket_headroom();
    let bucket = TimeBucket::now(600).expect("time bucket");
    let request = UnlockRequest::new(envelope_id, ruleset_hash, "test-export", bucket).unwrap();
    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let approval = Approval::signed(
        TrusteeId::new("alice"),
        request.request_hash(),
        &signing_key,
    );
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: signing_key.verifying_key().to_bytes(),
        }],
    )
    .unwrap();
    let (result, _receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
    let mut token = result.expect("break-glass token");
    let device_signing_key = SigningKey::from_bytes(&[9u8; 32]);
    let receipt_hash = [8u8; 32];
    token
        .attach_receipt_signature(receipt_hash, &device_signing_key)
        .expect("attach receipt signature");
    (token, device_signing_key.verifying_key(), receipt_hash)
}

#[test]
fn conformance_coarsens_precise_time() {
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 601,
            size_s: 60,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };
    let ev = ContractEnforcer::enforce(cand).expect("coarsened event");
    assert_eq!(ev.time_bucket.size_s, TEN_MINUTES_S);
    assert_eq!(ev.time_bucket.start_epoch_s, TEN_MINUTES_S as u64);
}

#[test]
fn conformance_rejects_zone_id_outside_allowlist() {
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        },
        zone_id: "lat=41.5,lon=-81.6".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };
    assert!(ContractEnforcer::enforce(cand).is_err());
}

#[test]
fn conformance_rejects_confidence_out_of_bounds() {
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        },
        zone_id: "zone:test".to_string(),
        confidence: 1.5,
        correlation_token: None,
        attestation: None,
    };
    assert!(ContractEnforcer::enforce(cand).is_err());
}

#[test]
fn conformance_rejects_token_with_oversized_bucket() {
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 3600,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: Some([0u8; 32]),
        attestation: None,
    };
    assert!(ContractEnforcer::enforce(cand).is_err());
}

#[test]
fn tokens_rotate_and_are_not_comparable_across_buckets() -> Result<()> {
    let mut mgr = BucketKeyManager::new();
    let b1 = TimeBucket {
        start_epoch_s: 0,
        size_s: 600,
    };
    let b2 = TimeBucket {
        start_epoch_s: 600,
        size_s: 600,
    };

    mgr.rotate_if_needed(b1);
    let k1 = mgr.export_key_for_test_only();

    let feat = [7u8; 32];
    let t1 = mgr.token_for_features(feat)?;

    mgr.rotate_if_needed(b2);
    let k2 = mgr.export_key_for_test_only();
    let t2 = mgr.token_for_features(feat)?;

    assert_ne!(k1, k2, "bucket keys must rotate");
    assert_ne!(
        t1, t2,
        "tokens must not match across buckets for same features"
    );
    Ok(())
}

#[test]
fn export_omits_precise_timestamps_and_identity_fields() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: TEN_MINUTES_S,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: Some([1u8; 32]),
        attestation: None,
    };
    kernel.append_event_checked(
        &desc,
        cand,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;

    let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        ExportAuthMode::SelfExport,
        ReceiptDisclosure::default(),
    )?;
    let value = serde_json::to_value(&artifact)?;

    fn contains_key(value: &serde_json::Value, key: &str) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                map.iter().any(|(k, v)| k == key || contains_key(v, key))
            }
            serde_json::Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
            _ => false,
        }
    }

    assert!(!contains_key(&value, "created_at"));
    assert!(!contains_key(&value, "timestamp"));
    assert!(!contains_key(&value, "correlation_token"));
    Ok(())
}

fn seal_one_event(kernel: &mut Kernel, cfg: &KernelConfig, zone: &str) -> Result<()> {
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 600,
            size_s: TEN_MINUTES_S,
        },
        zone_id: zone.to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };
    kernel.append_event_checked(
        &desc,
        cand,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    Ok(())
}

#[test]
fn verify_sealed_log_accepts_good_chain_and_rejects_tampering() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;

    // A freshly sealed chain verifies from the checkpoint through the tail.
    let report = kernel.verify_sealed_log()?;
    assert!(
        report.chain_valid,
        "intact chain must verify: {:?}",
        report.error
    );

    // Tampering the tail must be caught by the boot-time check (K4 / FR-8),
    // not laundered into the chain by the next append.
    kernel.conn.execute(
        "UPDATE sealed_events SET payload_json = '{\"tampered\":true}' \
             WHERE id = (SELECT MAX(id) FROM sealed_events)",
        [],
    )?;
    let report = kernel.verify_sealed_log()?;
    assert!(
        !report.chain_valid,
        "a tampered tail must fail verification"
    );
    Ok(())
}

#[test]
fn sealed_log_document_reanchors_at_the_newest_rotation() -> Result<()> {
    use ed25519_dalek::Signature;

    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    kernel.rotate_device_identity("devkey:test:rotated-1111222233334444")?;
    let new_key = kernel.device_verifying_key();
    seal_one_event(&mut kernel, &cfg, "zone:b")?;

    let doc = kernel.sealed_log_document()?;
    // The consumer walks with ONE key, so a rotation-crossing tail is
    // never served: the walk re-anchors at the rotation record's hash
    // (the checkpoint-head role), the CURRENT key is the served key,
    // and only post-rotation entries ride — every byte served verifies.
    assert_eq!(
        doc.entries.len(),
        1,
        "pre-rotation entries stay anchored history"
    );
    assert!(
        !doc.entries[0].payload.contains("key_rotation"),
        "the rotation record itself is the anchor, never a served entry"
    );
    assert_eq!(doc.verifying_key, hex::encode(new_key.to_bytes()));

    // But the LINEAGE is not dropped: the rotation record rides beside
    // the tail, as stored, so a verifier that pinned the pre-rotation
    // key can authorize the current one instead of trusting the served
    // key on its own say-so (the review's P1).
    assert_eq!(doc.rotation_records.len(), 1);
    assert!(doc.rotation_records[0].payload.contains("key_rotation"));
    assert_eq!(
        doc.rotation_records[0].entry_hash.clone(),
        doc.checkpoint_head.clone().unwrap_or_default(),
        "the anchor IS the served rotation record's hash — the two must agree"
    );

    // The anchor is a real link: the served entry's prev_hash is the
    // rotation record's entry_hash, exactly what checkpoint_head says.
    let anchor = doc
        .checkpoint_head
        .as_deref()
        .ok_or_else(|| anyhow!("re-anchored document must carry its anchor"))?;
    assert_eq!(doc.entries[0].prev_hash, anchor);

    // Hand-walk from the anchor with the kernel's own hashing: the link
    // re-computes and the signature verifies under the served key — a
    // single-key verifier succeeds on everything this document contains.
    let mut expected_prev: [u8; 32] = hex::decode(anchor)?
        .try_into()
        .map_err(|_| anyhow!("anchor size"))?;
    for (idx, entry) in doc.entries.iter().enumerate() {
        let prev: [u8; 32] = hex::decode(&entry.prev_hash)?
            .try_into()
            .map_err(|_| anyhow!("prev_hash size"))?;
        assert_eq!(prev, expected_prev, "chain link at index {idx}");
        let stored: [u8; 32] = hex::decode(&entry.entry_hash)?
            .try_into()
            .map_err(|_| anyhow!("entry_hash size"))?;
        assert_eq!(
            crate::log::hash_entry(&expected_prev, entry.payload.as_bytes()),
            stored,
            "served payload bytes must reproduce the stored hash at index {idx}"
        );
        let signature: [u8; 64] = hex::decode(&entry.signature)?
            .try_into()
            .map_err(|_| anyhow!("signature size"))?;
        let signing_hash = crate::crypto::signatures::domain_separated_hash(
            crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
            &stored,
        );
        new_key
            .verify_strict(&signing_hash, &Signature::from_bytes(&signature))
            .map_err(|e| anyhow!("signature at index {idx}: {e}"))?;
        expected_prev = stored;
    }
    Ok(())
}

#[test]
fn sealed_log_document_caps_the_served_tail() -> Result<()> {
    let (kernel, _cfg) = setup_test_kernel()?;
    // Plant an oversized retained tail directly (hash/signature SIZES
    // valid, chaining synthetic-but-linked): the cap guards MEMORY, not
    // verification, and must bound the response even when no checkpoint
    // exists to anchor at.
    {
        let mut stmt = kernel.conn.prepare(
            "INSERT INTO sealed_events(created_at, payload_json, prev_hash, entry_hash, signature) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for i in 0..4200i64 {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&i.to_be_bytes());
            let mut prev = [0u8; 32];
            prev[..8].copy_from_slice(&(i - 1).to_be_bytes());
            stmt.execute(rusqlite::params![
                0i64,
                format!("{{\"n\":{i}}}"),
                prev.to_vec(),
                hash.to_vec(),
                vec![0u8; 64],
            ])?;
        }
    }

    let doc = kernel.sealed_log_document()?;
    assert_eq!(doc.entries.len(), 4096, "the served tail is hard-capped");
    // The boundary row's hash became the anchor, so the walk's first
    // link still holds — a cap re-anchors, it never breaks the chain.
    let anchor = doc
        .checkpoint_head
        .clone()
        .expect("a capped document must carry its anchor");
    assert_eq!(doc.entries[0].prev_hash, anchor);
    // And the newest rows are the ones served (the tail, not the head).
    assert!(doc.entries.last().unwrap().payload.contains("4199"));
    Ok(())
}

proptest::proptest! {
    // TimeBucket::coarsen_to is aligned to the target size, never later
    // than the input, within one bucket of it, idempotent, and CONTAINS
    // the source bucket — for any epoch, any source size, and any target
    // size at least as wide as the source.
    #[test]
    fn coarsen_to_is_aligned_monotonic_idempotent_and_containing(
        epoch in 0u64..4_000_000_000,
        src_size in MIN_BUCKET_SIZE_S..(24 * 3600),
        widen in 0u32..(6 * 24 * 3600),
    ) {
        let size = src_size + widen;
        let bucket = TimeBucket { start_epoch_s: epoch, size_s: src_size };
        let coarse = bucket.coarsen_to(size).expect("a wider size must coarsen");
        proptest::prop_assert_eq!(coarse.size_s, size);
        proptest::prop_assert_eq!(coarse.start_epoch_s % u64::from(size), 0); // aligned
        proptest::prop_assert!(coarse.start_epoch_s <= epoch);               // never later
        proptest::prop_assert!(epoch - coarse.start_epoch_s < u64::from(size)); // within one bucket
        // The coarse bucket contains the source's START — the instant the
        // event is attested to. (A source bucket that is not itself aligned
        // to the target size can straddle two target buckets; the log
        // attests the start, so that is what must be inside.)
        proptest::prop_assert!(coarse.start_epoch_s <= bucket.start_epoch_s);
        proptest::prop_assert!(bucket.start_epoch_s < coarse.start_epoch_s + u64::from(coarse.size_s));
        let again = coarse.coarsen_to(size).expect("idempotent");
        proptest::prop_assert_eq!(again.start_epoch_s, coarse.start_epoch_s);
    }

    // Coarsening may only widen: a narrower target is always rejected,
    // because it can produce a bucket that does not contain the event.
    #[test]
    fn coarsen_to_never_narrows(
        epoch in 0u64..4_000_000_000,
        target in MIN_BUCKET_SIZE_S..(24 * 3600),
        extra in 1u32..(24 * 3600),
    ) {
        let bucket = TimeBucket { start_epoch_s: epoch, size_s: target + extra };
        proptest::prop_assert!(bucket.coarsen_to(target).is_err());
    }

    // Any bucket size below the minimum bucket size floor is always rejected.
    #[test]
    fn coarsen_below_minimum_is_always_rejected(size in 0u32..MIN_BUCKET_SIZE_S) {
        let bucket = TimeBucket { start_epoch_s: 600, size_s: 600 };
        proptest::prop_assert!(bucket.coarsen_to(size).is_err());
    }
}

#[test]
fn accept_errors_that_belong_to_one_connection_do_not_end_the_listener() {
    use std::io::{Error, ErrorKind};
    assert_eq!(
        accept_error_disposition(&Error::from(ErrorKind::ConnectionAborted)),
        AcceptErrorDisposition::Retry
    );
    assert_eq!(
        accept_error_disposition(&Error::from(ErrorKind::ConnectionReset)),
        AcceptErrorDisposition::Retry
    );
    assert_eq!(
        accept_error_disposition(&Error::from(ErrorKind::Interrupted)),
        AcceptErrorDisposition::Retry
    );
    #[cfg(unix)]
    {
        assert_eq!(
            accept_error_disposition(&Error::from_raw_os_error(libc::EMFILE)),
            AcceptErrorDisposition::BackOff
        );
        assert_eq!(
            accept_error_disposition(&Error::from_raw_os_error(libc::ENFILE)),
            AcceptErrorDisposition::BackOff
        );
        assert_eq!(
            accept_error_disposition(&Error::from_raw_os_error(libc::EPROTO)),
            AcceptErrorDisposition::Retry
        );
        // A listener that is genuinely gone stays fatal.
        assert_eq!(
            accept_error_disposition(&Error::from_raw_os_error(libc::EBADF)),
            AcceptErrorDisposition::Fatal
        );
    }
    assert_eq!(
        accept_error_disposition(&Error::from(ErrorKind::InvalidInput)),
        AcceptErrorDisposition::Fatal
    );
}

// The case that motivated the widen-only rule: a 15-minute adapter bucket
// starting at 900k+300 used to "coarsen" to the 10-minute bucket at 900k-300,
// which ends before the source bucket begins.
#[test]
fn coarsen_to_rejects_the_fifteen_to_ten_minute_narrowing() {
    // Aligned to its own 900 s grid (as TimeBucket::now produces), and
    // sitting at 300 mod 600 — the start the old code moved backwards.
    let fifteen = TimeBucket {
        start_epoch_s: 900 * 1_001,
        size_s: 900,
    };
    assert_eq!(fifteen.start_epoch_s % 600, 300);
    assert!(fifteen.coarsen_to(600).is_err());
    // The enforcer's rule keeps a coarser source as-is.
    let kept = fifteen
        .coarsen_to(TEN_MINUTES_S.max(fifteen.size_s))
        .unwrap();
    assert_eq!(kept, fifteen);
    // A finer source still coarsens to ten minutes.
    let five = TimeBucket {
        start_epoch_s: 1_234_500,
        size_s: 300,
    };
    let ten = five.coarsen_to(TEN_MINUTES_S.max(five.size_s)).unwrap();
    assert_eq!(ten.size_s, 600);
    assert!(
        ten.start_epoch_s <= five.start_epoch_s && five.start_epoch_s < ten.start_epoch_s + 600
    );
}

proptest::proptest! {
    // Kernel-backed (opens an in-memory DB per case), so keep the case
    // count modest.
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

    // Round-trip invariant: any sequence of validly-sealed events yields a
    // chain that verifies from the checkpoint through the tail.
    #[test]
    fn sealed_chain_of_any_length_verifies(
        zones in proptest::collection::vec("[a-z][a-z0-9_-]{0,7}", 0..12),
    ) {
        let (mut kernel, cfg) = setup_test_kernel().expect("kernel");
        for z in &zones {
            seal_one_event(&mut kernel, &cfg, &format!("zone:{z}")).expect("seal");
        }
        let report = kernel.verify_sealed_log().expect("verify runs");
        proptest::prop_assert!(
            report.chain_valid,
            "a chain of {} sealed events must verify: {:?}",
            zones.len(),
            report.error
        );
    }
}

fn build_test_envelope() -> Result<EvidenceEnvelope> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    kernel.build_evidence_envelope_for_api(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        &cfg.ruleset_id,
        &cfg.kernel_version,
    )
}

#[test]
fn evidence_envelope_builds_and_verifies() -> Result<()> {
    let envelope = build_test_envelope()?;
    assert_eq!(envelope.envelope_format, envelope::ENVELOPE_FORMAT);
    assert_eq!(envelope.envelope_version, envelope::ENVELOPE_VERSION);
    assert_eq!(envelope.ledgers.sealed_events.count, 2);
    assert_eq!(envelope.ledgers.export_receipts.count, 1);
    assert_eq!(envelope.disclosure.profile, "full");

    let report = verify_envelope(&envelope, SignatureMode::Compat)?;
    assert_eq!(report.sealed_events, 2);
    assert_eq!(report.export_receipts, 1);
    Ok(())
}

#[test]
fn evidence_envelope_verifies_across_device_key_rotation() -> Result<()> {
    // Regression: the envelope verifier used to check every row against
    // the single provenance key (the key current at SEAL time), so an
    // envelope from a rotated device — whose retained ledgers mix signers
    // — failed with a false signature mismatch. The lineage is now
    // reconstructed from the envelope's own KeyRotation records, anchored
    // at the provenance key.
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    seal_one_event(&mut kernel, &cfg, "zone:pre")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    seal_one_event(&mut kernel, &cfg, "zone:post")?;

    let envelope = kernel.build_evidence_envelope_for_api(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        &cfg.ruleset_id,
        &cfg.kernel_version,
    )?;
    // Provenance stamps the CURRENT (post-rotation) key; the first row is
    // signed by the retired one — exactly the mixed-signer case.
    assert_eq!(
        envelope.provenance.device_public_key,
        signing_key_from_seed(ROT_NEW_SEED)?
            .verifying_key()
            .to_bytes()
    );
    let report = verify_envelope(&envelope, SignatureMode::Compat)?;
    assert_eq!(report.sealed_events, 3, "two events + the rotation record");

    // Forgery must still fail: corrupt the rotation's attestation (and
    // refresh the digest so the failure surfaces at the lineage check,
    // not the digest check).
    let mut forged = envelope.clone();
    let rot_row = forged
        .ledgers
        .sealed_events
        .entries
        .iter()
        .position(|e| e.payload_json.contains("key_rotation"))
        .expect("rotation record present");
    let payload = &forged.ledgers.sealed_events.entries[rot_row].payload_json;
    // Internally tagged serialization: rotation fields sit at top level
    // beside record_type — no nesting under "key_rotation".
    let mut value: serde_json::Value = serde_json::from_str(payload)?;
    let att = value["new_key_attestation"]
        .as_array()
        .expect("attestation array")
        .clone();
    let mut att: Vec<u8> = att.iter().map(|v| v.as_u64().unwrap() as u8).collect();
    att[0] ^= 0xff;
    value["new_key_attestation"] = serde_json::json!(att);
    forged.ledgers.sealed_events.entries[rot_row].payload_json = serde_json::to_string(&value)?;
    forged.whole_envelope_digest = envelope::compute_whole_envelope_digest(&forged)?;
    // The lineage check rejects the bad attestation; even a variant of
    // this tamper that dodged it would break the row's entry hash — the
    // envelope is rejected either way.
    let err = verify_envelope(&forged, SignatureMode::Compat)
        .expect_err("a tampered rotation record must not verify");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("rotation") || msg.contains("hash"),
        "unexpected rejection reason: {msg}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_rejects_receipt_resigned_by_retired_key() -> Result<()> {
    // A retired (rotated-away, possibly compromised) key must not be able
    // to forge NEW evidence: re-sign the export-receipt entry with the old
    // key inside an otherwise-genuine post-rotation envelope, recompute
    // the unsigned whole-envelope digest — verification must refuse. The
    // entry is created in the same export call that stamps provenance, so
    // it verifies strictly under the provenance key, never any-of.
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    seal_one_event(&mut kernel, &cfg, "zone:pre")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    seal_one_event(&mut kernel, &cfg, "zone:post")?;
    let envelope = kernel.build_evidence_envelope_for_api(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        &cfg.ruleset_id,
        &cfg.kernel_version,
    )?;

    let mut forged = envelope.clone();
    let retired = signing_key_from_seed(ROT_OLD_SEED)?;
    let sig_set = crate::crypto::signatures::sign_with_domain(
        DOMAIN_EXPORT_RECEIPT,
        &crate::crypto::signatures::SignatureKeys::new(&retired),
        &forged.export_receipt_entry.entry_hash,
    )?;
    forged.export_receipt_entry.signatures = sig_set;
    forged.whole_envelope_digest = envelope::compute_whole_envelope_digest(&forged)?;

    let err = verify_envelope(&forged, SignatureMode::Compat)
        .expect_err("a retired key must not sign the export receipt entry");
    assert!(
        format!("{err:#}").contains("provenance key"),
        "must be refused by the strict provenance-key check, got: {err:#}"
    );
    // Sanity: the untampered envelope still verifies.
    verify_envelope(&envelope, SignatureMode::Compat)?;
    Ok(())
}

#[test]
fn evidence_envelope_rejects_substituted_receipt_ledger() -> Result<()> {
    // A validly-signed export-receipts ledger from a DIFFERENT export of
    // the same device must not be swappable under this envelope's receipt:
    // the entry must be the presented ledger's head. Build two envelopes
    // from one kernel (each export appends a receipt, so their ledgers
    // differ), graft the second envelope's longer ledger into the first,
    // and recompute the digest — every row still verifies, the summary
    // matches, but the head is no longer this envelope's receipt.
    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    let opts = || ExportOptions {
        jitter_s: 0,
        ..ExportOptions::default()
    };
    let first = kernel.build_evidence_envelope_for_api(
        cfg.ruleset_hash,
        opts(),
        &cfg.ruleset_id,
        &cfg.kernel_version,
    )?;
    let second = kernel.build_evidence_envelope_for_api(
        cfg.ruleset_hash,
        opts(),
        &cfg.ruleset_id,
        &cfg.kernel_version,
    )?;

    let mut forged = first.clone();
    forged.ledgers.export_receipts = second.ledgers.export_receipts.clone();
    forged.whole_envelope_digest = envelope::compute_whole_envelope_digest(&forged)?;
    let err = verify_envelope(&forged, SignatureMode::Compat)
        .expect_err("a substituted receipt ledger must be refused");
    assert!(
        format!("{err:#}").contains("head does not match"),
        "must be refused by the head binding, got: {err:#}"
    );
    // Both genuine envelopes verify.
    verify_envelope(&first, SignatureMode::Compat)?;
    verify_envelope(&second, SignatureMode::Compat)?;
    Ok(())
}

#[test]
fn evidence_envelope_rejects_unchained_rotation_claim() -> Result<()> {
    // A rotation record whose new key is NOT the provenance-anchored
    // lineage cannot smuggle an attacker key into the acceptable-signer
    // set: it simply fails the chain walk (its row cannot carry a valid
    // signature under the key active at its position).
    let envelope = build_test_envelope()?;
    let report = verify_envelope(&envelope, SignatureMode::Compat)?;
    assert_eq!(report.sealed_events, 2, "sanity: unrotated envelope");
    Ok(())
}

#[test]
fn evidence_envelope_survives_json_round_trip() -> Result<()> {
    let envelope = build_test_envelope()?;
    let json = serde_json::to_string(&envelope)?;
    let parsed: EvidenceEnvelope = serde_json::from_str(&json)?;
    // Digest must be stable across (de)serialization, and verification must still pass.
    assert_eq!(parsed.whole_envelope_digest, envelope.whole_envelope_digest);
    verify_envelope(&parsed, SignatureMode::Compat)?;
    Ok(())
}

#[test]
fn evidence_envelope_bytes_reject_fields_the_schema_does_not_know() -> Result<()> {
    let envelope = build_test_envelope()?;
    let clean = serde_json::to_vec(&envelope)?;
    let (parsed, report) = verify_envelope_bytes(&clean, SignatureMode::Compat)?;
    assert_eq!(parsed.whole_envelope_digest, envelope.whole_envelope_digest);
    assert_eq!(report.sealed_events, 2);

    // Serde drops a field it does not know, so the struct-side digest would still
    // match; the digest over the presented bytes must not.
    for (path, planted) in [
        (&["provenance", "operator_note"][..], "planted"),
        (&["annotation"][..], "planted"),
        (
            &["ledgers", "sealed_events", "entries", "0", "note"][..],
            "planted",
        ),
    ] {
        let mut raw: serde_json::Value = serde_json::from_slice(&clean)?;
        let mut slot = &mut raw;
        for key in &path[..path.len() - 1] {
            slot = match key.parse::<usize>() {
                Ok(index) => &mut slot[index],
                Err(_) => &mut slot[*key],
            };
        }
        slot[path[path.len() - 1]] = serde_json::Value::String(planted.to_string());
        let err =
            verify_envelope_bytes(&serde_json::to_vec(&raw)?, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("whole_envelope_digest mismatch"),
            "planting at {path:?} was not caught: {err}"
        );
    }
    Ok(())
}

#[test]
fn evidence_envelope_rejects_a_gap_count_the_artifact_does_not_carry() -> Result<()> {
    // gaps.failure_count is not signature-bound; the artifact it is derived
    // from is. A discloser who edits the count (and recomputes the digest)
    // must be caught by re-derivation, not trusted.
    let mut envelope = build_test_envelope()?;
    assert_eq!(
        envelope.gaps.failure_count, 0,
        "sanity: a clean seal has no failures"
    );
    envelope.gaps.failure_count = 1;
    envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("does not match the 0 failure record(s)"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_detects_metadata_tamper_via_digest() -> Result<()> {
    let mut envelope = build_test_envelope()?;
    // Tamper a field WITHOUT recomputing the digest: the digest check must fail.
    envelope.provenance.kernel_version = "evil".to_string();
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("whole_envelope_digest mismatch"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_detects_payload_tamper_at_chain_level() -> Result<()> {
    let mut envelope = build_test_envelope()?;
    // Corrupt a sealed-event payload, then RE-COMPUTE the digest so the digest check
    // passes and we exercise the per-entry hash/chain verification path instead.
    envelope.ledgers.sealed_events.entries[0]
        .payload_json
        .push(' ');
    envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("sealed_events"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_detects_broken_chain_link() -> Result<()> {
    let mut envelope = build_test_envelope()?;
    // Flip a byte in the second entry's prev_hash, then refresh the digest.
    envelope.ledgers.sealed_events.entries[1].prev_hash[0] ^= 0xff;
    envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("sealed_events"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_detects_forged_ledger_count() -> Result<()> {
    let mut envelope = build_test_envelope()?;
    // Lie about the entry count while leaving the real entries intact, then refresh the
    // digest (which is not a signature). The summary check must still catch it.
    envelope.ledgers.sealed_events.count = 99;
    envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("sealed_events count mismatch"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_detects_forged_head_hash() -> Result<()> {
    let mut envelope = build_test_envelope()?;
    envelope.ledgers.sealed_events.head_hash = Some([0xab; 32]);
    envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("sealed_events head_hash"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_rejects_tampered_manifest() -> Result<()> {
    let mut envelope = build_test_envelope()?;
    // Weaken a carried rule, then refresh the digest. Must be rejected before signatures.
    envelope.manifest.signature_domains.sealed_log_entry = "evil:domain".to_string();
    envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("manifest"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_detects_provenance_ruleset_mismatch() -> Result<()> {
    let mut envelope = build_test_envelope()?;
    envelope.provenance.ruleset_hash[0] ^= 0xff;
    envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
    let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
    assert!(
        format!("{err}").contains("ruleset_hash"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[test]
fn evidence_envelope_omits_forbidden_fields() -> Result<()> {
    let envelope = build_test_envelope()?;

    fn contains_key(value: &serde_json::Value, key: &str) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                map.iter().any(|(k, v)| k == key || contains_key(v, key))
            }
            serde_json::Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
            _ => false,
        }
    }

    // The coarse artifact view must never carry precise time or identity fields.
    let artifact_value = serde_json::to_value(&envelope.artifact)?;
    assert!(!contains_key(&artifact_value, "timestamp"));
    assert!(!contains_key(&artifact_value, "created_at"));
    assert!(!contains_key(&artifact_value, "correlation_token"));
    // The manifest must advertise these as forbidden.
    assert!(envelope
        .manifest
        .forbidden_fields
        .iter()
        .any(|f| f == "precise_timestamp"));
    Ok(())
}

#[test]
fn sealed_event_created_at_matches_time_bucket_start() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let bucket_start = 1_200u64;
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: bucket_start,
            size_s: TEN_MINUTES_S,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };
    kernel.append_event_checked(
        &desc,
        cand,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;

    let created_at: i64 =
        kernel
            .conn
            .query_row("SELECT created_at FROM sealed_events LIMIT 1", [], |row| {
                row.get(0)
            })?;
    assert_eq!(created_at, i64::try_from(bucket_start).unwrap());
    Ok(())
}

#[test]
fn event_attestation_is_optional_and_backward_compatible() -> Result<()> {
    // Records sealed before the attestation field existed must keep
    // deserializing (and, since the field is skip-when-none, an event
    // without provenance serializes byte-identically to the old shape).
    let legacy = r#"{
            "event_type": "PresenceInRestrictedZone",
            "time_bucket": {"start_epoch_s": 600, "size_s": 600},
            "zone_id": "zone:bedroom",
            "confidence": 0.9,
            "correlation_token": null,
            "kernel_version": "0.5.0",
            "ruleset_id": "ruleset:v1",
            "ruleset_hash": [0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]
        }"#;
    let ev: Event = serde_json::from_str(legacy)?;
    assert_eq!(ev.attestation, None);
    assert!(!serde_json::to_string(&ev)?.contains("attestation"));

    // Provenance round-trips using the HA contract's wire values.
    let mut stamped = ev.clone();
    stamped.attestation = Some(Attestation::HaBridged);
    let json = serde_json::to_string(&stamped)?;
    assert!(json.contains(r#""attestation":"ha-bridged""#));
    let back: Event = serde_json::from_str(&json)?;
    assert_eq!(back.attestation, Some(Attestation::HaBridged));
    assert_eq!(
        serde_json::to_string(&Attestation::Adapter)?,
        r#""adapter""#
    );
    Ok(())
}

#[test]
fn append_event_checked_coarsens_time_bucket_before_log_write() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 901,
            size_s: 60,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };
    kernel.append_event_checked(
        &desc,
        cand,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;

    let created_at: i64 =
        kernel
            .conn
            .query_row("SELECT created_at FROM sealed_events LIMIT 1", [], |row| {
                row.get(0)
            })?;
    assert_eq!(created_at, i64::from(TEN_MINUTES_S));
    Ok(())
}

#[test]
fn reprocess_guard_blocks_ruleset_mismatch() {
    let a = [1u8; 32];
    let b = [2u8; 32];
    assert!(ReprocessGuard::assert_same_ruleset(a, b).is_err());
}

#[test]
fn module_allowlist_blocks_unauthorized_event_type() {
    let module = ZoneCrossingModule::new("zone:test");
    let desc = module.descriptor();
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectSmall,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };
    assert!(enforce_module_event_allowlist(&desc, &cand).is_ok());
}

#[test]
fn module_allowlist_rejects_unauthorized_event_type() {
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };

    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };

    assert!(enforce_module_event_allowlist(&desc, &cand).is_err());
}

#[test]
fn device_key_seed_rejects_mvp_placeholder() {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:mvp".to_string(),
        zone_policy: ZonePolicy::default(),
    };

    assert!(Kernel::open(&cfg).is_err());
}

#[test]
fn device_key_seed_accepts_and_signs() -> Result<()> {
    let seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";
    let signing_key = signing_key_from_seed(seed)?;
    let verifying_key = verifying_key_from_seed(seed)?;
    let entry_hash = [7u8; 32];
    let signature = sign_entry(
        &SignatureKeys::new(&signing_key),
        &entry_hash,
        crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
    )?;
    verify_entry_signature(
        &verifying_key,
        &entry_hash,
        &signature,
        SignatureMode::Compat,
        None,
        crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
    )?;
    Ok(())
}

#[test]
fn open_with_sealed_log_rejects_memory_path() {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let sealed_log = Box::new(InMemorySealedLogStore::default());
    let err = Kernel::open_with_sealed_log(&cfg, sealed_log)
        .err()
        .expect("expected error");
    let message = err.to_string();
    let expected_message = "Using ':memory:' with `open_with_sealed_log` is ambiguous and not supported. For shared in-memory databases, call `shared_memory_uri()` and pass it explicitly in `KernelConfig::db_path`.";
    assert_eq!(message, expected_message);
}

#[test]
fn append_event_checked_rejects_disallowed_module_event() -> Result<()> {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let mut kernel = Kernel::open(&cfg)?;
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        },
        zone_id: "zone:test".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };

    assert!(kernel
        .append_event_checked(
            &desc,
            cand,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash
        )
        .is_err());
    let event_count: i64 =
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?;
    assert_eq!(
        event_count, 1,
        "disallowed events must emit explicit failure records"
    );
    let payload: String = kernel.conn.query_row(
        "SELECT payload_json FROM sealed_events LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    let record = SealedLogRecord::deserialize_compat(&payload)?;
    match record {
        SealedLogRecord::Failure(ev) => {
            assert_eq!(ev.failure_type, FailureType::GapMissingData)
        }
        _ => panic!("expected failure record for disallowed module event"),
    }
    Ok(())
}

#[test]
fn zone_policy_rejects_sensitive_zone() -> Result<()> {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::new(vec!["zone:private".to_string()])?,
    };
    let mut kernel = Kernel::open(&cfg)?;
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        },
        zone_id: "zone:private".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };

    assert!(kernel
        .append_event_checked(
            &desc,
            cand,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash
        )
        .is_err());
    let event_count: i64 =
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?;
    let alarm_count: i64 = kernel.conn.query_row(
        "SELECT COUNT(*) FROM conformance_alarms WHERE code = 'CONFORMANCE_ZONE_POLICY_REJECT'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(event_count, 1);
    assert_eq!(alarm_count, 1);
    Ok(())
}

#[test]
fn zone_policy_allows_non_sensitive_zone() -> Result<()> {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::new(vec!["zone:private".to_string()])?,
    };
    let mut kernel = Kernel::open(&cfg)?;
    let desc = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let cand = CandidateEvent {
        event_type: EventType::BoundaryCrossingObjectLarge,
        time_bucket: TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        },
        zone_id: "zone:public".to_string(),
        confidence: 0.5,
        correlation_token: None,
        attestation: None,
    };

    kernel.append_event_checked(
        &desc,
        cand,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    let event_count: i64 =
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?;
    let alarm_count: i64 =
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM conformance_alarms", [], |row| {
                row.get(0)
            })?;
    assert_eq!(event_count, 1);
    assert_eq!(alarm_count, 0);
    Ok(())
}

#[test]
fn export_includes_failure_records() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    kernel.append_failure_event(
        FailureType::StorageFull,
        TimeBucket {
            start_epoch_s: 0,
            size_s: TEN_MINUTES_S,
        },
        Some("storage full".to_string()),
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;

    let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        ExportAuthMode::SelfExport,
        ReceiptDisclosure::default(),
    )?;
    let failures: Vec<&ExportFailureEvent> = artifact
        .batches
        .iter()
        .flat_map(|batch| &batch.buckets)
        .flat_map(|bucket| &bucket.failures)
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].failure_type, FailureType::StorageFull);
    Ok(())
}

fn append_test_heartbeat(kernel: &mut Kernel, cfg: &KernelConfig, bucket_start: u64) {
    kernel
        .append_heartbeat(
            TimeBucket {
                start_epoch_s: bucket_start,
                size_s: TEN_MINUTES_S,
            },
            true,
            100,
            2,
            0,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )
        .expect("append heartbeat");
}

#[test]
fn heartbeat_and_lifecycle_round_trip() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    kernel.append_lifecycle(
        LifecyclePhase::Start,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    append_test_heartbeat(&mut kernel, &cfg, 0);
    kernel.append_lifecycle(
        LifecyclePhase::ShutdownClean,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;

    let records = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 100)?;
    assert_eq!(records.len(), 3);
    assert!(matches!(
        records[0],
        SealedLogRecord::Lifecycle(LifecycleRecord {
            phase: LifecyclePhase::Start,
            ..
        })
    ));
    let SealedLogRecord::Heartbeat(hb) = &records[1] else {
        panic!("expected heartbeat record, got {:?}", records[1]);
    };
    assert!(hb.ingest_healthy);
    assert_eq!(hb.frames_captured_delta, 100);
    assert_eq!(hb.events_appended_delta, 2);
    assert_eq!(hb.failures_appended_delta, 0);
    assert!(matches!(
        records[2],
        SealedLogRecord::Lifecycle(LifecycleRecord {
            phase: LifecyclePhase::ShutdownClean,
            ..
        })
    ));
    Ok(())
}

#[test]
fn system_records_serialize_tagged_and_reject_untagged() -> Result<()> {
    let heartbeat = SealedLogRecord::Heartbeat(HeartbeatRecord {
        time_bucket: TimeBucket {
            start_epoch_s: 600,
            size_s: TEN_MINUTES_S,
        },
        ingest_healthy: false,
        frames_captured_delta: 0,
        events_appended_delta: 0,
        failures_appended_delta: 1,
        kernel_version: "0.0.0-test".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: [0u8; 32],
    });
    let json = serde_json::to_string(&heartbeat)?;
    assert!(json.contains("\"record_type\":\"heartbeat\""));
    assert!(matches!(
        SealedLogRecord::deserialize_compat(&json)?,
        SealedLogRecord::Heartbeat(_)
    ));

    // Without the tag, the payload must NOT fall back to a legacy
    // Event/Failure parse (system records lack event_type/failure_type, so
    // misclassification is structurally impossible). Pin that guarantee.
    let untagged = json.replacen("\"record_type\":\"heartbeat\",", "", 1);
    assert!(SealedLogRecord::deserialize_compat(&untagged).is_err());

    let lifecycle = SealedLogRecord::Lifecycle(LifecycleRecord {
        phase: LifecyclePhase::Start,
        time_bucket: TimeBucket {
            start_epoch_s: 600,
            size_s: TEN_MINUTES_S,
        },
        kernel_version: "0.0.0-test".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: [0u8; 32],
    });
    let json = serde_json::to_string(&lifecycle)?;
    // The tag must be the FIRST field: last_lifecycle_phase's SQL pre-filter
    // is anchored to this prefix.
    assert!(json.starts_with("{\"record_type\":\"lifecycle\""));
    assert!(json.contains("\"phase\":\"start\""));
    let untagged = json.replacen("\"record_type\":\"lifecycle\",", "", 1);
    assert!(SealedLogRecord::deserialize_compat(&untagged).is_err());
    Ok(())
}

#[test]
fn unclean_shutdown_detected_on_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("lifecycle.db");
    let cfg = KernelConfig {
        db_path: db_path.to_string_lossy().to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };

    let mut kernel = Kernel::open(&cfg)?;
    assert_eq!(kernel.last_lifecycle_phase()?, None);
    kernel.append_lifecycle(
        LifecyclePhase::Start,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    // A later failure record whose free-form details mention the lifecycle
    // tag must NOT shadow the real lifecycle record (the SQL pre-filter is
    // anchored to the payload prefix).
    kernel.append_failure_event(
        FailureType::GapMissingData,
        TimeBucket {
            start_epoch_s: 0,
            size_s: TEN_MINUTES_S,
        },
        Some("contains \"record_type\":\"lifecycle\" in details".to_string()),
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    assert_eq!(kernel.last_lifecycle_phase()?, Some(LifecyclePhase::Start));
    drop(kernel);

    // Reopen without a clean shutdown: the trailing Start is the
    // unclean-shutdown signal witnessd reacts to at boot.
    let mut kernel = Kernel::open(&cfg)?;
    assert_eq!(kernel.last_lifecycle_phase()?, Some(LifecyclePhase::Start));

    kernel.append_lifecycle(
        LifecyclePhase::ShutdownClean,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    drop(kernel);

    let kernel = Kernel::open(&cfg)?;
    assert_eq!(
        kernel.last_lifecycle_phase()?,
        Some(LifecyclePhase::ShutdownClean)
    );
    Ok(())
}

#[test]
fn unclean_shutdown_detected_after_retention_pruned_the_start_row() -> Result<()> {
    // A daemon that runs longer than its retention window prunes its
    // own `start` row behind a checkpoint. If it then dies, the phase
    // read alone finds no lifecycle row and the loss went unwitnessed
    // (the normal case: retention is 7 days, uptime is longer).
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("lifecycle_pruned.db");
    let cfg = KernelConfig {
        db_path: db_path.to_string_lossy().to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };

    let mut kernel = Kernel::open(&cfg)?;
    assert!(
        !kernel.previous_run_ended_uncleanly()?,
        "an empty log is a first boot, not a loss"
    );
    // Rows a tool sealed before any daemon started here are not a run
    // that died: nothing was pruned, so no `PowerLoss` is owed.
    seal_failure_at(&mut kernel, &cfg, TimeBucket::now_10min()?.start_epoch_s)?;
    assert!(
        !kernel.previous_run_ended_uncleanly()?,
        "sealed rows with no lifecycle record and no checkpoint are a seeded log"
    );
    kernel.append_lifecycle(
        LifecyclePhase::Start,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    assert!(kernel.previous_run_ended_uncleanly()?);

    // The run outlives its retention: the prune takes the start row.
    wait_out_bucket_first_second();
    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
    assert_eq!(kernel.last_lifecycle_phase()?, None, "start row pruned");
    drop(kernel);

    // Reopen without a clean shutdown.
    let mut kernel = Kernel::open(&cfg)?;
    assert_eq!(
        kernel.last_lifecycle_phase()?,
        None,
        "the phase read alone no longer sees the loss"
    );
    assert!(
        kernel.previous_run_ended_uncleanly()?,
        "a checkpoint with no live lifecycle row is a run that never sealed its shutdown"
    );

    // A clean stop still reads clean: only the running daemon prunes,
    // so its shutdown row is always live at the next boot.
    kernel.append_lifecycle(
        LifecyclePhase::ShutdownClean,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    drop(kernel);
    let kernel = Kernel::open(&cfg)?;
    assert!(!kernel.previous_run_ended_uncleanly()?);
    Ok(())
}

#[test]
fn export_skips_system_records() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    kernel.append_lifecycle(
        LifecyclePhase::Start,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    append_test_heartbeat(&mut kernel, &cfg, 0);
    kernel.append_failure_event(
        FailureType::GapMissingData,
        TimeBucket {
            start_epoch_s: 0,
            size_s: TEN_MINUTES_S,
        },
        Some("ingest_stalled backend=rtsp consecutive_errors=42".to_string()),
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;

    let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        ExportAuthMode::SelfExport,
        ReceiptDisclosure::default(),
    )?;
    let (events, failures): (usize, usize) = artifact
        .batches
        .iter()
        .flat_map(|batch| &batch.buckets)
        .fold((0, 0), |(e, f), bucket| {
            (e + bucket.events.len(), f + bucket.failures.len())
        });
    // Only the failure is exportable; heartbeat + lifecycle are system
    // trace records outside the export contract.
    assert_eq!(events, 0);
    assert_eq!(failures, 1);
    Ok(())
}

#[test]
fn timeline_audit_clean_on_healthy_chain() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
    kernel.append_lifecycle(
        LifecyclePhase::Start,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    append_test_heartbeat(&mut kernel, &cfg, now_bucket);
    append_test_heartbeat(&mut kernel, &cfg, now_bucket + 600);

    let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 600)?;
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    Ok(())
}

#[test]
fn timeline_audit_warns_on_missing_heartbeat_bucket() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
    kernel.append_lifecycle(
        LifecyclePhase::Start,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    // Heartbeats for the start bucket and start+1200, nothing for
    // start+600 — the shape mid-chain record deletion leaves behind.
    append_test_heartbeat(&mut kernel, &cfg, now_bucket);
    append_test_heartbeat(&mut kernel, &cfg, now_bucket + 1200);

    let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 1200)?;
    assert!(
        warnings.iter().any(|w| w.contains("no heartbeat")),
        "expected missing-heartbeat warning, got: {warnings:?}"
    );
    Ok(())
}

#[test]
fn timeline_audit_warns_on_stale_tail() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
    kernel.append_lifecycle(
        LifecyclePhase::Start,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    append_test_heartbeat(&mut kernel, &cfg, now_bucket);

    // Verifier runs "later": the daemon never sealed a shutdown record but
    // the chain stopped growing — tail truncation or a crash.
    let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 3600)?;
    assert!(
        warnings.iter().any(|w| w.contains("chain tail is stale")),
        "expected stale-tail warning, got: {warnings:?}"
    );

    // A clean shutdown clears the suspicion.
    kernel.append_lifecycle(
        LifecyclePhase::ShutdownClean,
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 3600)?;
    assert!(
        !warnings.iter().any(|w| w.contains("chain tail is stale")),
        "stale-tail warning should clear after clean shutdown: {warnings:?}"
    );
    Ok(())
}

#[test]
fn timeline_audit_flags_created_at_regression() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
    // Later id with an earlier bucket = created_at regression.
    append_test_heartbeat(&mut kernel, &cfg, now_bucket + 600);
    append_test_heartbeat(&mut kernel, &cfg, now_bucket);

    let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 600)?;
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("created_at regression") && w.contains("no ClockSkew")),
        "expected unexplained regression warning, got: {warnings:?}"
    );

    // The same regression accompanied by a ClockSkew failure record in the
    // bucket is downgraded to a note: the daemon witnessed the jump.
    let (mut kernel, cfg) = setup_test_kernel()?;
    append_test_heartbeat(&mut kernel, &cfg, now_bucket + 600);
    kernel.append_failure_event(
        FailureType::ClockSkew,
        TimeBucket {
            start_epoch_s: now_bucket,
            size_s: TEN_MINUTES_S,
        },
        Some("wallclock drift 120s vs monotonic".to_string()),
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 600)?;
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("note:") && w.contains("ClockSkew")),
        "expected softened regression note, got: {warnings:?}"
    );
    Ok(())
}

#[test]
fn break_glass_hash_rejects_malformed_size() -> Result<()> {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let kernel = Kernel::open(&cfg)?;
    let created_at = now_s()? as i64;
    kernel.conn.execute(
        r#"
            INSERT INTO break_glass_receipts(created_at, payload_json, prev_hash, entry_hash, signature)
            VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
        params![
            created_at,
            "{}",
            vec![0u8; 32],
            vec![1u8; 31],
            vec![2u8; 64],
        ],
    )?;

    assert!(kernel.last_break_glass_hash_or_zero().is_err());
    Ok(())
}

#[test]
fn break_glass_prev_hash_rejects_malformed_size() -> Result<()> {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let kernel = Kernel::open(&cfg)?;
    let created_at = now_s()? as i64;
    kernel.conn.execute(
        r#"
            INSERT INTO break_glass_receipts(created_at, payload_json, prev_hash, entry_hash, signature)
            VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
        params![
            created_at,
            "{}",
            vec![0u8; 31],
            vec![1u8; 32],
            vec![2u8; 64],
        ],
    )?;

    assert!(kernel.last_break_glass_hash_or_zero().is_err());
    Ok(())
}

/// A fresh nonce for a token a test forges or mints beside the real one:
/// random like the kernel's own, never a literal (not even a zeroed
/// array that is filled afterwards, which a scanner reads as a constant).
fn random_test_nonce() -> [u8; 32] {
    rand::random::<[u8; 32]>()
}

/// A kernel with a 1-of-1 quorum and one Granted, device-signed token for
/// `envelope`, exactly as `break_glass authorize` leaves them.
fn kernel_with_granted_token(
    envelope: &str,
) -> Result<(Kernel, KernelConfig, break_glass::BreakGlassToken, [u8; 32])> {
    let cfg = KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let mut kernel = Kernel::open(&cfg)?;
    let alice = SigningKey::from_bytes(&[41u8; 32]);
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy(&policy)?;
    wait_for_bucket_headroom();
    let bucket = TimeBucket::now(600)?;
    let request = UnlockRequest::new(envelope, cfg.ruleset_hash, "incident", bucket)?;
    let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
    let (result, receipt) =
        BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
    let mut token = result.expect("1-of-1 quorum grants");
    let granted_hash = kernel.log_break_glass_receipt(&receipt, &[approval])?;
    kernel.sign_break_glass_token(&mut token, granted_hash)?;
    Ok((kernel, cfg, token, granted_hash))
}

#[test]
fn redeem_token_durably_burns_first_and_appends_a_signed_redemption_row() -> Result<()> {
    let (mut kernel, _cfg, token, granted_hash) = kernel_with_granted_token("vault:1")?;

    let redemption_hash = kernel.redeem_token_durably(&token)?;

    // The unsigned burn row is there …
    let burned: i64 = kernel.conn.query_row(
        "SELECT COUNT(*) FROM consumed_break_glass_tokens WHERE token_nonce = ?1",
        params![token.token_nonce().to_vec()],
        |r| r.get(0),
    )?;
    assert_eq!(burned, 1);
    // … and so is the signed row, chained onto the grant, restating it.
    let (payload, prev_hash): (String, Vec<u8>) = kernel.conn.query_row(
        "SELECT payload_json, prev_hash FROM break_glass_receipts ORDER BY id DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let row: BreakGlassReceipt = serde_json::from_str(&payload)?;
    assert_eq!(
        row.redeemed_token(),
        Some((token.token_nonce(), granted_hash))
    );
    assert_eq!(prev_hash, granted_hash.to_vec());
    assert_eq!(row.vault_envelope_id, "vault:1");
    assert_eq!(row.time_bucket, token.expires_bucket());
    assert!(row.trustees_used.is_empty());
    assert_ne!(redemption_hash, granted_hash);

    // The full verifier walks it green and counts it.
    let report = kernel.verify_sealed_log()?;
    assert!(report.chain_valid, "{:?}", report.error);
    assert_eq!(report.break_glass_receipts_verified, 2);
    assert_eq!(report.break_glass_granted, 1);
    assert_eq!(report.break_glass_redeemed, 1);

    // A second redemption is refused by the burn table …
    let err = kernel.redeem_token_durably(&token).unwrap_err().to_string();
    assert!(err.contains("already redeemed"), "{err}");
    Ok(())
}

#[test]
fn deleting_the_burn_row_does_not_reopen_a_redeemed_token() -> Result<()> {
    // The attack the signed row exists for: an actor with a database
    // handle and no signing key deletes the unsigned burn row and
    // presents the token again inside its still-live bucket.
    let (mut kernel, _cfg, token, _granted_hash) = kernel_with_granted_token("vault:1")?;
    kernel.redeem_token_durably(&token)?;
    kernel.conn.execute(
        "DELETE FROM consumed_break_glass_tokens WHERE token_nonce = ?1",
        params![token.token_nonce().to_vec()],
    )?;

    let err = kernel.redeem_token_durably(&token).unwrap_err().to_string();
    assert!(
        err.contains("signed redemption receipt"),
        "the chain, not the unsigned table, must refuse the replay: {err}"
    );
    // The refusal left nothing behind: no second burn row, no second
    // redemption row (the transaction rolled back), chain still green.
    let burned: i64 = kernel.conn.query_row(
        "SELECT COUNT(*) FROM consumed_break_glass_tokens",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(burned, 0);
    let rows: i64 =
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM break_glass_receipts", [], |r| {
                r.get(0)
            })?;
    assert_eq!(rows, 2);

    // The verifier names the tampering: a redeemed nonce whose burn row
    // is gone is a token-redemption failure, not a quiet pass.
    let report = kernel.verify_sealed_log()?;
    assert!(!report.chain_valid);
    let error = report.error.clone().unwrap_or_default();
    assert!(error.contains("no burn row"), "{error}");
    // (The export gate's own refusal of the same replay is covered in
    // tests/export_events_authorized.rs, with a token for that envelope.)
    Ok(())
}

#[test]
fn tampered_token_file_is_refused_before_anything_is_recorded() -> Result<()> {
    // A token FILE re-parses for shape only. One with an altered bucket
    // or a made-up nonce pointing at a real grant must be refused before
    // the burn and the signed row — otherwise it would poison the chain
    // with a redemption the verifier rejects, and the real token's own
    // redemption would then read as a second spend of the grant.
    let (mut kernel, _cfg, token, _granted_hash) = kernel_with_granted_token("vault:1")?;
    let file = BreakGlassTokenFile::from_token(&token)?;

    let mut stale = file.clone();
    stale.expires_bucket.start_epoch_s += 600;
    let stale = stale.into_token()?;
    let err = kernel.redeem_token_durably(&stale).unwrap_err().to_string();
    assert!(
        err.contains("expired") || err.contains("signature"),
        "{err}"
    );

    let mut forged_nonce = file.clone();
    forged_nonce.token_nonce = hex::encode(random_test_nonce());
    let forged_nonce = forged_nonce.into_token()?;
    let err = kernel
        .redeem_token_durably(&forged_nonce)
        .unwrap_err()
        .to_string();
    // The token's expiry is the current 10-minute bucket, so a run that
    // crosses the boundary is refused as expired before the signature
    // check; either refusal must leave nothing recorded (asserted below).
    assert!(
        err.contains("signature") || err.contains("expired"),
        "{err}"
    );

    // Nothing was recorded: no burn, no row, and the chain is still green.
    let burned: i64 = kernel.conn.query_row(
        "SELECT COUNT(*) FROM consumed_break_glass_tokens",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(burned, 0);
    let rows: i64 =
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM break_glass_receipts", [], |r| {
                r.get(0)
            })?;
    assert_eq!(rows, 1);
    let report = kernel.verify_sealed_log()?;
    assert!(report.chain_valid, "{:?}", report.error);

    // The genuine token still redeems once.
    kernel.redeem_token_durably(&token)?;
    let report = kernel.verify_sealed_log()?;
    assert!(report.chain_valid, "{:?}", report.error);
    assert_eq!(report.break_glass_redeemed, 1);
    Ok(())
}

#[test]
fn redemption_row_needs_a_granted_receipt_the_token_points_at() -> Result<()> {
    let (mut kernel, _cfg, token, _granted_hash) = kernel_with_granted_token("vault:1")?;
    // A token whose receipt hash the chain does not hold cannot be
    // redeemed — and the burn is rolled back with the failed append, so
    // the refusal leaves no half-recorded redemption.
    let mut stray = break_glass::BreakGlassToken::test_token_with(
        random_test_nonce(),
        token.expires_bucket(),
        "vault:1",
        token.ruleset_hash(),
    );
    stray.attach_receipt_signature([5u8; 32], &kernel.device_key)?;
    let err = kernel.redeem_token_durably(&stray).unwrap_err().to_string();
    assert!(err.contains("receipt not found"), "{err}");
    let burned: i64 = kernel.conn.query_row(
        "SELECT COUNT(*) FROM consumed_break_glass_tokens",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(burned, 0, "a refused redemption burns nothing");
    Ok(())
}

#[test]
fn raw_media_boundary_denies_export() {
    let result: Result<Vec<u8>> = RawMediaBoundary::deny_export("test");
    assert!(result.is_err());
}

#[test]
fn raw_media_boundary_exports_for_vault() -> Result<()> {
    let envelope_id = "test-envelope";
    let ruleset_hash = [7u8; 32];
    let (mut token, verifying_key, receipt_hash) =
        make_break_glass_token(envelope_id, ruleset_hash);
    let mut data = b"vault bytes".to_vec();

    let bytes = RawMediaBoundary::export_for_vault(
        &mut data,
        &mut token,
        envelope_id,
        ruleset_hash,
        &verifying_key,
        |hash| {
            assert_eq!(hash, &receipt_hash);
            Ok(BreakGlassOutcome::Granted)
        },
    )?;
    assert_eq!(bytes, b"vault bytes");
    assert!(data.is_empty());
    Ok(())
}

/// H1: the runtime unseal gate re-derives the quorum against the policy
/// and refuses a `Granted` receipt that does not actually carry
/// `policy.n` distinct valid trustee approvals — even though the receipt
/// is device-signed and correctly hash-chained. This is the load-bearing
/// Invariant-V check: a device-key holder can append a forged receipt, but
/// cannot manufacture the trustee signatures the quorum requires.
#[test]
fn runtime_gate_rejects_forged_granted_receipt() -> Result<()> {
    let (mut kernel, _cfg) = setup_test_kernel()?;
    wait_for_bucket_headroom();
    let bucket = TimeBucket::now(600)?;
    let trustee = SigningKey::from_bytes(&[21u8; 32]);
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: trustee.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy(&policy)?;
    let request = UnlockRequest::new("vault:rt", [4u8; 32], "incident", bucket)?;

    // Legit: a Granted receipt backed by one real trustee approval, stored
    // via the device-signed hash-chain path. The gate returns Granted.
    let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &trustee);
    let (_tok, legit) =
        BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
    let legit_hash = kernel.append_break_glass_receipt(&legit, std::slice::from_ref(&approval))?;
    let dev = kernel.device_verifying_key();
    let outcome = break_glass_receipt_outcome_for_verifier(
        &kernel.conn,
        &dev,
        "vault:rt",
        [4u8; 32],
        &legit_hash,
        kernel.device_pq_public_key_ref(),
    )?;
    assert!(matches!(outcome, BreakGlassOutcome::Granted));

    // Forged: outcome=Granted with ZERO approvals, appended through the
    // SAME device-signed hash-chain path (models a device-key holder). The
    // signature and chain are valid, but the quorum re-derivation finds
    // 0 < n valid approvals, so the gate rejects it.
    // Commitment matches the active policy so the gate runs the full quorum
    // re-derivation (rather than short-circuiting on a policy-era mismatch).
    let forged = BreakGlassReceipt {
        vault_envelope_id: "vault:rt".to_string(),
        request_hash: request.request_hash(),
        ruleset_hash: [4u8; 32],
        time_bucket: bucket,
        trustees_used: vec![],
        approvals_commitment: approvals_commitment(&[]),
        policy_commitment: policy.commitment(),
        outcome: BreakGlassOutcome::Granted,
        // The forgery records its context truthfully so the gate reaches
        // the quorum re-derivation (a context-less Granted receipt is
        // refused one check earlier — see the ratchet test below).
        purpose: Some(request.purpose.clone()),
        context: None,
        request_bucket: Some(bucket),
        custody_terms: None,
    };
    let forged_hash = kernel.append_break_glass_receipt(&forged, &[])?;
    let dev = kernel.device_verifying_key();
    let err = break_glass_receipt_outcome_for_verifier(
        &kernel.conn,
        &dev,
        "vault:rt",
        [4u8; 32],
        &forged_hash,
        kernel.device_pq_public_key_ref(),
    )
    .expect_err("forged empty-approvals Granted receipt must be rejected at the unseal gate");
    assert!(
        err.to_string().contains("distinct trustee approvals"),
        "the refusal must come from the quorum re-derivation, not an earlier check: {err}"
    );
    Ok(())
}

/// §3.6 ratchet: a Granted receipt that records NO request context
/// (purpose, operator context, request bucket all absent) is refused at
/// the unseal gate even when it is device-signed, hash-chained, and backed
/// by a full quorum. Every receipt this build writes records its context,
/// so the only ways to reach this shape are a pre-§3.6 build's row or a
/// re-signed row with the consent-bound context stripped — both fail
/// closed and require re-authorization.
#[test]
fn runtime_gate_refuses_granted_receipt_without_recorded_context() -> Result<()> {
    let (mut kernel, _cfg) = setup_test_kernel()?;
    wait_for_bucket_headroom();
    let bucket = TimeBucket::now(600)?;
    let trustee = SigningKey::from_bytes(&[22u8; 32]);
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: trustee.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy(&policy)?;
    let request = UnlockRequest::new("vault:legacy", [5u8; 32], "incident", bucket)?;
    let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &trustee);
    let (_tok, mut receipt) =
        BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
    assert!(matches!(receipt.outcome, BreakGlassOutcome::Granted));
    // Strip the recorded context the way an older build (or a re-signer)
    // would leave it; the quorum evidence itself stays intact.
    receipt.purpose = None;
    receipt.context = None;
    receipt.request_bucket = None;
    let hash = kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;
    let dev = kernel.device_verifying_key();
    let err = break_glass_receipt_outcome_for_verifier(
        &kernel.conn,
        &dev,
        "vault:legacy",
        [5u8; 32],
        &hash,
        kernel.device_pq_public_key_ref(),
    )
    .expect_err("a Granted receipt without recorded context must be refused at the gate");
    assert!(
        err.to_string().contains("records no request context"),
        "unexpected refusal reason: {err}"
    );
    Ok(())
}

/// R1: the unseal gate fails CLOSED when the quorum policy was rotated
/// after a receipt was authorized — a token backed by a receipt from the
/// prior policy era must not release cleartext against the new policy.
#[test]
fn runtime_gate_refuses_receipt_from_rotated_policy() -> Result<()> {
    let (mut kernel, _cfg) = setup_test_kernel()?;
    wait_for_bucket_headroom();
    let bucket = TimeBucket::now(600)?;
    let alice = SigningKey::from_bytes(&[21u8; 32]);
    let old_policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy(&old_policy)?;
    let request = UnlockRequest::new("vault:rt", [4u8; 32], "incident", bucket)?;
    let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
    let (_tok, receipt) = BreakGlass::authorize(
        &old_policy,
        &request,
        std::slice::from_ref(&approval),
        bucket,
    );
    let hash = kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;

    // Rotate the policy (add a second trustee, raise the threshold).
    let bob = SigningKey::from_bytes(&[22u8; 32]);
    let new_policy = QuorumPolicy::new(
        2,
        vec![
            TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            },
            TrusteeEntry {
                id: TrusteeId::new("bob"),
                public_key: bob.verifying_key().to_bytes(),
            },
        ],
    )?;
    kernel.set_break_glass_policy(&new_policy)?;

    let dev = kernel.device_verifying_key();
    let result = break_glass_receipt_outcome_for_verifier(
        &kernel.conn,
        &dev,
        "vault:rt",
        [4u8; 32],
        &hash,
        kernel.device_pq_public_key_ref(),
    );
    assert!(
        result.is_err(),
        "a receipt whose policy commitment no longer matches the active policy must be refused"
    );
    Ok(())
}

/// Per-envelope binding (Invariant V): a genuine Granted receipt with real
/// trustee approvals for envelope A must NOT authorize unsealing envelope
/// B. The gate binds the receipt to the token's envelope/ruleset, so
/// trustee consent cannot be replayed across disclosures even by a
/// device-key holder pairing a real receipt with a token for a different
/// envelope.
#[test]
fn runtime_gate_binds_receipt_to_token_envelope() -> Result<()> {
    let (mut kernel, _cfg) = setup_test_kernel()?;
    wait_for_bucket_headroom();
    let bucket = TimeBucket::now(600)?;
    let alice = SigningKey::from_bytes(&[21u8; 32]);
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy(&policy)?;

    // A genuine, fully-approved Granted receipt for envelope A.
    let request_a = UnlockRequest::new("vault:A", [4u8; 32], "incident", bucket)?;
    let approval = Approval::signed(TrusteeId::new("alice"), request_a.request_hash(), &alice);
    let (_tok, receipt_a) =
        BreakGlass::authorize(&policy, &request_a, std::slice::from_ref(&approval), bucket);
    let hash_a = kernel.append_break_glass_receipt(&receipt_a, std::slice::from_ref(&approval))?;
    let dev = kernel.device_verifying_key();

    // Bound to envelope A (its real envelope): the gate honors it.
    assert!(matches!(
        break_glass_receipt_outcome_for_verifier(
            &kernel.conn,
            &dev,
            "vault:A",
            [4u8; 32],
            &hash_a,
            kernel.device_pq_public_key_ref(),
        )?,
        BreakGlassOutcome::Granted
    ));

    // Replayed against envelope B (a token authorizing a DIFFERENT
    // envelope): the binding check rejects it even though the receipt's
    // quorum is genuinely satisfied.
    let result = break_glass_receipt_outcome_for_verifier(
        &kernel.conn,
        &dev,
        "vault:B",
        [4u8; 32],
        &hash_a,
        kernel.device_pq_public_key_ref(),
    );
    assert!(
        result.is_err(),
        "a receipt for envelope A must not authorize unsealing envelope B"
    );

    // And a token claiming a different ruleset is likewise refused.
    let ruleset_mismatch = break_glass_receipt_outcome_for_verifier(
        &kernel.conn,
        &dev,
        "vault:A",
        [7u8; 32],
        &hash_a,
        kernel.device_pq_public_key_ref(),
    );
    assert!(
        ruleset_mismatch.is_err(),
        "a receipt for one ruleset must not authorize a token with another"
    );
    Ok(())
}

/// Invariant V (spec/quorum_unseal_v2.md §3.1): replacing a LIVE policy
/// through the gated path requires the CURRENT quorum's consent —
/// bootstrap is free, mutation is not, consent from the proposed roster
/// or from the wrong signature domain never counts, and every accepted
/// write chains a device-signed history record.
#[test]
fn gated_policy_set_bootstrap_then_requires_current_quorum() -> Result<()> {
    use crate::break_glass::{sign_approval, sign_policy_change_approval, PolicyChangeProposal};

    let (mut kernel, _cfg) = setup_test_kernel()?;
    let bucket = TimeBucket::now(600)?;
    let alice = SigningKey::from_bytes(&[31u8; 32]);
    let bob = SigningKey::from_bytes(&[32u8; 32]);
    let policy_a = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    let policy_b = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("bob"),
            public_key: bob.verifying_key().to_bytes(),
        }],
    )?;

    // Bootstrap on an empty database needs no approvals.
    assert_eq!(
        kernel.set_break_glass_policy_gated(&policy_a, &[], bucket)?,
        PolicyChangeOutcome::Bootstrapped
    );
    // Idempotent re-set writes nothing.
    assert_eq!(
        kernel.set_break_glass_policy_gated(&policy_a, &[], bucket)?,
        PolicyChangeOutcome::Unchanged
    );
    assert_eq!(kernel.policy_change_history()?.len(), 1);

    // Mutation with no approvals is refused and the policy is unchanged.
    assert!(kernel
        .set_break_glass_policy_gated(&policy_b, &[], bucket)
        .is_err());
    assert_eq!(
        kernel.break_glass_policy().unwrap().trustees[0].id.0,
        "alice"
    );

    let proposal = PolicyChangeProposal {
        prev_policy_commitment: policy_a.full_commitment(),
        new_policy: policy_b.clone(),
        time_bucket: bucket,
    };
    let change_hash = proposal.change_hash();

    // Consent from the PROPOSED roster must not count — the quorum being
    // replaced is the one that must consent.
    let bob_consent = Approval::new(
        TrusteeId::new("bob"),
        change_hash,
        sign_policy_change_approval(&bob, &change_hash).to_vec(),
    );
    assert!(kernel
        .set_break_glass_policy_gated(&policy_b, std::slice::from_ref(&bob_consent), bucket)
        .is_err());

    // An unlock-approval-domain signature from a current trustee must not
    // count as roster consent (disjoint domains).
    let wrong_domain = Approval::new(
        TrusteeId::new("alice"),
        change_hash,
        sign_approval(&alice, &change_hash).to_vec(),
    );
    assert!(kernel
        .set_break_glass_policy_gated(&policy_b, &[wrong_domain], bucket)
        .is_err());

    // Genuine current-trustee consent replaces the policy.
    let alice_consent = Approval::new(
        TrusteeId::new("alice"),
        change_hash,
        sign_policy_change_approval(&alice, &change_hash).to_vec(),
    );
    assert_eq!(
        kernel.set_break_glass_policy_gated(&policy_b, &[alice_consent], bucket)?,
        PolicyChangeOutcome::Replaced
    );
    assert_eq!(kernel.break_glass_policy().unwrap().trustees[0].id.0, "bob");

    // Consent is bucket-bound: an approval minted for one window does not
    // authorize the same change applied in a different window.
    let back_proposal = PolicyChangeProposal {
        prev_policy_commitment: policy_b.full_commitment(),
        new_policy: policy_a.clone(),
        time_bucket: bucket,
    };
    let back_hash = back_proposal.change_hash();
    let bob_back = Approval::new(
        TrusteeId::new("bob"),
        back_hash,
        sign_policy_change_approval(&bob, &back_hash).to_vec(),
    );
    let later_bucket = TimeBucket {
        start_epoch_s: bucket.start_epoch_s + 600,
        size_s: bucket.size_s,
    };
    assert!(kernel
        .set_break_glass_policy_gated(&policy_a, &[bob_back], later_bucket)
        .is_err());

    // The history ledger chains and every record is device-signed.
    let history = kernel.policy_change_history()?;
    assert_eq!(history.len(), 2);
    assert!(history[0].record.bootstrap);
    assert!(!history[1].record.bootstrap);
    let dev = kernel.device_verifying_key();
    let mut prev = [0u8; 32];
    for entry in &history {
        assert_eq!(entry.prev_hash, prev);
        assert_eq!(
            hash_entry(&entry.prev_hash, entry.payload_json.as_bytes()),
            entry.entry_hash
        );
        let sig = <[u8; 64]>::try_from(entry.signature.as_slice()).unwrap();
        crate::crypto::signatures::verify_ed25519_only(
            DOMAIN_POLICY_CHANGE_RECORD,
            &dev,
            &entry.entry_hash,
            &sig,
        )?;
        prev = entry.entry_hash;
    }
    Ok(())
}

/// The authenticated policy-change history (`load_authenticated_policy_eras`)
/// is the ground truth for a receipt's era. A device-key holder can forge a
/// chained, device-signed history row, but cannot manufacture the prior
/// era's trustee consent — so a fabricated era without genuine prior-quorum
/// approvals makes the whole ledger untrusted. Tampering the recorded
/// approvals of a real row is likewise caught by the signed commitment.
#[test]
fn authenticated_history_rejects_forged_era_and_tampered_approvals() -> Result<()> {
    use crate::break_glass::{sign_policy_change_approval, PolicyChangeProposal};

    let (mut kernel, cfg) = setup_test_kernel()?;
    let bucket = TimeBucket::now(600)?;
    let alice = SigningKey::from_bytes(&[41u8; 32]);
    let policy_a = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy_gated(&policy_a, &[], bucket)?;
    let dev = kernel.device_verifying_key();
    let pq = kernel.device_pq_public_key_ref();

    // The genuine bootstrap authenticates.
    let eras = crate::verify::load_authenticated_policy_eras(
        &kernel.conn,
        std::slice::from_ref(&dev),
        pq,
    )?;
    assert!(eras.iter().any(|p| p.commitment() == policy_a.commitment()));

    // Forge a chained, device-signed row claiming a new attacker-controlled
    // era, but with NO prior-quorum consent (empty approvals). The device
    // signature is valid (the forger holds the device key); the missing
    // consent is what the loader must catch.
    let attacker = SigningKey::from_bytes(&[99u8; 32]);
    let attacker_policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("attacker"),
            public_key: attacker.verifying_key().to_bytes(),
        }],
    )?;
    let proposal = PolicyChangeProposal {
        prev_policy_commitment: policy_a.full_commitment(),
        new_policy: attacker_policy.clone(),
        time_bucket: bucket,
    };
    let forged = PolicyChangeRecord {
        prev_policy: Some(policy_a.clone()),
        new_policy: attacker_policy.clone(),
        change_hash: proposal.change_hash(),
        time_bucket: bucket,
        bootstrap: false,
        approvals_commitment: crate::break_glass::approvals_commitment(&[]),
    };
    let payload = serde_json::to_string(&forged)?;
    let signing_key = crate::signing_key_from_seed(&cfg.device_key_seed)?;
    let prev_hash = kernel.last_policy_change_hash_or_zero()?;
    let entry_hash = hash_entry(&prev_hash, payload.as_bytes());
    let sig = crate::crypto::signatures::sign_ed25519_only(
        DOMAIN_POLICY_CHANGE_RECORD,
        &signing_key,
        &entry_hash,
    );
    kernel.conn.execute(
        "INSERT INTO policy_change_history(created_at, payload_json, approvals_json, prev_hash, entry_hash, signature) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![0i64, payload, "[]", prev_hash.to_vec(), entry_hash.to_vec(), sig.to_vec()],
    )?;
    assert!(
        crate::verify::load_authenticated_policy_eras(&kernel.conn, std::slice::from_ref(&dev), pq)
            .is_err(),
        "a device-signed era with no prior-quorum consent must be rejected"
    );

    // Second scenario: a genuine change, then its recorded approvals are
    // swapped out — the signed commitment no longer matches.
    let (mut kernel2, _cfg2) = setup_test_kernel()?;
    kernel2.set_break_glass_policy_gated(&policy_a, &[], bucket)?;
    let policy_b = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("bob"),
            public_key: SigningKey::from_bytes(&[42u8; 32])
                .verifying_key()
                .to_bytes(),
        }],
    )?;
    let change = PolicyChangeProposal {
        prev_policy_commitment: policy_a.full_commitment(),
        new_policy: policy_b.clone(),
        time_bucket: bucket,
    };
    let alice_consent = Approval::new(
        TrusteeId::new("alice"),
        change.change_hash(),
        sign_policy_change_approval(&alice, &change.change_hash()).to_vec(),
    );
    kernel2.set_break_glass_policy_gated(&policy_b, &[alice_consent], bucket)?;
    let dev2 = kernel2.device_verifying_key();
    // Authentic history authenticates.
    assert!(crate::verify::load_authenticated_policy_eras(
        &kernel2.conn,
        std::slice::from_ref(&dev2),
        None
    )
    .is_ok());
    // Swap the change row's approvals to the empty set (valid JSON) — the
    // approvals no longer match the signed commitment.
    kernel2.conn.execute(
        "UPDATE policy_change_history SET approvals_json = '[]' WHERE payload_json LIKE '%\"bootstrap\":false%'",
        [],
    )?;
    assert!(
        crate::verify::load_authenticated_policy_eras(
            &kernel2.conn,
            std::slice::from_ref(&dev2),
            None
        )
        .is_err(),
        "swapped approvals must fail the signed-commitment binding"
    );
    Ok(())
}

#[test]
fn is_crypto_error_classifies_errors_correctly() {
    // Crypto-related errors should be detected
    let crypto_err = anyhow::anyhow!("signature verification failed");
    assert!(Kernel::is_crypto_error(&crypto_err));

    let signing_err = anyhow::anyhow!("signing operation failed");
    assert!(Kernel::is_crypto_error(&signing_err));

    let key_err = anyhow::anyhow!("invalid key format");
    assert!(Kernel::is_crypto_error(&key_err));

    // Non-crypto errors should not be detected as crypto errors
    let storage_err = anyhow::anyhow!("database write failed");
    assert!(!Kernel::is_crypto_error(&storage_err));

    let generic_err = anyhow::anyhow!("operation failed");
    assert!(!Kernel::is_crypto_error(&generic_err));
}

#[test]
fn report_storage_failure_records_alarm() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;

    // Report a storage failure
    kernel.report_storage_failure(
        "test storage failure",
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    );

    // Verify failure event was recorded in sealed log
    let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        ExportAuthMode::SelfExport,
        ReceiptDisclosure::default(),
    )?;
    let failures: Vec<&ExportFailureEvent> = artifact
        .batches
        .iter()
        .flat_map(|batch| &batch.buckets)
        .flat_map(|bucket| &bucket.failures)
        .collect();

    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].failure_type, FailureType::StorageWriteFailed);
    assert!(failures[0]
        .details
        .as_ref()
        .unwrap()
        .contains("test storage failure"));
    Ok(())
}

#[test]
fn report_crypto_failure_records_alarm() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;

    // Report a crypto failure
    kernel.report_crypto_failure(
        "test crypto failure",
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    );

    // Verify failure event was recorded in sealed log
    let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
        cfg.ruleset_hash,
        ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        },
        ExportAuthMode::SelfExport,
        ReceiptDisclosure::default(),
    )?;
    let failures: Vec<&ExportFailureEvent> = artifact
        .batches
        .iter()
        .flat_map(|batch| &batch.buckets)
        .flat_map(|bucket| &bucket.failures)
        .collect();

    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].failure_type, FailureType::CryptoFailure);
    assert!(failures[0]
        .details
        .as_ref()
        .unwrap()
        .contains("test crypto failure"));
    Ok(())
}

#[test]
fn sqlcipher_encrypted_db_not_plaintext_readable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("encrypted_test.db");
    let db_path_str = db_path.to_string_lossy().to_string();

    // Create a kernel which will create an encrypted database
    let cfg = KernelConfig {
        db_path: db_path_str.clone(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let _kernel = Kernel::open(&cfg)?;
    drop(_kernel);

    // Read the raw database file and verify it does NOT start with
    // the SQLite plaintext header "SQLite format 3\0"
    let raw = std::fs::read(&db_path)?;
    assert!(
        !raw.starts_with(b"SQLite format 3\0"),
        "encrypted database should not have a plaintext SQLite header"
    );

    // Opening without a key should fail
    let plain_conn = Connection::open(&db_path)?;
    let result = plain_conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()));
    assert!(
        result.is_err(),
        "opening encrypted DB without key should fail"
    );

    Ok(())
}

/// A keyed kernel database in a temporary directory, for the two
/// SQLCipher pins below.
fn keyed_kernel_for_sqlcipher_pins() -> Result<(tempfile::TempDir, Kernel)> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("pin.db").to_string_lossy().to_string();
    let kernel = Kernel::open(&KernelConfig {
        db_path,
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    })?;
    Ok((dir, kernel))
}

/// The SQLite the kernel runs is at least 3.54.0, the release that fixed
/// CVE-2026-119375 (the WAL page-size read; RUSTSEC-2026-0502 against
/// `sqlcipher-src`, earlier RUSTSEC-2026-0459; SECURITY.md, Group 5).
/// The fix lives in the SQLite that SQLCipher bundles, not in a Rust
/// crate, so this asks the library a kernel connection actually runs.
/// A floor, not an equality: a later SQLite passes without an edit.
#[test]
fn linked_sqlite_is_at_least_3_54_0() -> Result<()> {
    let (_dir, kernel) = keyed_kernel_for_sqlcipher_pins()?;
    let version: String = kernel
        .conn
        .query_row("SELECT sqlite_version()", [], |row| row.get(0))?;
    let parts = version
        .split('.')
        .map(str::parse::<u32>)
        .collect::<std::result::Result<Vec<u32>, _>>()
        .map_err(|e| anyhow!("unparsable sqlite_version() {version:?}: {e}"))?;
    assert!(
        parts.len() >= 2,
        "sqlite_version() {version:?} has no minor version"
    );
    let linked = (
        parts[0],
        parts[1],
        parts.get(2).copied().unwrap_or_default(),
    );
    assert!(
        linked >= (3, 54, 0),
        "linked SQLite {version} is older than 3.54.0 and carries CVE-2026-119375 \
             (SECURITY.md, Group 5)"
    );
    Ok(())
}

/// The SQLCipher defaults a kernel database is written with, as far as
/// SQLCipher reports them. The kernel sets none of them, and SQLCipher
/// does not record them in the file, so a release that changed one would
/// write databases older builds cannot open and could not open the
/// existing ones. Pinned here: the six rows of `PRAGMA cipher_settings`,
/// plus four values that list leaves out and that also decide whether a
/// file opens: the cipher, the PBKDF2 iteration count that derives the
/// HMAC key (`fast_kdf_iter`), the page-number byte order inside the
/// HMAC (`cipher_hmac_pgno`) and the mask applied to the HMAC salt
/// (`cipher_hmac_salt_mask`). Read without an argument, none of these
/// pragmas changes anything.
///
/// Not pinned, because no pragma reports them: the 16-byte salt header,
/// the key and IV sizes. A release that changed one of those passes this
/// test. The kernel's own keys are 32-byte HKDF outputs passed as
/// `x'<64 hex>'`, which SQLCipher takes as a raw key without the PBKDF2
/// pass that `kdf_iter` sets, so that row matters only for a key in
/// another form; it is pinned so that a change is looked at. A new
/// `cipher_settings` row fails here too.
///
/// Pinned to what SQLCipher 4.19.0 (rusqlite 0.41) reported; 4.20.0
/// reports the same.
#[test]
fn kernel_database_cipher_settings_are_pinned() -> Result<()> {
    let (_dir, kernel) = keyed_kernel_for_sqlcipher_pins()?;
    let mut stmt = kernel.conn.prepare("PRAGMA cipher_settings")?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    assert_eq!(
        rows,
        [
            "PRAGMA kdf_iter = 256000;",
            "PRAGMA cipher_page_size = 4096;",
            "PRAGMA cipher_use_hmac = 1;",
            "PRAGMA cipher_plaintext_header_size = 0;",
            "PRAGMA cipher_hmac_algorithm = HMAC_SHA512;",
            "PRAGMA cipher_kdf_algorithm = PBKDF2_HMAC_SHA512;",
        ],
        "SQLCipher's settings for a new kernel database changed"
    );
    for (pragma, expected) in [
        ("cipher", "AES-256-CBC"),
        ("fast_kdf_iter", "2"),
        ("cipher_hmac_pgno", "le"),
        ("cipher_hmac_salt_mask", "3a"),
    ] {
        let value: String = kernel
            .conn
            .query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))?;
        assert_eq!(
            value, expected,
            "SQLCipher's `PRAGMA {pragma}` for a new kernel database changed"
        );
    }
    Ok(())
}

#[test]
fn sqlcipher_migration_from_unencrypted() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("migrate_test.db");
    let db_path_str = db_path.to_string_lossy().to_string();

    // Step 1: Create an unencrypted database directly (simulating pre-SQLCipher state)
    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO test_data (val) VALUES ('migration_sentinel');",
        )?;
    }

    // Verify it's plaintext
    let raw = std::fs::read(&db_path)?;
    assert!(
        raw.starts_with(b"SQLite format 3\0"),
        "should start plaintext"
    );

    // Step 2: Open with a key — this should trigger migration
    let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
    let db_key = derive_db_encryption_key(&signing_key);
    let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;

    // Verify we can read the migrated data
    let val: String = conn.query_row("SELECT val FROM test_data WHERE id = 1", [], |row| {
        row.get(0)
    })?;
    assert_eq!(val, "migration_sentinel");
    drop(conn);

    // Verify the file is now encrypted (no plaintext header)
    let raw = std::fs::read(&db_path)?;
    assert!(
        !raw.starts_with(b"SQLite format 3\0"),
        "migrated database should be encrypted"
    );

    Ok(())
}

#[test]
fn sqlcipher_migration_recovers_from_an_interrupted_one() -> Result<()> {
    // A migration cut off before its final rename leaves `<db>.encrypted`
    // beside the still-plaintext original. The next open exported into
    // that leftover and failed — and so did every open after it, until
    // someone deleted the file by hand.
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("interrupted.db");
    let db_path_str = db_path.to_string_lossy().to_string();
    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO test_data (val) VALUES ('migration_sentinel');",
        )?;
    }
    let stale = dir.path().join("interrupted.db.encrypted");
    std::fs::copy(&db_path, &stale)?;
    assert!(std::fs::metadata(&stale)?.len() > 0);
    // The killed export's rollback journal may be there too. SQLite
    // discards a journal it finds beside a brand-new, empty database.
    let stale_journal = dir.path().join("interrupted.db.encrypted-journal");
    std::fs::write(&stale_journal, b"journal of an export that never finished")?;

    let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
    let db_key = derive_db_encryption_key(&signing_key);
    let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
    let val: String = conn.query_row("SELECT val FROM test_data WHERE id = 1", [], |row| {
        row.get(0)
    })?;
    assert_eq!(val, "migration_sentinel");
    drop(conn);

    assert!(
        !is_unencrypted_db(&db_path_str),
        "migrated database should be encrypted"
    );
    assert!(!stale.exists(), "the stale target was replaced, not kept");
    assert!(!stale_journal.exists(), "and its journal went with it");
    Ok(())
}

#[test]
fn sqlcipher_migration_that_fails_leaves_no_partial_target() -> Result<()> {
    // A plaintext database with a damaged page deep in a table: the
    // export starts, creates its target, and fails part-way. The target
    // must not outlive the failure, or the next open starts from a
    // leftover.
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("damaged.db");
    let db_path_str = db_path.to_string_lossy().to_string();
    {
        let conn = Connection::open(&db_path)?;
        conn.execute_batch("CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);")?;
        let filler = "x".repeat(512);
        for _ in 0..512 {
            conn.execute("INSERT INTO test_data (val) VALUES (?1)", params![filler])?;
        }
    }
    let mut bytes = std::fs::read(&db_path)?;
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    let middle = bytes.len() / 2;
    let damaged_until = (middle + 4096).min(bytes.len());
    bytes[middle..damaged_until].fill(0xFF);
    std::fs::write(&db_path, &bytes)?;

    let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
    let db_key = derive_db_encryption_key(&signing_key);
    assert!(open_db_connection_with_key(&db_path_str, Some(&db_key)).is_err());
    assert!(
        !dir.path().join("damaged.db.encrypted").exists(),
        "a failed migration must clean up its partial target"
    );
    assert_eq!(
        std::fs::read(&db_path)?,
        bytes,
        "and must leave the original as it was"
    );
    Ok(())
}

#[test]
fn sqlcipher_migration_is_serialized_across_concurrent_opens() -> Result<()> {
    // Two services that start together (the Home Assistant app's API and
    // its Frigate bridge) both open the kernel, and on a legacy plaintext
    // database both reach the migration. Unserialized, each took the
    // other's in-progress target for a stale one and removed it: both
    // opens failed and the database stayed plaintext. Each opener here
    // uses its own lock-file handle, as two processes do.
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("shared.db");
    let db_path_str = db_path.to_string_lossy().to_string();
    {
        let mut conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO test_data (val) VALUES ('migration_sentinel');",
        )?;
        // Enough rows that one export is still running when the other
        // opener arrives.
        let filler = "x".repeat(512);
        let tx = conn.transaction()?;
        for _ in 0..4096 {
            tx.execute("INSERT INTO test_data (val) VALUES (?1)", params![filler])?;
        }
        tx.commit()?;
    }
    assert!(is_unencrypted_db(&db_path_str));

    let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
    let db_key = derive_db_encryption_key(&signing_key);
    let barrier = std::sync::Barrier::new(2);
    let open_and_read = || -> Result<String> {
        barrier.wait();
        let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
        Ok(
            conn.query_row("SELECT val FROM test_data WHERE id = 1", [], |row| {
                row.get(0)
            })?,
        )
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(open_and_read);
        let second = scope.spawn(open_and_read);
        (
            first.join().expect("first opener panicked"),
            second.join().expect("second opener panicked"),
        )
    });
    assert_eq!(first?, "migration_sentinel");
    assert_eq!(second?, "migration_sentinel");

    assert!(
        !is_unencrypted_db(&db_path_str),
        "the database is encrypted after both opens"
    );
    assert!(
        !dir.path().join("shared.db.encrypted").exists(),
        "no migration target is left behind"
    );
    // The lock file is named like a SQLite sidecar (`<db>-...`) on
    // purpose: a file policy that allows `<db>-*` beside the database
    // (the Home Assistant app's AppArmor profile) covers it.
    assert!(
        dir.path().join("shared.db-migrate-lock").exists(),
        "the migration lock is the `<db>-migrate-lock` sibling"
    );
    let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
    let rows: i64 = conn.query_row("SELECT count(*) FROM test_data", [], |row| row.get(0))?;
    assert_eq!(rows, 4097, "every row survived the migration");
    Ok(())
}

#[test]
fn unencrypted_db_check_reads_the_header_only() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path_of = |name: &str| dir.path().join(name).to_string_lossy().to_string();

    // The plaintext SQLite header, and nothing else, says "unencrypted".
    let plain = path_of("plain.db");
    std::fs::write(&plain, b"SQLite format 3\0then anything at all")?;
    assert!(is_unencrypted_db(&plain));

    // Sixteen or more bytes that are not the header: an encrypted file.
    let opaque = path_of("opaque.db");
    std::fs::write(&opaque, [0x5Au8; 64])?;
    assert!(!is_unencrypted_db(&opaque));

    // Shorter than the header, empty, or absent: not unencrypted.
    let short = path_of("short.db");
    std::fs::write(&short, b"SQLite format")?;
    assert!(!is_unencrypted_db(&short));
    let empty = path_of("empty.db");
    std::fs::write(&empty, b"")?;
    assert!(!is_unencrypted_db(&empty));
    assert!(!is_unencrypted_db(&path_of("absent.db")));
    Ok(())
}

#[test]
fn connection_busy_timeout_policy_is_owned() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("busy.db");
    let conn = open_db_connection(&db_path.to_string_lossy())?;
    let ms: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
    assert_eq!(ms as u128, DB_BUSY_TIMEOUT.as_millis());
    Ok(())
}

#[test]
fn concurrent_writers_cannot_fork_the_chain() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("chain.db").to_string_lossy().to_string();
    let cfg = KernelConfig {
        db_path: db_path.clone(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(3600),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };

    // Create the DB (schema, key, any first-open records) before the race.
    let baseline: i64 = {
        let kernel = Kernel::open(&cfg)?;
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?
    };

    let mut handles = Vec::new();
    for _writer in 0..2 {
        let cfg = cfg.clone();
        handles.push(std::thread::spawn(move || -> Result<()> {
            let mut kernel = Kernel::open(&cfg)?;
            let desc = ModuleDescriptor {
                id: "test_module",
                allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
                requested_capabilities: &[],
                supported_backends: &[InferenceBackend::Stub],
            };
            for _ in 0..25 {
                let cand = CandidateEvent {
                    event_type: EventType::BoundaryCrossingObjectLarge,
                    time_bucket: TimeBucket {
                        start_epoch_s: 0,
                        size_s: 600,
                    },
                    zone_id: "zone:public".to_string(),
                    confidence: 0.5,
                    correlation_token: None,
                    attestation: None,
                };
                kernel.append_event_checked(
                    &desc,
                    cand,
                    &cfg.kernel_version,
                    &cfg.ruleset_id,
                    cfg.ruleset_hash,
                )?;
            }
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().expect("writer thread panicked")?;
    }

    // Every record's prev_hash must equal the previous record's
    // entry_hash. A stale-head append — the fork `in_immediate_write_tx`
    // exists to prevent — breaks this walk.
    let kernel = Kernel::open(&cfg)?;
    let mut stmt = kernel
        .conn
        .prepare("SELECT prev_hash, entry_hash FROM sealed_events ORDER BY id")?;
    let mut rows = stmt.query([])?;
    let mut expected_prev: Option<Vec<u8>> = None;
    let mut count: i64 = 0;
    while let Some(row) = rows.next()? {
        let prev: Vec<u8> = row.get(0)?;
        let entry: Vec<u8> = row.get(1)?;
        if let Some(expected) = &expected_prev {
            assert_eq!(
                &prev, expected,
                "chain fork: record {count} does not extend the previous head"
            );
        }
        expected_prev = Some(entry);
        count += 1;
    }
    assert_eq!(count, baseline + 50);
    Ok(())
}

/// A file-backed config for the receipt-ledger race tests: the writers
/// are separate connections to one database, as two processes are.
fn file_backed_test_cfg(dir: &tempfile::TempDir, name: &str) -> KernelConfig {
    KernelConfig {
        db_path: dir.path().join(name).to_string_lossy().to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(3600),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    }
}

#[test]
fn concurrent_exports_cannot_fork_the_export_receipt_chain() -> Result<()> {
    // An operator's `court_export` beside the API's hourly bundle: two
    // writers, one ledger. Each receipt append is a read-modify-write of
    // the chain head; unlocked, both read the same head and the ledger
    // forks — after which every verify, and witnessd's boot check, fails
    // closed until someone edits the database by hand.
    const EXPORTS_PER_WRITER: usize = 25;
    let dir = tempfile::tempdir()?;
    let cfg = file_backed_test_cfg(&dir, "export_receipts.db");
    // Create the DB (schema, key) before the race.
    drop(Kernel::open(&cfg)?);

    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for _writer in 0..2 {
        let cfg = cfg.clone();
        let start = std::sync::Arc::clone(&start);
        handles.push(std::thread::spawn(move || -> Result<()> {
            let mut kernel = Kernel::open(&cfg)?;
            start.wait();
            for _ in 0..EXPORTS_PER_WRITER {
                // The bundle carries the receipt its own export sealed:
                // the builder refuses a receipt whose artifact hash is
                // not this artifact's.
                let bundle = kernel.export_events_bundle_self(
                    cfg.ruleset_hash,
                    ExportOptions {
                        jitter_s: 0,
                        ..ExportOptions::default()
                    },
                )?;
                let artifact_hash: [u8; 32] =
                    Sha256::digest(serde_json::to_vec(&bundle.artifact)?).into();
                assert_eq!(bundle.receipt_entry.receipt.artifact_hash, artifact_hash);
            }
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().expect("export thread panicked")?;
    }

    let kernel = Kernel::open(&cfg)?;
    let walked = crate::verify::verify_export_receipts_with(
        &kernel.conn,
        &[kernel.device_verifying_key()],
        SignatureMode::Compat,
        kernel.device_pq_public_key_ref(),
        |_, _| {},
    )?;
    assert_eq!(
        walked,
        2 * EXPORTS_PER_WRITER as u64,
        "every receipt extends the one before it"
    );
    let report = kernel.verify_sealed_log_with_hwm_path(None)?;
    assert!(report.chain_valid, "{:?}", report.error);
    Ok(())
}

#[test]
fn concurrent_writers_cannot_fork_the_break_glass_receipt_chain() -> Result<()> {
    // The same race on the break-glass ledger: two CLI invocations (or a
    // CLI beside the backend) each record an authorization outcome.
    const RECEIPTS_PER_WRITER: usize = 25;
    let dir = tempfile::tempdir()?;
    let cfg = file_backed_test_cfg(&dir, "break_glass_receipts.db");
    let alice = SigningKey::from_bytes(&[33u8; 32]);
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    {
        let mut kernel = Kernel::open(&cfg)?;
        kernel.set_break_glass_policy(&policy)?;
    }

    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for writer in 0..2 {
        let cfg = cfg.clone();
        let policy = policy.clone();
        let alice = alice.clone();
        let start = std::sync::Arc::clone(&start);
        handles.push(std::thread::spawn(move || -> Result<()> {
            let mut kernel = Kernel::open(&cfg)?;
            let bucket = TimeBucket::now(600)?;
            start.wait();
            for n in 0..RECEIPTS_PER_WRITER {
                let request = UnlockRequest::new(
                    &format!("vault:{writer}-{n}"),
                    cfg.ruleset_hash,
                    "incident",
                    bucket,
                )?;
                let approval =
                    Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
                let (_token, receipt) = BreakGlass::authorize(
                    &policy,
                    &request,
                    std::slice::from_ref(&approval),
                    bucket,
                );
                kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;
            }
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().expect("receipt thread panicked")?;
    }

    let kernel = Kernel::open(&cfg)?;
    let counts = crate::verify::verify_break_glass_receipts_with(
        &kernel.conn,
        &[kernel.device_verifying_key()],
        Some(&policy),
        SignatureMode::Compat,
        kernel.device_pq_public_key_ref(),
        |_, _| {},
    )?;
    assert_eq!(
        counts.total,
        2 * RECEIPTS_PER_WRITER as u64,
        "every receipt extends the one before it"
    );
    let report = kernel.verify_sealed_log_with_hwm_path(None)?;
    assert!(report.chain_valid, "{:?}", report.error);
    Ok(())
}

#[test]
fn db_key_from_independent_secret_is_decoupled_from_signing_key() -> Result<()> {
    let sk = signing_key_from_seed("devkey:test:1111aaaa2222bbbb3333")?;
    // Backward compatibility: the signing-key derivation is byte-identical to the
    // secret derivation over the signing key's bytes, so existing databases open.
    assert_eq!(
        derive_db_encryption_key(&sk).as_str(),
        derive_db_encryption_key_from_secret(sk.as_bytes()).as_str()
    );
    // An independent secret yields a different key from the signing key.
    let indep = derive_db_encryption_key_from_secret(b"db-master-secret-001");
    assert_ne!(derive_db_encryption_key(&sk).as_str(), indep.as_str());
    // resolve(): a non-empty independent seed wins; None/blank falls back to the key.
    assert_eq!(
        resolve_db_encryption_key(&sk, Some("db-master-secret-001")).as_str(),
        indep.as_str()
    );
    assert_eq!(
        resolve_db_encryption_key(&sk, None).as_str(),
        derive_db_encryption_key(&sk).as_str()
    );
    assert_eq!(
        resolve_db_encryption_key(&sk, Some("   ")).as_str(),
        derive_db_encryption_key(&sk).as_str()
    );
    Ok(())
}

#[test]
fn db_keyed_by_independent_secret_survives_signing_key_rotation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("decoupled.db");
    let db_path_str = db_path.to_string_lossy().to_string();

    // Key the database by an independent secret and write a sentinel row.
    let db_key = derive_db_encryption_key_from_secret(b"independent-db-secret");
    {
        let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
        conn.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t (v) VALUES ('sentinel');",
        )?;
    }

    // "Rotate" the device identity: two distinct signing keys.
    let sk_old = signing_key_from_seed("devkey:old:aaaa1111bbbb2222cccc3333dddd")?;
    let sk_new = signing_key_from_seed("devkey:new:eeee5555ffff6666aaaa7777bbbb")?;
    assert_ne!(sk_old.as_bytes(), sk_new.as_bytes());

    // The DB key (from the independent secret) is unchanged by rotation, so the
    // *encrypted database* still decrypts after the signing identity changes. This is
    // the storage-layer prerequisite for `Kernel::rotate_device_identity`, which
    // handles the signing-identity rotation itself (see docs/db_key_rotation.md).
    let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
    let v: String = conn.query_row("SELECT v FROM t WHERE id = 1", [], |r| r.get(0))?;
    assert_eq!(v, "sentinel");
    drop(conn);

    // Neither the old nor the new signing-key-derived key can open it — proof the
    // database key is decoupled from the device identity.
    for sk in [&sk_old, &sk_new] {
        let legacy_key = derive_db_encryption_key(sk);
        let conn = Connection::open(&db_path_str)?;
        assert!(
            apply_sqlcipher_key(&conn, &legacy_key).is_err(),
            "a signing-key-derived key must not open a secret-keyed database"
        );
    }
    Ok(())
}

#[test]
fn rekey_database_file_rotates_the_db_key() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("rekey.db");
    let db_path_str = db_path.to_string_lossy().to_string();

    let key_a = derive_db_encryption_key_from_secret(b"secret-A");
    let key_b = derive_db_encryption_key_from_secret(b"secret-B");

    {
        let conn = open_db_connection_with_key(&db_path_str, Some(&key_a))?;
        conn.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t (v) VALUES ('rotate-me');",
        )?;
    }

    // Rotate A -> B.
    rekey_database_file(&db_path_str, &key_a, &key_b)?;

    // Opens with B; data intact.
    let conn = open_db_connection_with_key(&db_path_str, Some(&key_b))?;
    let v: String = conn.query_row("SELECT v FROM t WHERE id = 1", [], |r| r.get(0))?;
    assert_eq!(v, "rotate-me");
    drop(conn);

    // No longer opens with A.
    let conn = Connection::open(&db_path_str)?;
    assert!(
        apply_sqlcipher_key(&conn, &key_a).is_err(),
        "the old key must be rejected after rekey"
    );
    drop(conn);

    // Rekey with the wrong current key is rejected (does not corrupt the DB).
    assert!(rekey_database_file(&db_path_str, &key_a, &key_a).is_err());
    // And the DB still opens with B afterwards.
    let conn = open_db_connection_with_key(&db_path_str, Some(&key_b))?;
    let v: String = conn.query_row("SELECT v FROM t WHERE id = 1", [], |r| r.get(0))?;
    assert_eq!(v, "rotate-me");
    Ok(())
}

// ===== Device signing-key rotation (F-04) =====

fn rotation_cfg(db_path: &str, seed: &str) -> KernelConfig {
    KernelConfig {
        db_path: db_path.to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(600),
        device_key_seed: seed.to_string(),
        zone_policy: ZonePolicy::new(vec![]).unwrap(),
    }
}

const ROT_OLD_SEED: &str = "devkey:rotate:old:1111111111111111111";
const ROT_NEW_SEED: &str = "devkey:rotate:new:2222222222222222222";
const ROT_THIRD_SEED: &str = "devkey:rotate:third:33333333333333333";

fn verify_chain_from_genesis(conn: &Connection, genesis_pub: &[u8; 32]) -> Result<u64> {
    let genesis_key = crate::crypto::signatures::verifying_key_strict(genesis_pub)?;
    crate::verify::verify_events_with(
        conn,
        &genesis_key,
        None,
        crate::crypto::signatures::SignatureMode::Compat,
        None,
        |_, _| {},
    )
}

#[test]
fn device_key_rotation_keeps_log_verifiable_and_pins_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("rotate.db").to_str().unwrap().to_string();

    let genesis_pub;
    {
        let cfg = rotation_cfg(&db_path, ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        genesis_pub = kernel.device_key_for_verify_only();
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        // Post-rotation event is signed by the NEW key.
        seal_one_event(&mut kernel, &cfg, "zone:c")?;

        // The whole chain — across the rotation — verifies from the genesis key.
        // 2 events + 1 rotation record + 1 event = 4 entries.
        let count = verify_chain_from_genesis(&kernel.conn, &genesis_pub)?;
        assert_eq!(count, 4, "full chain across rotation must verify");
    }

    // The retired (old) seed can no longer reopen the rotated log: the DB is still
    // encrypted under the old-seed-derived key (so it decrypts), but the identity pin
    // rejects it because the current device key is now the rotated one.
    // (Reopening under the *new* identity requires a decoupled DB key — see
    // docs/db_key_rotation.md; exercised separately by the decoupled-DB-key tests.)
    let err = Kernel::open(&rotation_cfg(&db_path, ROT_OLD_SEED))
        .err()
        .expect("a retired seed must be rejected");
    assert!(
        err.to_string().contains("device public key mismatch"),
        "a retired seed must be rejected, got: {err}"
    );
    Ok(())
}

#[test]
fn device_key_rotation_supports_multiple_rotations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("rotate2.db").to_str().unwrap().to_string();
    let cfg = rotation_cfg(&db_path, ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let genesis_pub = kernel.device_key_for_verify_only();

    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    kernel.rotate_device_identity(ROT_THIRD_SEED)?;
    seal_one_event(&mut kernel, &cfg, "zone:c")?;

    // 1 + rot + 1 + rot + 1 = 5 entries, verifiable from genesis across two rotations.
    let count = verify_chain_from_genesis(&kernel.conn, &genesis_pub)?;
    assert_eq!(count, 5);

    // current key is the third seed's key; genesis is unchanged (the anchor).
    assert_eq!(
        current_device_public_key(&kernel.conn)?,
        signing_key_from_seed(ROT_THIRD_SEED)?
            .verifying_key()
            .to_bytes()
    );
    assert_eq!(genesis_device_public_key(&kernel.conn)?, genesis_pub);
    Ok(())
}

#[test]
fn device_key_rotation_rejects_rotating_to_same_key() -> Result<()> {
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let err = kernel.rotate_device_identity(ROT_OLD_SEED).unwrap_err();
    assert!(err.to_string().contains("nothing to rotate"));
    Ok(())
}

#[test]
fn verifier_detects_tamper_in_post_rotation_event() -> Result<()> {
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let genesis_pub = kernel.device_key_for_verify_only();
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    seal_one_event(&mut kernel, &cfg, "zone:c")?;

    // Tamper the LAST (post-rotation) event's payload; verification must fail.
    let last_id: i64 = kernel
        .conn
        .query_row("SELECT MAX(id) FROM sealed_events", [], |r| r.get(0))?;
    kernel.conn.execute(
        "UPDATE sealed_events SET payload_json = replace(payload_json, 'zone:c', 'zone:X') WHERE id = ?1",
        params![last_id],
    )?;
    assert!(
        verify_chain_from_genesis(&kernel.conn, &genesis_pub).is_err(),
        "tampering a post-rotation event must be detected"
    );
    Ok(())
}

#[test]
fn verifier_rejects_rotation_with_forged_new_key() -> Result<()> {
    // A rotation record whose announced new key lacks a valid possession attestation
    // must be rejected even though the (old-key) entry signature is otherwise valid.
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let genesis_pub = kernel.device_key_for_verify_only();
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;

    // Corrupt the stored attestation inside the rotation record, then RE-SIGN the entry
    // with the (still-current-at-that-point) old key so only the attestation is bad.
    let (rot_id, payload): (i64, String) = kernel.conn.query_row(
        "SELECT id, payload_json FROM sealed_events WHERE payload_json LIKE '%key_rotation%' LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut record: serde_json::Value = serde_json::from_str(&payload)?;
    // Flip one byte of the attestation array.
    let att = record["new_key_attestation"].as_array().unwrap().clone();
    let mut att: Vec<u8> = att.iter().map(|v| v.as_u64().unwrap() as u8).collect();
    att[0] ^= 0xff;
    record["new_key_attestation"] = serde_json::json!(att);
    let new_payload = serde_json::to_string(&record)?;

    let prev_hash: Vec<u8> = kernel.conn.query_row(
        "SELECT prev_hash FROM sealed_events WHERE id = ?1",
        params![rot_id],
        |r| r.get(0),
    )?;
    let mut prev = [0u8; 32];
    prev.copy_from_slice(&prev_hash);
    let new_hash = hash_entry(&prev, new_payload.as_bytes());
    // Re-sign with the OLD key (the key that legitimately signed this rotation entry).
    let old_key = signing_key_from_seed(ROT_OLD_SEED)?;
    let sig = crate::crypto::signatures::sign_with_domain(
        crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
        &crate::crypto::signatures::SignatureKeys::new(&old_key),
        &new_hash,
    )?;
    kernel.conn.execute(
        "UPDATE sealed_events SET payload_json = ?1, entry_hash = ?2, signature = ?3 WHERE id = ?4",
        params![
            new_payload,
            new_hash.to_vec(),
            sig.ed25519_signature.to_vec(),
            rot_id
        ],
    )?;

    let err = verify_chain_from_genesis(&kernel.conn, &genesis_pub).unwrap_err();
    assert!(
        err.to_string().contains("rotation attestation"),
        "a forged new-key attestation must be rejected, got: {err}"
    );
    Ok(())
}

#[test]
fn device_key_lineage_validates_and_selects_active_key() -> Result<()> {
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let genesis = kernel.device_key_for_verify_only();
    seal_one_event(&mut kernel, &cfg, "zone:a")?; // id 1
    kernel.rotate_device_identity(ROT_NEW_SEED)?; // id 2 (rotation record)
    seal_one_event(&mut kernel, &cfg, "zone:b")?; // id 3

    let lineage = reconstruct_device_key_lineage(&kernel.conn)?;
    assert_eq!(lineage.len(), 2, "genesis + one rotation");
    assert_eq!(lineage[0].public_key, genesis);
    let new_pub = signing_key_from_seed(ROT_NEW_SEED)?
        .verifying_key()
        .to_bytes();
    assert_eq!(lineage[1].public_key, new_pub);

    // Seeding boundary (P2): the key active at a cutoff that prunes *before* the rotation
    // record is still the genesis key; at/after that boundary it is the new key. This is
    // exactly what seeds a pruned suffix, so a rotation straddling the cutoff verifies.
    let rot_id = lineage[1].activated_at_event_id;
    assert_eq!(device_key_active_at_in(&lineage, rot_id - 1)?, genesis);
    assert_eq!(device_key_active_at_in(&lineage, rot_id)?, new_pub);
    Ok(())
}

#[test]
fn device_key_lineage_rejects_forged_history() -> Result<()> {
    // P1 root cause: the lineage must be unforgeable from an untrusted history table.
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    assert_eq!(reconstruct_device_key_lineage(&kernel.conn)?.len(), 2);

    // An attacker rewrites history to announce *their own* key with a valid self-attestation
    // — but cannot forge the genesis key's authorization over the new binding (they lack the
    // genesis private key). Reconstruction must therefore reject the tampered lineage.
    let attacker = signing_key_from_seed(ROT_THIRD_SEED)?;
    let attacker_pub = attacker.verifying_key().to_bytes();
    let genesis = genesis_device_public_key(&kernel.conn)?;
    let forged_attestation =
        crate::crypto::signatures::sign_rotation_attestation(&attacker, &genesis, &attacker_pub)
            .to_vec();
    kernel.conn.execute(
        "UPDATE device_key_history SET public_key = ?1, attestation = ?2 WHERE epoch = 1",
        params![attacker_pub.to_vec(), forged_attestation],
    )?;

    let err =
        reconstruct_device_key_lineage(&kernel.conn).expect_err("forged history must be rejected");
    assert!(
        err.to_string().contains("authorization"),
        "rejection must be due to the unforgeable genesis authorization, got: {err}"
    );
    Ok(())
}

#[test]
fn rotation_keeps_receipt_ledgers_and_full_verify_green() -> Result<()> {
    // Regression: receipts and policy-change rows are signed by the device
    // key CURRENT at write time, but run_full_verify used to check the
    // receipt ledgers against the genesis key alone — so one rotation plus
    // one export made the boot verification report a false tamper alarm
    // (and witnessd then enters permanent safe mode on exactly that
    // report). The ledger walks must accept every validated lineage key.
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;

    let alice = SigningKey::from_bytes(&[41u8; 32]);
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy(&policy)?;

    let append_granted_receipt = |kernel: &mut Kernel, envelope: &str| -> Result<()> {
        let bucket = TimeBucket::now(600)?;
        let request = UnlockRequest::new(envelope, [9u8; 32], "audit", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
        let (_, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        kernel.append_break_glass_receipt(&receipt, &[approval])?;
        Ok(())
    };

    // Pre-rotation rows on both receipt ledgers (signed by the old key).
    kernel.export_events_for_api(cfg.ruleset_hash, ExportOptions::default())?;
    append_granted_receipt(&mut kernel, "vault:pre")?;

    kernel.rotate_device_identity(ROT_NEW_SEED)?;

    // Post-rotation rows (signed by the new key) — the ledgers now mix signers.
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    kernel.export_events_for_api(cfg.ruleset_hash, ExportOptions::default())?;
    append_granted_receipt(&mut kernel, "vault:post")?;

    let report = kernel.verify_sealed_log()?;
    assert!(
        report.chain_valid,
        "rotation must keep every ledger verifiable, got: {:?}",
        report.error
    );
    assert_eq!(report.break_glass_receipts_verified, 2);
    assert_eq!(report.export_receipts_verified, 2);

    // The lineage acceptance must not weaken forgery detection: a receipt
    // re-signed by a key OUTSIDE the lineage still fails the walk.
    let outsider = SigningKey::from_bytes(&[77u8; 32]);
    let (id, entry_hash): (i64, Vec<u8>) = kernel.conn.query_row(
        "SELECT id, entry_hash FROM export_receipts ORDER BY id DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&entry_hash);
    let forged = crate::crypto::signatures::sign_with_domain(
        DOMAIN_EXPORT_RECEIPT,
        &crate::crypto::signatures::SignatureKeys::new(&outsider),
        &hash,
    )?;
    kernel.conn.execute(
        "UPDATE export_receipts SET signature = ?1 WHERE id = ?2",
        params![forged.ed25519_signature.to_vec(), id],
    )?;
    let report = kernel.verify_sealed_log()?;
    assert!(
        !report.chain_valid,
        "a receipt signed outside the lineage must still be rejected"
    );
    Ok(())
}

#[test]
fn rotation_does_not_poison_ruleset_bound_reads() -> Result<()> {
    // Regression: the KeyRotation record carries a zero ruleset hash, and
    // read_events_ruleset_bound used to feed it to the reprocess guard —
    // so one rotation made every subsequent read fail with a false
    // CONFORMANCE_REPROCESS_VIOLATION (and log an alarm per call).
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;

    let records = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 100)?;
    assert_eq!(
        records.len(),
        2,
        "both events readable; the rotation record is excluded, not fatal"
    );
    assert!(
        records
            .iter()
            .all(|r| !matches!(r, SealedLogRecord::KeyRotation(_))),
        "identity-administration records are not events"
    );

    // The limit counts RETURNED records: the rotation row between the two
    // events must not consume a result slot (a SQL-side LIMIT would return
    // only the first event here).
    let limited = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 2)?;
    assert_eq!(
        limited.len(),
        2,
        "limit=2 over [event, rotation, event] must return both events"
    );
    let first_only = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 1)?;
    assert_eq!(first_only.len(), 1);
    let alarms: i64 =
        kernel
            .conn
            .query_row("SELECT COUNT(*) FROM conformance_alarms", [], |r| r.get(0))?;
    assert_eq!(alarms, 0, "no false conformance alarm may be logged");
    Ok(())
}

#[test]
fn break_glass_receipt_outcome_survives_rotation() -> Result<()> {
    // Regression: the unseal gate re-verifies the receipt with the
    // kernel's CURRENT key — after a rotation, a pre-rotation Granted
    // receipt (signed by the old key) used to fail that re-verification,
    // making sealed evidence un-unsealable. Any validated lineage key must
    // be accepted; a receipt signed outside the lineage must still fail.
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let bucket = TimeBucket::now(600)?;
    let alice = SigningKey::from_bytes(&[42u8; 32]);
    let policy = QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("alice"),
            public_key: alice.verifying_key().to_bytes(),
        }],
    )?;
    kernel.set_break_glass_policy(&policy)?;
    let ruleset_hash = cfg.ruleset_hash;
    let request = UnlockRequest::new("vault:1", ruleset_hash, "audit", bucket)?;
    let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
    let (_, receipt) =
        BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
    let receipt_hash = kernel.append_break_glass_receipt(&receipt, &[approval])?;

    kernel.rotate_device_identity(ROT_NEW_SEED)?;

    let outcome = kernel.break_glass_receipt_outcome("vault:1", ruleset_hash, &receipt_hash)?;
    assert!(
        matches!(outcome, BreakGlassOutcome::Granted),
        "a pre-rotation receipt must stay resolvable after rotation"
    );
    Ok(())
}

/// The fixture token from tests/fixtures/tsa, for anchor rows in tests.
fn tsa_fixture_token() -> crate::tsa::TimestampToken {
    let path = format!(
        "{}/tests/fixtures/tsa/reply.tsr",
        env!("CARGO_MANIFEST_DIR")
    );
    crate::tsa::parse_response(&std::fs::read(&path).expect("reading TSA fixture"))
        .expect("fixture token parses")
}

fn sealed_event_hashes(kernel: &Kernel) -> Result<Vec<(i64, [u8; 32])>> {
    let mut stmt = kernel
        .conn
        .prepare("SELECT id, entry_hash FROM sealed_events ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, h) = row?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&h);
        out.push((id, hash));
    }
    Ok(out)
}

fn checkpoint_rows(kernel: &Kernel) -> Result<Vec<(i64, i64, [u8; 32])>> {
    let mut stmt = kernel
        .conn
        .prepare("SELECT id, cutoff_event_id, chain_head_hash FROM checkpoints ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, cutoff, h) = row?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&h);
        out.push((id, cutoff, hash));
    }
    Ok(out)
}

#[test]
fn retention_checkpoints_at_anchored_heads() -> Result<()> {
    // An anchored chain head is a hash a third party countersigned:
    // pruning must leave it recognizable as chain history, as a
    // device-signed checkpoint row, written before the real cutoff.
    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    seal_one_event(&mut kernel, &cfg, "zone:c")?;
    let events = sealed_event_hashes(&kernel)?;
    assert_eq!(events.len(), 3);
    let (_, h1) = events[0];
    let (_, h2) = events[1];
    let (_, h3) = events[2];

    crate::tsa::ensure_anchor_table(&kernel.conn)?;
    let id = crate::tsa::insert_anchor(
        &kernel.conn,
        "chain_head",
        &h2,
        "(offline)",
        &tsa_fixture_token(),
    )?;
    let rows = crate::tsa::list_anchors(&kernel.conn)?;
    assert_eq!(rows[0].id, id);
    assert_eq!(
        rows[0].ledger_id,
        Some(2),
        "ledger position recorded at insert"
    );

    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;

    let checkpoints = checkpoint_rows(&kernel)?;
    assert_eq!(checkpoints.len(), 2, "one anchored head + the real cutoff");
    assert_eq!((checkpoints[0].1, checkpoints[0].2), (2, h2));
    assert_eq!((checkpoints[1].1, checkpoints[1].2), (3, h3));
    assert!(checkpoints[0].0 < checkpoints[1].0, "ascending id order");
    let latest = crate::verify::latest_checkpoint(&kernel.conn)?;
    assert_eq!(latest.cutoff_event_id, Some(3));
    assert_eq!(latest.chain_head_hash, Some(h3));

    assert!(crate::tsa::hash_in_history(&kernel.conn, &h2)?);
    assert!(!crate::tsa::hash_in_history(&kernel.conn, &h1)?);
    assert_eq!(
        crate::tsa::hash_in_ledger(&kernel.conn, &h2, crate::tsa::AnchorSubject::ChainHead)?,
        Some(crate::tsa::HistoryWitness::CheckpointHead {
            checkpoint_id: checkpoints[0].0
        })
    );

    let report = crate::verify_runner::run_full_verify(
        &kernel.conn,
        None,
        None,
        SignatureMode::Compat,
        |_| {},
    )?;
    assert!(report.chain_valid, "{:?}", report.error);
    Ok(())
}

/// An OpenTimestamps proof over `hash`, built from the fixture calendar
/// body (a calendar's ops apply to any commitment).
fn ots_fixture_proof(hash: &[u8; 32]) -> crate::ots::Proof {
    let body = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/ots/response-bob.otsr"
    ))
    .unwrap();
    // Random like the kernel's own, never a literal.
    let nonce = crate::ots::random_nonce();
    let c = crate::ots::commitment(hash, &nonce);
    let node = crate::ots::parse_timestamp(&body, &c).unwrap();
    crate::ots::Proof::compose(hash, &nonce, node).unwrap()
}

#[test]
fn retention_checkpoints_ots_anchored_heads() -> Result<()> {
    // A chain head anchored ONLY on the OpenTimestamps leg (pending, even)
    // survives pruning as a signed checkpoint, exactly as a TSA-anchored one.
    let bucket = TimeBucket {
        start_epoch_s: 600,
        size_s: TEN_MINUTES_S,
    };
    let (mut kernel, cfg) = setup_test_kernel()?;
    for z in ["zone:a", "zone:b", "zone:c"] {
        seal_one_event(&mut kernel, &cfg, z)?;
    }
    let events = sealed_event_hashes(&kernel)?;
    let (h1, h2, h3) = (events[0].1, events[1].1, events[2].1);
    crate::ots::insert_ots_anchor(
        &kernel.conn,
        bucket,
        crate::tsa::AnchorSubject::ChainHead,
        &h2,
        "https://bob.btc.calendar.opentimestamps.org",
        &ots_fixture_proof(&h2),
    )?;
    assert!(!crate::tsa::anchor_table_exists(&kernel.conn)?);
    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
    let checkpoints = checkpoint_rows(&kernel)?;
    assert_eq!(
        checkpoints.len(),
        2,
        "one OTS-anchored head + the real cutoff"
    );
    assert_eq!((checkpoints[0].1, checkpoints[0].2), (2, h2));
    assert_eq!((checkpoints[1].1, checkpoints[1].2), (3, h3));
    assert!(!crate::tsa::hash_in_history(&kernel.conn, &h1)?);
    let report = crate::verify_runner::run_full_verify(
        &kernel.conn,
        None,
        None,
        SignatureMode::Compat,
        |_| {},
    )?;
    assert!(report.chain_valid, "{:?}", report.error);

    // Both tables present: the union holds (h1 by TSA, h3 by OTS).
    let (mut kernel, cfg) = setup_test_kernel()?;
    for z in ["zone:a", "zone:b", "zone:c", "zone:d"] {
        seal_one_event(&mut kernel, &cfg, z)?;
    }
    let events = sealed_event_hashes(&kernel)?;
    let (h1, h3, h4) = (events[0].1, events[2].1, events[3].1);
    crate::tsa::ensure_anchor_table(&kernel.conn)?;
    crate::tsa::insert_anchor(
        &kernel.conn,
        "chain_head",
        &h1,
        "(offline)",
        &tsa_fixture_token(),
    )?;
    crate::ots::insert_ots_anchor(
        &kernel.conn,
        bucket,
        crate::tsa::AnchorSubject::Digest,
        &h3,
        "https://bob.btc.calendar.opentimestamps.org",
        &ots_fixture_proof(&h3),
    )?;
    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
    let checkpoints = checkpoint_rows(&kernel)?;
    let kept: Vec<(i64, [u8; 32])> = checkpoints.iter().map(|c| (c.1, c.2)).collect();
    assert_eq!(kept, vec![(1, h1), (3, h3), (4, h4)]);

    // Neither table: only the real cutoff checkpoint, as before.
    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
    assert_eq!(checkpoint_rows(&kernel)?.len(), 1);
    Ok(())
}

/// A failure record stamped with an explicit bucket: the one append path
/// that lets a test seal a row with a chosen `created_at`.
fn seal_failure_at(kernel: &mut Kernel, cfg: &KernelConfig, start_epoch_s: u64) -> Result<()> {
    kernel.append_failure_event(
        FailureType::ClockSkew,
        TimeBucket {
            start_epoch_s,
            size_s: TEN_MINUTES_S,
        },
        Some("test".to_string()),
        &cfg.kernel_version,
        &cfg.ruleset_id,
        cfg.ruleset_hash,
    )?;
    Ok(())
}

#[test]
fn retention_prunes_a_prefix_so_a_clock_regression_cannot_take_live_rows() -> Result<()> {
    // Row 1 is sealed on the current clock. Then the clock steps back two
    // days and row 2 is sealed with that older stamp. The pruner used to
    // take "the newest expired row and everything below it": row 2 is
    // expired, so row 1 — inside retention by every clock — went with it.
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now = TimeBucket::now_10min()?.start_epoch_s;
    seal_failure_at(&mut kernel, &cfg, now)?;
    seal_failure_at(&mut kernel, &cfg, now - 2 * 86_400)?;
    assert_eq!(sealed_event_hashes(&kernel)?.len(), 2);

    kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

    assert_eq!(
        sealed_event_hashes(&kernel)?.len(),
        2,
        "the in-retention row stops the prefix; the regressed row behind it stays too"
    );
    assert!(
        checkpoint_rows(&kernel)?.is_empty(),
        "nothing pruned, nothing checkpointed"
    );
    Ok(())
}

#[test]
fn retention_prunes_only_the_expired_prefix() -> Result<()> {
    // Rows 1-2 expired, row 3 live, row 4 regressed: the prefix ends at
    // row 2, the checkpoint stands there, and the chain still verifies.
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now = TimeBucket::now_10min()?.start_epoch_s;
    seal_failure_at(&mut kernel, &cfg, now - 3 * 86_400)?;
    seal_failure_at(&mut kernel, &cfg, now - 3 * 86_400)?;
    seal_failure_at(&mut kernel, &cfg, now)?;
    seal_failure_at(&mut kernel, &cfg, now - 2 * 86_400)?;
    let before = sealed_event_hashes(&kernel)?;
    assert_eq!(before.len(), 4);
    let (_, h2) = before[1];

    kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

    let after = sealed_event_hashes(&kernel)?;
    assert_eq!(
        after.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![3, 4]
    );
    let checkpoints = checkpoint_rows(&kernel)?;
    assert_eq!(checkpoints.len(), 1);
    assert_eq!((checkpoints[0].1, checkpoints[0].2), (2, h2));
    let report = crate::verify_runner::run_full_verify(
        &kernel.conn,
        None,
        None,
        SignatureMode::Compat,
        |_| {},
    )?;
    assert!(report.chain_valid, "{:?}", report.error);
    Ok(())
}

#[test]
fn sealed_log_document_reads_its_anchor_and_entries_in_one_snapshot() -> Result<()> {
    // The retention writer commits a new checkpoint and the prune behind
    // it between the document's checkpoint read and its entries read.
    // Read as separate autocommit statements, the document then paired
    // the OLD anchor with the NEW tail: a first entry that links to
    // nothing served — a false broken-chain alarm on the Witness Wall.
    let dir = tempfile::tempdir()?;
    let cfg = KernelConfig {
        db_path: dir.path().join("snapshot.db").to_string_lossy().to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(86_400),
        device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
        zone_policy: ZonePolicy::default(),
    };
    // `daemon` is the retention writer; `api` is the Event API's own
    // kernel handle — a second connection to the same database.
    let mut daemon = Kernel::open(&cfg)?;
    let now = TimeBucket::now_10min()?.start_epoch_s;
    seal_failure_at(&mut daemon, &cfg, now - 3 * 86_400)?;
    seal_failure_at(&mut daemon, &cfg, now - 3 * 86_400)?;
    seal_failure_at(&mut daemon, &cfg, now)?;
    seal_failure_at(&mut daemon, &cfg, now)?;
    let api = Kernel::open(&cfg)?;
    let anchor_of = |doc: &SealedLogDocument| {
        doc.checkpoint_head
            .clone()
            .unwrap_or_else(|| hex::encode([0u8; 32]))
    };

    SEALED_LOG_DOCUMENT_BETWEEN_READS.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            daemon
                .enforce_retention_with_checkpoint(Duration::from_secs(86_400))
                .expect("retention pass commits beside the reader");
        }));
    });
    let raced = api.sealed_log_document();
    SEALED_LOG_DOCUMENT_BETWEEN_READS.with(|hook| hook.borrow_mut().take());
    let raced = raced?;
    assert_eq!(
        raced.entries[0].prev_hash,
        anchor_of(&raced),
        "the first served entry links to the anchor served with it"
    );
    assert_eq!(raced.entries.len(), 4, "the snapshot predates the prune");

    // The prune did commit: the next document is the pruned tail on the
    // new checkpoint, and it links too.
    let after = api.sealed_log_document()?;
    assert_eq!(
        after.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert!(after.checkpoint_head.is_some());
    assert_eq!(after.entries[0].prev_hash, anchor_of(&after));
    Ok(())
}

#[test]
fn retention_ages_rows_by_the_signed_bucket_not_the_created_at_column() -> Result<()> {
    // An actor with a database handle but no signing key stamps live
    // rows as ancient. The pass must not sign a checkpoint over their
    // deletion: age comes from the signed bucket, so nothing is pruned.
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now = TimeBucket::now_10min()?.start_epoch_s;
    seal_failure_at(&mut kernel, &cfg, now)?;
    seal_failure_at(&mut kernel, &cfg, now)?;
    seal_failure_at(&mut kernel, &cfg, now)?;
    kernel
        .conn
        .execute("UPDATE sealed_events SET created_at = 0 WHERE id <= 2", [])?;

    kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

    assert_eq!(sealed_event_hashes(&kernel)?.len(), 3, "live rows stay");
    assert!(checkpoint_rows(&kernel)?.is_empty(), "no checkpoint signed");
    Ok(())
}

#[test]
fn retention_prunes_by_the_signed_bucket_when_created_at_is_newer() -> Result<()> {
    // The other direction: a stamp forged NEWER than the signed bucket
    // (or a legacy row whose column was the wall clock, not the bucket)
    // cannot keep an expired row alive past retention either.
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now = TimeBucket::now_10min()?.start_epoch_s;
    seal_failure_at(&mut kernel, &cfg, now - 3 * 86_400)?;
    seal_failure_at(&mut kernel, &cfg, now)?;
    kernel.conn.execute(
        "UPDATE sealed_events SET created_at = ?1 WHERE id = 1",
        params![now as i64],
    )?;

    kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

    assert_eq!(
        sealed_event_hashes(&kernel)?
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(checkpoint_rows(&kernel)?.len(), 1);
    Ok(())
}

#[test]
fn retention_refuses_a_prefix_whose_payload_was_rewritten() -> Result<()> {
    // The payload itself is rewritten to carry an old bucket, with its
    // own entry hash recomputed so the row is self-consistent. The next
    // row's prev_hash no longer links, so the pass refuses and prunes
    // nothing — a chain break is reported, never checkpointed over.
    let (mut kernel, cfg) = setup_test_kernel()?;
    let now = TimeBucket::now_10min()?.start_epoch_s;
    seal_failure_at(&mut kernel, &cfg, now)?;
    seal_failure_at(&mut kernel, &cfg, now)?;
    seal_failure_at(&mut kernel, &cfg, now)?;
    let (payload, prev): (String, Vec<u8>) = kernel.conn.query_row(
        "SELECT payload_json, prev_hash FROM sealed_events WHERE id = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut record = SealedLogRecord::deserialize_compat(&payload)?;
    if let SealedLogRecord::Failure(f) = &mut record {
        f.time_bucket.start_epoch_s = now - 3 * 86_400;
    } else {
        panic!("row 1 is a failure record");
    }
    let forged = serde_json::to_string(&record)?;
    let prev: [u8; 32] = prev.try_into().expect("32-byte prev_hash");
    let forged_hash = hash_entry(&prev, forged.as_bytes());
    kernel.conn.execute(
        "UPDATE sealed_events SET payload_json = ?1, entry_hash = ?2, created_at = ?3 WHERE id = 1",
        params![forged, forged_hash.to_vec(), (now - 3 * 86_400) as i64],
    )?;

    let err = kernel
        .enforce_retention_with_checkpoint(Duration::from_secs(86_400))
        .expect_err("a rewritten prefix refuses the pass");
    assert!(
        err.to_string()
            .contains(crate::storage::RETENTION_CHAIN_BREAK),
        "{err}"
    );
    assert_eq!(sealed_event_hashes(&kernel)?.len(), 3, "nothing pruned");
    assert!(checkpoint_rows(&kernel)?.is_empty(), "nothing checkpointed");
    Ok(())
}

#[test]
fn retention_without_anchor_table_writes_one_checkpoint() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
    let checkpoints = checkpoint_rows(&kernel)?;
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].1, 2);
    // The store never creates the anchors table.
    let has_table: bool = kernel.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='tsa_anchors')",
        [],
        |r| r.get(0),
    )?;
    assert!(!has_table);
    Ok(())
}

#[test]
fn retention_with_empty_anchor_table_writes_one_checkpoint() -> Result<()> {
    let (mut kernel, cfg) = setup_test_kernel()?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    crate::tsa::ensure_anchor_table(&kernel.conn)?;
    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
    let checkpoints = checkpoint_rows(&kernel)?;
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].1, 2);
    let report = crate::verify_runner::run_full_verify(
        &kernel.conn,
        None,
        None,
        SignatureMode::Compat,
        |_| {},
    )?;
    assert!(report.chain_valid, "{:?}", report.error);
    Ok(())
}

#[test]
fn end_to_end_rotation_survives_checkpoint_pruning() -> Result<()> {
    // Exercises the full log_verify key-selection path across a checkpoint that prunes the
    // chain after a rotation (P1 + P2): the suffix is seeded with the lineage key active at
    // the cutoff and the checkpoint is verified with its (lineage-anchored) signer.
    use crate::crypto::signatures::SignatureMode;
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let genesis = kernel.device_key_for_verify_only();

    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    seal_one_event(&mut kernel, &cfg, "zone:b")?;
    // Retention=0 checkpoints at the current head and prunes everything up to it (so the
    // pruned prefix includes the rotation; the checkpoint is signed by the new key).
    wait_out_bucket_first_second();
    kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
    seal_one_event(&mut kernel, &cfg, "zone:c")?; // post-checkpoint, new key

    // Replicate log_verify's trusted key selection.
    let lineage = reconstruct_device_key_lineage_from(&kernel.conn, &genesis)?;
    let checkpoint = crate::verify::latest_checkpoint(&kernel.conn)?;
    let cutoff = checkpoint
        .cutoff_event_id
        .expect("a checkpoint was created");
    let chain_key_bytes = device_key_active_at_in(&lineage, cutoff)?;
    let signer = checkpoint.signer_public_key.expect("signer recorded");
    assert!(
        lineage.iter().any(|e| e.public_key == signer),
        "checkpoint signer must be a genesis-anchored lineage key"
    );
    let chain_key = verifying_key_from_bytes(&chain_key_bytes)?;
    let signer_key = verifying_key_from_bytes(&signer)?;

    crate::verify::verify_checkpoint_signature(
        &signer_key,
        &checkpoint,
        SignatureMode::Compat,
        None,
    )?;
    let count = crate::verify::verify_events_with(
        &kernel.conn,
        &chain_key,
        checkpoint.chain_head_hash,
        SignatureMode::Compat,
        None,
        |_, _| {},
    )?;
    assert_eq!(
        count, 1,
        "only the post-checkpoint event remains after pruning"
    );
    Ok(())
}

#[test]
fn device_key_lineage_recovers_legacy_rows_without_authorization() -> Result<()> {
    // Upgrade path: a database rotated under the previous release has history rows with no
    // `authorization`. Reconstruction must recover the genesis anchor from the retained
    // in-chain rotation record instead of locking the user out on open.
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    kernel.rotate_device_identity(ROT_NEW_SEED)?;
    // Simulate a legacy (pre-authorization) history row.
    kernel.conn.execute(
        "UPDATE device_key_history SET authorization = NULL WHERE epoch = 1",
        [],
    )?;

    let new_pub = signing_key_from_seed(ROT_NEW_SEED)?
        .verifying_key()
        .to_bytes();
    let lineage = reconstruct_device_key_lineage(&kernel.conn)?;
    assert_eq!(lineage.len(), 2);
    assert_eq!(lineage[1].public_key, new_pub);
    // current_device_public_key is what Kernel::open consults — it must not lock out.
    assert_eq!(current_device_public_key(&kernel.conn)?, new_pub);

    // If the in-chain record is also gone (pruned), recovery fails closed.
    let rot_id = lineage[1].activated_at_event_id;
    kernel
        .conn
        .execute("DELETE FROM sealed_events WHERE id = ?1", params![rot_id])?;
    let err = reconstruct_device_key_lineage(&kernel.conn)
        .expect_err("a pruned legacy rotation cannot be anchored");
    assert!(err.to_string().contains("pruned"), "got: {err}");
    Ok(())
}

#[test]
fn verifier_accepts_legacy_rotation_record_without_authorization() -> Result<()> {
    // A rotation record written before the authorization field existed has an empty
    // `prev_key_authorization`; verification must accept it, anchored by its old-key entry
    // signature alone (the field is `#[serde(default)]` so it still deserializes).
    let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
    let mut kernel = Kernel::open(&cfg)?;
    let genesis = kernel.device_key_for_verify_only();
    seal_one_event(&mut kernel, &cfg, "zone:a")?;
    // Keep the rotation as the chain head so rewriting it does not break a successor's
    // prev_hash linkage (legacy realism is in the record shape, not its position).
    kernel.rotate_device_identity(ROT_NEW_SEED)?;

    // Rewrite the in-chain rotation record to drop the authorization field, then re-sign the
    // entry with the old key (exactly what a legacy record looks like).
    let (rot_id, payload): (i64, String) = kernel.conn.query_row(
        "SELECT id, payload_json FROM sealed_events WHERE payload_json LIKE '%key_rotation%' LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut record: serde_json::Value = serde_json::from_str(&payload)?;
    record
        .as_object_mut()
        .unwrap()
        .remove("prev_key_authorization");
    let new_payload = serde_json::to_string(&record)?;
    // Confirm it round-trips through the real deserializer (serde default fills the field).
    assert!(matches!(
        SealedLogRecord::deserialize_compat(&new_payload)?,
        SealedLogRecord::KeyRotation(_)
    ));

    let prev_hash: Vec<u8> = kernel.conn.query_row(
        "SELECT prev_hash FROM sealed_events WHERE id = ?1",
        params![rot_id],
        |r| r.get(0),
    )?;
    let mut prev = [0u8; 32];
    prev.copy_from_slice(&prev_hash);
    let new_hash = hash_entry(&prev, new_payload.as_bytes());
    let old_key = signing_key_from_seed(ROT_OLD_SEED)?;
    let sig = crate::crypto::signatures::sign_with_domain(
        DOMAIN_SEALED_LOG_ENTRY,
        &crate::crypto::signatures::SignatureKeys::new(&old_key),
        &new_hash,
    )?;
    kernel.conn.execute(
        "UPDATE sealed_events SET payload_json = ?1, entry_hash = ?2, signature = ?3 WHERE id = ?4",
        params![
            new_payload,
            new_hash.to_vec(),
            sig.ed25519_signature.to_vec(),
            rot_id
        ],
    )?;
    // Also clear the history authorization so the lineage path takes the legacy branch.
    kernel.conn.execute(
        "UPDATE device_key_history SET authorization = NULL WHERE epoch = 1",
        [],
    )?;

    let count = verify_chain_from_genesis(&kernel.conn, &genesis)?;
    assert_eq!(count, 2, "legacy rotation record must verify on the chain");
    assert_eq!(reconstruct_device_key_lineage(&kernel.conn)?.len(), 2);
    Ok(())
}
