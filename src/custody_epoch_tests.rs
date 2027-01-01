//! The custody epoch (spec/quorum_unseal_v2.md §3.5;
//! docs/design/custody_epoch.md): a cooling-off fixed into what the trustees
//! sign, a single-trustee signed veto, an emergency profile at a higher
//! threshold, the notification list, and the frozen shapes that carry them.
//!
//! Offline except where a test names the kernel clock: the unseal gate reads
//! `TimeBucket::now`, so the redemption tests build a grant whose not-before
//! is the current bucket by authorizing it (a pure function) in an earlier,
//! injected bucket.

use anyhow::Result;
use ed25519_dalek::SigningKey;

use crate::break_glass::{
    custody_terms_for, sign_veto, verify_veto, Approval, BreakGlass, BreakGlassOutcome,
    BreakGlassReceipt, CustodyEpoch, CustodyTerms, QuorumPolicy, TrusteeEntry, TrusteeId,
    UnlockRequest, UnsealSchedule, Veto, VetoFile, CUSTODY_TERMS_VERSION, DEFAULT_COOLING_OFF_S,
};
use crate::verify::{
    verify_break_glass_receipts_with, BreakGlassReceiptCounts, FailedLedger, FailureKind,
    VerifyFailure,
};
use crate::{Kernel, KernelConfig, SignatureMode, TimeBucket, ZonePolicy};

const BUCKET: TimeBucket = TimeBucket {
    start_epoch_s: 1_794_312_000,
    size_s: 600,
};

fn alice() -> SigningKey {
    SigningKey::from_bytes(&[0x11; 32])
}
fn bob() -> SigningKey {
    SigningKey::from_bytes(&[0x22; 32])
}
fn carol() -> SigningKey {
    SigningKey::from_bytes(&[0x33; 32])
}
fn mallory() -> SigningKey {
    SigningKey::from_bytes(&[0x44; 32])
}

fn entry(id: &str, key: &SigningKey) -> TrusteeEntry {
    TrusteeEntry {
        id: TrusteeId::new(id),
        public_key: key.verifying_key().to_bytes(),
    }
}

/// 2-of-3 with a cooling-off of `delay_s` and an emergency profile at 3-of-3.
fn policy_with_epoch(delay_s: u64) -> QuorumPolicy {
    let mut policy = QuorumPolicy::new(
        2,
        vec![
            entry("alice", &alice()),
            entry("bob", &bob()),
            entry("carol", &carol()),
        ],
    )
    .expect("2-of-3");
    policy.custody_epoch = Some(CustodyEpoch::new(delay_s, Some(3)));
    policy.validate().expect("valid custody epoch");
    policy
}

fn config() -> KernelConfig {
    KernelConfig {
        db_path: ":memory:".to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: std::time::Duration::from_secs(60),
        device_key_seed: "devkey:test:custodyepoch0123456789ab".to_string(),
        zone_policy: ZonePolicy::default(),
    }
}

fn kernel_with(policy: &QuorumPolicy) -> Result<Kernel> {
    let mut kernel = Kernel::open(&config())?;
    kernel.set_break_glass_policy_gated(policy, &[], BUCKET)?;
    Ok(kernel)
}

fn request_in(bucket: TimeBucket, policy: &QuorumPolicy, emergency: bool) -> UnlockRequest {
    let request = UnlockRequest::new(
        "vault:1",
        KernelConfig::ruleset_hash_from_id("ruleset:test"),
        "incident",
        bucket,
    )
    .expect("request");
    match &policy.custody_epoch {
        Some(epoch) => request.with_schedule(
            UnsealSchedule::for_request(epoch, bucket, emergency).expect("schedule"),
        ),
        None => request,
    }
}

fn approvals(request: &UnlockRequest, keys: &[(&str, SigningKey)]) -> Vec<Approval> {
    keys.iter()
        .map(|(id, key)| Approval::signed(TrusteeId::new(id), request.request_hash(), key))
        .collect()
}

fn walk(kernel: &Kernel, policy: &QuorumPolicy) -> Result<BreakGlassReceiptCounts> {
    verify_break_glass_receipts_with(
        &kernel.conn,
        &[kernel.device_verifying_key()],
        Some(policy),
        SignatureMode::Compat,
        None,
        |_, _| {},
    )
}

fn failure(err: &anyhow::Error) -> (FailureKind, String) {
    let f = err
        .downcast_ref::<VerifyFailure>()
        .expect("a typed verification failure");
    assert_eq!(f.ledger, FailedLedger::BreakGlassReceipts);
    (f.kind, f.detail.clone())
}

/// Sleep past a bucket boundary when within its last seconds, so a short
/// redemption flow does not straddle two buckets.
fn wait_for_bucket_headroom() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let into_bucket = secs % 600;
    if into_bucket > 590 {
        std::thread::sleep(std::time::Duration::from_secs(600 - into_bucket + 1));
    }
}

/// A delayed grant, logged and with a signed token, authorized in `bucket`.
fn delayed_grant(
    kernel: &mut Kernel,
    policy: &QuorumPolicy,
    bucket: TimeBucket,
) -> Result<(crate::BreakGlassToken, [u8; 32], BreakGlassReceipt)> {
    let request = request_in(bucket, policy, false);
    let given = approvals(&request, &[("alice", alice()), ("bob", bob())]);
    let (result, receipt) = BreakGlass::authorize(policy, &request, &given, bucket);
    let mut token = result?;
    let hash = kernel.log_break_glass_receipt(&receipt, &given)?;
    kernel.sign_break_glass_token(&mut token, hash)?;
    Ok((token, hash, receipt))
}

/// A delayed grant whose not-before is the CURRENT bucket: authorized (a
/// pure function) in the bucket `delay + one bucket` ago.
fn grant_due_now(
    kernel: &mut Kernel,
    policy: &QuorumPolicy,
) -> Result<(crate::BreakGlassToken, [u8; 32], BreakGlassReceipt)> {
    let delay = policy.custody_epoch.as_ref().expect("epoch").delay_s;
    let now = TimeBucket::now(600)?;
    let opened = TimeBucket {
        start_epoch_s: now.start_epoch_s - delay - 600,
        size_s: 600,
    };
    let granted = delayed_grant(kernel, policy, opened)?;
    assert_eq!(granted.0.expires_bucket(), now);
    Ok(granted)
}

// ─── Policy terms ─────────────────────────────────────────────────────────

#[test]
fn custody_epoch_validation_refuses_partial_buckets_zero_long_and_weak_emergency() {
    let base = QuorumPolicy::new(
        2,
        vec![
            entry("alice", &alice()),
            entry("bob", &bob()),
            entry("carol", &carol()),
        ],
    )
    .unwrap();
    let with = |delay_s, emergency| {
        let mut p = base.clone();
        p.custody_epoch = Some(CustodyEpoch::new(delay_s, emergency));
        p.validate()
    };
    assert!(with(DEFAULT_COOLING_OFF_S, None).is_ok());
    assert!(with(600, Some(3)).is_ok());
    assert!(with(0, None).is_err(), "zero delay");
    assert!(with(601, None).is_err(), "not a whole bucket");
    assert!(with(31 * 24 * 3600, None).is_err(), "beyond 30 days");
    assert!(with(600, Some(2)).is_err(), "emergency must exceed n");
    assert!(with(600, Some(4)).is_err(), "emergency at most m");
    let mut wrong_version = base.clone();
    wrong_version.custody_epoch = Some(CustodyEpoch {
        version: 2,
        delay_s: 600,
        emergency_threshold: None,
    });
    assert!(wrong_version.validate().is_err());
}

#[test]
fn a_policy_without_an_epoch_commits_and_serializes_exactly_as_before() {
    let plain = QuorumPolicy::new(1, vec![entry("alice", &alice())]).unwrap();
    let json = serde_json::to_string(&plain).unwrap();
    assert!(!json.contains("custody_epoch"), "{json}");
    // The pre-epoch derivation, recomputed by hand: no byte is appended.
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(1u32.to_le_bytes());
    h.update(1u32.to_le_bytes());
    h.update(1u32.to_le_bytes());
    h.update(5u32.to_le_bytes());
    h.update(b"alice");
    h.update(alice().verifying_key().to_bytes());
    let legacy: [u8; 32] = h.finalize().into();
    assert_eq!(plain.commitment(), legacy);

    // Opting in moves both commitments, so a change to the terms is a
    // quorum-gated policy change and a receipt names the terms it ran under.
    let mut opted = plain.clone();
    opted.custody_epoch = Some(CustodyEpoch::new(DEFAULT_COOLING_OFF_S, None));
    assert_ne!(opted.commitment(), plain.commitment());
    assert_ne!(opted.full_commitment(), plain.full_commitment());
    let mut longer = opted.clone();
    longer.custody_epoch = Some(CustodyEpoch::new(2 * DEFAULT_COOLING_OFF_S, None));
    assert_ne!(longer.commitment(), opted.commitment());
}

#[test]
fn golden_policy_json_with_a_custody_epoch() {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let json = serde_json::to_string(&policy.custody_epoch).unwrap();
    assert_eq!(
        json,
        r#"{"version":1,"delay_s":86400,"emergency_threshold":3}"#
    );
    let no_emergency = CustodyEpoch::new(600, None);
    assert_eq!(
        serde_json::to_string(&no_emergency).unwrap(),
        r#"{"version":1,"delay_s":600}"#
    );
    // Round trip through the whole policy.
    let back: QuorumPolicy =
        serde_json::from_str(&serde_json::to_string(&policy).unwrap()).unwrap();
    assert_eq!(back.custody_epoch, policy.custody_epoch);
    assert_eq!(back.commitment(), policy.commitment());
}

// ─── The request hash binds the schedule ─────────────────────────────────

#[test]
fn not_before_is_the_end_of_the_request_bucket_plus_the_delay() {
    let epoch = CustodyEpoch::new(DEFAULT_COOLING_OFF_S, None);
    assert_eq!(
        epoch.not_before_for(BUCKET),
        BUCKET.start_epoch_s + 600 + DEFAULT_COOLING_OFF_S
    );
    // A boundary, so `floor(now) >= not_before` holds exactly from not_before.
    assert_eq!(epoch.not_before_for(BUCKET) % 600, 0);
}

#[test]
fn golden_request_hashes_with_and_without_a_schedule() {
    let plain = UnlockRequest::new("vault:1", [7u8; 32], "incident", BUCKET).unwrap();
    let delayed = plain.clone().with_schedule(UnsealSchedule::Delayed {
        not_before_s: BUCKET.start_epoch_s + 600 + DEFAULT_COOLING_OFF_S,
    });
    let emergency = plain
        .clone()
        .with_schedule(UnsealSchedule::Emergency { threshold: 3 });
    // A request without a schedule hashes exactly as the pre-epoch build did:
    // the legacy framing, recomputed by hand, with nothing appended.
    {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(7u32.to_le_bytes());
        h.update(b"vault:1");
        h.update([7u8; 32]);
        h.update(8u32.to_le_bytes());
        h.update(b"incident");
        h.update(BUCKET.start_epoch_s.to_le_bytes());
        h.update(BUCKET.size_s.to_le_bytes());
        let legacy: [u8; 32] = h.finalize().into();
        assert_eq!(plain.request_hash(), legacy);
        // ... and the delayed profile is that framing plus 0x02 || le64.
        let mut h = Sha256::new();
        h.update(7u32.to_le_bytes());
        h.update(b"vault:1");
        h.update([7u8; 32]);
        h.update(8u32.to_le_bytes());
        h.update(b"incident");
        h.update(BUCKET.start_epoch_s.to_le_bytes());
        h.update(BUCKET.size_s.to_le_bytes());
        h.update([0x02]);
        h.update((BUCKET.start_epoch_s + 600 + DEFAULT_COOLING_OFF_S).to_le_bytes());
        let framed: [u8; 32] = h.finalize().into();
        assert_eq!(delayed.request_hash(), framed);
    }
    assert_eq!(
        hex::encode(plain.request_hash()),
        GOLDEN_PLAIN_REQUEST_HASH,
        "the pre-epoch derivation moved"
    );
    assert_eq!(
        hex::encode(delayed.request_hash()),
        GOLDEN_DELAYED_REQUEST_HASH
    );
    assert_eq!(
        hex::encode(emergency.request_hash()),
        GOLDEN_EMERGENCY_REQUEST_HASH
    );
    // Every schedule field moves the hash.
    let later = plain.clone().with_schedule(UnsealSchedule::Delayed {
        not_before_s: BUCKET.start_epoch_s + 1200 + DEFAULT_COOLING_OFF_S,
    });
    assert_ne!(later.request_hash(), delayed.request_hash());
    let other_threshold = plain.with_schedule(UnsealSchedule::Emergency { threshold: 2 });
    assert_ne!(other_threshold.request_hash(), emergency.request_hash());
}

const GOLDEN_PLAIN_REQUEST_HASH: &str =
    "3e28f37aac89edbb6b11c451e3c7ca540e79c8cf82f69f58ec731ae4d44f0875";
const GOLDEN_DELAYED_REQUEST_HASH: &str =
    "f579deaf43e3fafbc1ea463b5f1d48be17056166e885cab1695653c20ee61d52";
const GOLDEN_EMERGENCY_REQUEST_HASH: &str =
    "658ef3dc84e6c26105efa8c281059bfc5253c46a3cf3d10afc351ab92936f3d5";

// ─── authorize ────────────────────────────────────────────────────────────

#[test]
fn a_delayed_grant_records_its_terms_and_mints_a_token_for_the_not_before_bucket() {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let request = request_in(BUCKET, &policy, false);
    let given = approvals(&request, &[("alice", alice()), ("bob", bob())]);
    let (result, receipt) = BreakGlass::authorize(&policy, &request, &given, BUCKET);
    let token = result.expect("2-of-3 grants the delayed profile");
    let not_before = BUCKET.start_epoch_s + 600 + DEFAULT_COOLING_OFF_S;
    assert_eq!(
        token.expires_bucket(),
        TimeBucket {
            start_epoch_s: not_before,
            size_s: 600
        }
    );
    assert_eq!(receipt.not_before_s(), Some(not_before));
    assert_eq!(receipt.redemption_bucket(), token.expires_bucket());
    let terms = receipt.custody_terms.as_ref().expect("custody terms");
    assert_eq!(terms.version, CUSTODY_TERMS_VERSION);
    // Every trustee is listed to notify — carol did not sign.
    assert_eq!(terms.notify_trustees, policy.trustee_ids());
    // The recorded schedule re-derives the hash the trustees signed.
    assert!(receipt.verify_context_binding().unwrap());
    crate::break_glass::verify_custody_terms(&policy, &receipt, 2).unwrap();
    let human = receipt.render_human();
    assert!(human.contains("cooling-off"), "{human}");
    assert!(human.contains("Trustees to notify"), "{human}");
    assert!(human.contains("carol"), "{human}");
    assert!(human.contains("the device sends nothing"), "{human}");
}

#[test]
fn authorize_denies_a_schedule_that_does_not_fit_the_policy() {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let deny = |request: &UnlockRequest| {
        let given = approvals(
            request,
            &[("alice", alice()), ("bob", bob()), ("carol", carol())],
        );
        let (result, receipt) = BreakGlass::authorize(&policy, request, &given, BUCKET);
        assert!(result.is_err());
        assert!(receipt.verify_context_binding().is_ok());
        match receipt.outcome {
            // A denial still re-derives its consented hash (above).
            BreakGlassOutcome::Denied { reason } => reason,
            other => panic!("expected a denial, got {other:?}"),
        }
    };
    let bare = UnlockRequest::new(
        "vault:1",
        KernelConfig::ruleset_hash_from_id("ruleset:test"),
        "incident",
        BUCKET,
    )
    .unwrap();
    assert!(deny(&bare).contains("carries no schedule"));
    let early = bare.clone().with_schedule(UnsealSchedule::Delayed {
        not_before_s: BUCKET.start_epoch_s + 600,
    });
    assert!(deny(&early).contains("does not match the policy's cooling-off"));
    let weak = bare
        .clone()
        .with_schedule(UnsealSchedule::Emergency { threshold: 2 });
    assert!(deny(&weak).contains("emergency threshold 2"));

    // And a schedule under a policy without an epoch.
    let plain = QuorumPolicy::new(1, vec![entry("alice", &alice())]).unwrap();
    let scheduled = request_in(BUCKET, &policy, false);
    let given = approvals(&scheduled, &[("alice", alice())]);
    let (result, receipt) = BreakGlass::authorize(&plain, &scheduled, &given, BUCKET);
    assert!(result.is_err());
    assert!(matches!(receipt.outcome, BreakGlassOutcome::Denied { .. }));
    // Recorded so the hash still re-derives, but with nobody to notify.
    assert!(receipt
        .custody_terms
        .as_ref()
        .unwrap()
        .notify_trustees
        .is_empty());
}

#[test]
fn the_emergency_profile_needs_its_higher_threshold_and_skips_the_delay() {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let request = request_in(BUCKET, &policy, true);
    let two = approvals(&request, &[("alice", alice()), ("bob", bob())]);
    let (result, receipt) = BreakGlass::authorize(&policy, &request, &two, BUCKET);
    assert!(result.is_err());
    match &receipt.outcome {
        BreakGlassOutcome::Denied { reason } => {
            assert_eq!(reason, "insufficient approvals: 2/3 (emergency profile)")
        }
        other => panic!("{other:?}"),
    }
    let three = approvals(
        &request,
        &[("alice", alice()), ("bob", bob()), ("carol", carol())],
    );
    let (result, receipt) = BreakGlass::authorize(&policy, &request, &three, BUCKET);
    let token = result.expect("3-of-3 grants the emergency profile");
    assert_eq!(token.expires_bucket(), BUCKET, "no cooling-off");
    assert!(receipt.is_emergency());
    assert_eq!(receipt.redemption_bucket(), BUCKET);
    let human = receipt.render_human();
    assert!(
        human.contains("GRANTED UNDER THE EMERGENCY PROFILE"),
        "{human}"
    );
    // The audit refuses an "emergency" grant below its threshold.
    assert!(crate::break_glass::verify_custody_terms(&policy, &receipt, 2).is_err());
    crate::break_glass::verify_custody_terms(&policy, &receipt, 3).unwrap();
}

#[test]
fn policies_and_requests_without_an_epoch_grant_exactly_as_before() {
    let plain = QuorumPolicy::new(1, vec![entry("alice", &alice())]).unwrap();
    let request = request_in(BUCKET, &plain, false);
    assert!(request.schedule.is_none());
    let given = approvals(&request, &[("alice", alice())]);
    let (result, receipt) = BreakGlass::authorize(&plain, &request, &given, BUCKET);
    assert_eq!(result.unwrap().expires_bucket(), BUCKET);
    assert!(receipt.custody_terms.is_none());
    assert!(!serde_json::to_string(&receipt).unwrap().contains("custody"));
    crate::break_glass::verify_custody_terms(&plain, &receipt, 1).unwrap();
}

// ─── Veto: signature, file, row ───────────────────────────────────────────

#[test]
fn a_veto_verifies_only_under_its_own_domain_and_key() {
    let grant = [0xA5u8; 32];
    let sig = sign_veto(&alice(), &grant);
    assert!(verify_veto(
        &alice().verifying_key().to_bytes(),
        &grant,
        &sig
    ));
    assert!(!verify_veto(
        &bob().verifying_key().to_bytes(),
        &grant,
        &sig
    ));
    assert!(!verify_veto(
        &alice().verifying_key().to_bytes(),
        &[0xA6u8; 32],
        &sig
    ));
    // An approval over the same 32 bytes is not a veto, and back.
    let approval = crate::break_glass::sign_approval(&alice(), &grant);
    assert!(!verify_veto(
        &alice().verifying_key().to_bytes(),
        &grant,
        &approval
    ));
    assert!(!crate::break_glass::verify_approval(
        &alice().verifying_key().to_bytes(),
        &grant,
        &sig
    ));
}

#[test]
fn golden_veto_file_bytes() {
    let veto = Veto::signed(TrusteeId::new("carol"), [0xA5u8; 32], &carol());
    let file = veto.to_file();
    let json = serde_json::to_string(&file).unwrap();
    assert_eq!(json, GOLDEN_VETO_FILE);
    let back: VetoFile = serde_json::from_str(&json).unwrap();
    assert_eq!(back.into_veto().unwrap(), veto);
    // Shape checks.
    let mut wrong = file.clone();
    wrong.format = "securacv-break-glass-veto:v0".to_string();
    assert!(wrong.into_veto().is_err());
    let mut short = file;
    short.signature.truncate(10);
    assert!(short.into_veto().is_err());
}

const GOLDEN_VETO_FILE: &str = concat!(
    r#"{"format":"securacv-break-glass-veto:v1","#,
    r#""grant_entry_hash":"a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5","#,
    r#""trustee":"carol","#,
    r#""signature":"00cb912e10c1115f9647b9732b52914494edbd4184f08298180fa212fcdb086c"#,
    r#"2558a071f373d1f218431419b37fca15371a3acc1d2a986a5d9247601e226809"}"#
);

#[test]
fn golden_receipt_bytes_for_a_delayed_grant_and_a_veto() {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let request = request_in(BUCKET, &policy, false);
    let mut receipt = BreakGlassReceipt {
        vault_envelope_id: "vault:1".to_string(),
        request_hash: request.request_hash(),
        ruleset_hash: request.ruleset_hash,
        time_bucket: BUCKET,
        trustees_used: vec![TrusteeId::new("alice"), TrusteeId::new("bob")],
        approvals_commitment: [0u8; 32],
        policy_commitment: [0u8; 32],
        outcome: BreakGlassOutcome::Granted,
        purpose: Some("incident".to_string()),
        context: None,
        request_bucket: Some(BUCKET),
        custody_terms: custody_terms_for(&policy, &request),
    };
    let json = serde_json::to_string(&receipt.custody_terms).unwrap();
    assert_eq!(
        json,
        concat!(
            r#"{"version":1,"schedule":{"profile":"delayed","not_before_s":1794399000},"#,
            r#""notify_trustees":["alice","bob","carol"]}"#
        )
    );
    // The field name is frozen too, and it sits last in the receipt.
    let whole = serde_json::to_string(&receipt).unwrap();
    assert!(
        whole.ends_with(&format!(r#","custody_terms":{json}}}"#)),
        "{whole}"
    );
    let emergency = CustodyTerms {
        version: 1,
        schedule: UnsealSchedule::Emergency { threshold: 3 },
        notify_trustees: vec![],
    };
    assert_eq!(
        serde_json::to_string(&emergency).unwrap(),
        r#"{"version":1,"schedule":{"profile":"emergency","threshold":3}}"#
    );

    let veto = Veto::signed(TrusteeId::new("carol"), [0xA5u8; 32], &carol());
    receipt.approvals_commitment = crate::break_glass::approvals_commitment(&[]);
    let row = BreakGlassReceipt::veto_of(&receipt, [0xA5u8; 32], &veto, false, BUCKET).unwrap();
    let outcome = serde_json::to_string(&row.outcome).unwrap();
    assert!(
        outcome.starts_with(r#"{"Vetoed":{"receipt_entry_hash":[165,165,"#),
        "{outcome}"
    );
    assert!(
        outcome.ends_with(r#"],"after_redemption":false}}"#),
        "{outcome}"
    );
    assert!(
        outcome.contains(r#""trustee":"carol","signature":["#),
        "{outcome}"
    );
    // The whole row, byte for byte.
    assert_eq!(
        hex::encode(sha256(serde_json::to_string(&row).unwrap().as_bytes())),
        GOLDEN_VETO_ROW_SHA256
    );
    // A veto row names nobody as approving and records no custody terms.
    assert!(row.trustees_used.is_empty() && row.custody_terms.is_none());
    let human = row.render_human();
    assert!(human.contains("VETOED"), "{human}");
    assert!(
        human.contains("refused at the unseal gate for good"),
        "{human}"
    );
    let late = BreakGlassReceipt::veto_of(&receipt, [0xA5u8; 32], &veto, true, BUCKET).unwrap();
    assert!(late.render_human().contains("changes nothing"));
    // Only a grant can be vetoed, and only the one the veto names.
    assert!(BreakGlassReceipt::veto_of(&row, [0xA5u8; 32], &veto, false, BUCKET).is_err());
    assert!(BreakGlassReceipt::veto_of(&receipt, [0xA6u8; 32], &veto, false, BUCKET).is_err());
}

const GOLDEN_VETO_ROW_SHA256: &str =
    "722fd3f7e8ce6054075a5211fa07144f6917467534f8d30d0973471b568fcedb";

fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

// ─── The kernel: gate, veto, walk ─────────────────────────────────────────

#[test]
fn the_gate_refuses_a_delayed_token_before_its_not_before() -> Result<()> {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    let now = TimeBucket::now(600)?;
    let (token, hash, _) = delayed_grant(&mut kernel, &policy, now)?;
    // The receipt lookup every honoring path uses refuses it on the clock.
    let err = kernel
        .break_glass_receipt_outcome("vault:1", config().ruleset_hash, &hash)
        .unwrap_err()
        .to_string();
    assert!(err.contains("cooling-off"), "{err}");
    // Redemption refuses before anything is burned or recorded.
    let err = kernel.redeem_token_durably(&token).unwrap_err().to_string();
    assert!(
        err.contains("expired") || err.contains("cooling-off"),
        "{err}"
    );
    assert_eq!(walk(&kernel, &policy)?.redeemed, 0);
    Ok(())
}

#[test]
fn a_delayed_token_redeems_in_its_not_before_bucket_and_walks_green() -> Result<()> {
    wait_for_bucket_headroom();
    let policy = policy_with_epoch(600);
    let mut kernel = kernel_with(&policy)?;
    let (token, _, _) = grant_due_now(&mut kernel, &policy)?;
    kernel.redeem_token_durably(&token)?;
    let counts = walk(&kernel, &policy)?;
    assert_eq!((counts.granted, counts.redeemed, counts.vetoed), (1, 1, 0));
    Ok(())
}

#[test]
fn a_recorded_veto_stops_the_token_for_good_and_walks_green() -> Result<()> {
    wait_for_bucket_headroom();
    let policy = policy_with_epoch(600);
    let mut kernel = kernel_with(&policy)?;
    let (token, hash, _) = grant_due_now(&mut kernel, &policy)?;
    // carol did not sign the grant; any trustee may veto.
    let veto = Veto::signed(TrusteeId::new("carol"), hash, &carol());
    let (veto_hash, after) = kernel.record_veto(&veto)?;
    assert!(!after);
    assert_ne!(veto_hash, [0u8; 32]);
    let err = kernel.redeem_token_durably(&token).unwrap_err().to_string();
    assert!(err.contains("vetoed"), "{err}");
    let counts = walk(&kernel, &policy)?;
    assert_eq!((counts.granted, counts.redeemed, counts.vetoed), (1, 0, 1));
    // One veto suffices; a second is refused and nothing is appended.
    let again = Veto::signed(TrusteeId::new("alice"), hash, &alice());
    assert!(kernel
        .record_veto(&again)
        .unwrap_err()
        .to_string()
        .contains("already vetoed"));
    assert_eq!(walk(&kernel, &policy)?.total, 2);
    Ok(())
}

#[test]
fn a_veto_from_outside_the_roster_or_with_a_bad_signature_is_refused_unrecorded() -> Result<()> {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    let (_, hash, _) = delayed_grant(&mut kernel, &policy, TimeBucket::now(600)?)?;
    let outsider = Veto::signed(TrusteeId::new("mallory"), hash, &mallory());
    assert!(kernel
        .record_veto(&outsider)
        .unwrap_err()
        .to_string()
        .contains("not a trustee"));
    let forged = Veto::signed(TrusteeId::new("bob"), hash, &mallory());
    assert!(kernel
        .record_veto(&forged)
        .unwrap_err()
        .to_string()
        .contains("does not verify"));
    let elsewhere = Veto::signed(TrusteeId::new("bob"), [0x5Au8; 32], &bob());
    assert!(kernel
        .record_veto(&elsewhere)
        .unwrap_err()
        .to_string()
        .contains("not in the receipt chain"));
    assert_eq!(walk(&kernel, &policy)?.total, 1);
    Ok(())
}

#[test]
fn a_veto_after_redemption_is_recorded_and_changes_nothing() -> Result<()> {
    wait_for_bucket_headroom();
    let policy = policy_with_epoch(600);
    let mut kernel = kernel_with(&policy)?;
    let (token, hash, receipt) = grant_due_now(&mut kernel, &policy)?;
    kernel.redeem_token_durably(&token)?;
    let veto = Veto::signed(TrusteeId::new("bob"), hash, &bob());
    let (_, after) = kernel.record_veto(&veto)?;
    assert!(after, "the token was already spent");
    // The decrypt's own gate runs after redemption: a veto that landed in
    // between must not strand the spent token.
    crate::custody_gate(&kernel.conn, &receipt, &hash, TimeBucket::now(600)?)?;
    let counts = walk(&kernel, &policy)?;
    assert_eq!((counts.redeemed, counts.vetoed), (1, 1));
    Ok(())
}

#[test]
fn an_emergency_grant_redeems_at_once_and_walks_green() -> Result<()> {
    wait_for_bucket_headroom();
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    let now = TimeBucket::now(600)?;
    let request = request_in(now, &policy, true);
    let given = approvals(
        &request,
        &[("alice", alice()), ("bob", bob()), ("carol", carol())],
    );
    let (result, receipt) = BreakGlass::authorize(&policy, &request, &given, now);
    let mut token = result?;
    let hash = kernel.log_break_glass_receipt(&receipt, &given)?;
    kernel.sign_break_glass_token(&mut token, hash)?;
    kernel.redeem_token_durably(&token)?;
    let counts = walk(&kernel, &policy)?;
    assert_eq!((counts.granted, counts.redeemed), (1, 1));
    Ok(())
}

// ─── The walk refuses forged custody rows (the device key signs anything) ─

#[test]
fn the_walk_refuses_a_delayed_grant_whose_not_before_was_moved() -> Result<()> {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    // A device-key holder shortens the delay: the request (and its approvals)
    // are rebuilt over the early not-before, but the policy says otherwise.
    let early = UnlockRequest::new(
        "vault:1",
        KernelConfig::ruleset_hash_from_id("ruleset:test"),
        "incident",
        BUCKET,
    )?
    .with_schedule(UnsealSchedule::Delayed {
        not_before_s: BUCKET.start_epoch_s + 600,
    });
    let given = approvals(&early, &[("alice", alice()), ("bob", bob())]);
    let forged = BreakGlassReceipt {
        vault_envelope_id: "vault:1".to_string(),
        request_hash: early.request_hash(),
        ruleset_hash: early.ruleset_hash,
        time_bucket: BUCKET,
        trustees_used: vec![TrusteeId::new("alice"), TrusteeId::new("bob")],
        approvals_commitment: crate::break_glass::approvals_commitment(&given),
        policy_commitment: policy.commitment(),
        outcome: BreakGlassOutcome::Granted,
        purpose: Some("incident".to_string()),
        context: None,
        request_bucket: Some(BUCKET),
        custody_terms: custody_terms_for(&policy, &early),
    };
    kernel.log_break_glass_receipt(&forged, &given)?;
    let err = walk(&kernel, &policy).unwrap_err();
    let (kind, detail) = failure(&err);
    assert_eq!(kind, FailureKind::PolicyViolation);
    assert!(detail.contains("not-before"), "{detail}");
    Ok(())
}

#[test]
fn the_walk_refuses_a_grant_with_no_terms_under_an_epoch_policy() -> Result<()> {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    let bare = UnlockRequest::new(
        "vault:1",
        KernelConfig::ruleset_hash_from_id("ruleset:test"),
        "incident",
        BUCKET,
    )?;
    let given = approvals(&bare, &[("alice", alice()), ("bob", bob())]);
    let forged = BreakGlassReceipt {
        vault_envelope_id: "vault:1".to_string(),
        request_hash: bare.request_hash(),
        ruleset_hash: bare.ruleset_hash,
        time_bucket: BUCKET,
        trustees_used: vec![TrusteeId::new("alice"), TrusteeId::new("bob")],
        approvals_commitment: crate::break_glass::approvals_commitment(&given),
        policy_commitment: policy.commitment(),
        outcome: BreakGlassOutcome::Granted,
        purpose: Some("incident".to_string()),
        context: None,
        request_bucket: Some(BUCKET),
        custody_terms: None,
    };
    kernel.log_break_glass_receipt(&forged, &given)?;
    let (kind, detail) = failure(&walk(&kernel, &policy).unwrap_err());
    assert_eq!(kind, FailureKind::PolicyViolation);
    assert!(detail.contains("no custody-epoch terms"), "{detail}");
    Ok(())
}

fn append_forged_veto(
    kernel: &mut Kernel,
    grant: &BreakGlassReceipt,
    grant_hash: [u8; 32],
    veto: &Veto,
    after_redemption: bool,
) -> Result<()> {
    let row = BreakGlassReceipt::veto_of(grant, grant_hash, veto, after_redemption, BUCKET)?;
    kernel.append_break_glass_receipt(&row, &[])?;
    Ok(())
}

#[test]
fn the_walk_refuses_a_veto_with_a_signature_that_does_not_verify() -> Result<()> {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    let (_, hash, grant) = delayed_grant(&mut kernel, &policy, BUCKET)?;
    let forged = Veto::signed(TrusteeId::new("carol"), hash, &mallory());
    append_forged_veto(&mut kernel, &grant, hash, &forged, false)?;
    let (kind, detail) = failure(&walk(&kernel, &policy).unwrap_err());
    assert_eq!(kind, FailureKind::PolicyViolation);
    assert!(detail.contains("veto signature"), "{detail}");
    Ok(())
}

#[test]
fn the_walk_refuses_a_veto_that_lies_about_redemption_or_names_no_grant() -> Result<()> {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    let (_, hash, grant) = delayed_grant(&mut kernel, &policy, BUCKET)?;
    let veto = Veto::signed(TrusteeId::new("carol"), hash, &carol());
    append_forged_veto(&mut kernel, &grant, hash, &veto, true)?;
    let (kind, detail) = failure(&walk(&kernel, &policy).unwrap_err());
    assert_eq!(kind, FailureKind::TokenRedemption);
    assert!(detail.contains("after_redemption=true"), "{detail}");

    let mut kernel = kernel_with(&policy)?;
    let (_, hash, grant) = delayed_grant(&mut kernel, &policy, BUCKET)?;
    let stray = Veto::signed(TrusteeId::new("carol"), [0x5Au8; 32], &carol());
    append_forged_veto(&mut kernel, &grant, [0x5Au8; 32], &stray, false)?;
    let _ = hash;
    let (kind, detail) = failure(&walk(&kernel, &policy).unwrap_err());
    assert_eq!(kind, FailureKind::TokenRedemption);
    assert!(detail.contains("no earlier Granted receipt"), "{detail}");
    Ok(())
}

#[test]
fn the_walk_refuses_a_redemption_after_a_veto() -> Result<()> {
    wait_for_bucket_headroom();
    let policy = policy_with_epoch(600);
    let mut kernel = kernel_with(&policy)?;
    let (token, hash, grant) = grant_due_now(&mut kernel, &policy)?;
    let veto = Veto::signed(TrusteeId::new("carol"), hash, &carol());
    kernel.record_veto(&veto)?;
    // The gate refuses; a device-key holder writes the rows by hand.
    let redemption = BreakGlassReceipt::redemption_of(&grant, hash, &token)?;
    kernel
        .conn
        .execute(
            "INSERT INTO consumed_break_glass_tokens(token_nonce, consumed_at) VALUES (?1, 0)",
            rusqlite::params![token.token_nonce().to_vec()],
        )
        .ok();
    kernel.append_break_glass_receipt(&redemption, &[])?;
    let (kind, detail) = failure(&walk(&kernel, &policy).unwrap_err());
    assert_eq!(kind, FailureKind::TokenRedemption);
    assert!(detail.contains("after a trustee vetoed it"), "{detail}");
    Ok(())
}

#[test]
fn the_walk_refuses_a_redemption_stamped_in_the_grant_bucket_of_a_delayed_grant() -> Result<()> {
    let policy = policy_with_epoch(DEFAULT_COOLING_OFF_S);
    let mut kernel = kernel_with(&policy)?;
    let (_, hash, grant) = delayed_grant(&mut kernel, &policy, BUCKET)?;
    // A redemption row in the authorization bucket: the delay skipped.
    let row = BreakGlassReceipt {
        vault_envelope_id: grant.vault_envelope_id.clone(),
        request_hash: grant.request_hash,
        ruleset_hash: grant.ruleset_hash,
        time_bucket: BUCKET,
        trustees_used: vec![],
        approvals_commitment: crate::break_glass::approvals_commitment(&[]),
        policy_commitment: grant.policy_commitment,
        outcome: BreakGlassOutcome::TokenRedeemed {
            nonce: [9u8; 32],
            receipt_entry_hash: hash,
        },
        purpose: None,
        context: None,
        request_bucket: None,
        custody_terms: None,
    };
    kernel.append_break_glass_receipt(&row, &[])?;
    let (kind, detail) = failure(&walk(&kernel, &policy).unwrap_err());
    assert_eq!(kind, FailureKind::TokenRedemption);
    assert!(detail.contains("stamped outside"), "{detail}");
    Ok(())
}

#[test]
fn the_console_refuses_to_open_a_request_under_an_epoch_policy() {
    struct Ops(QuorumPolicy);
    impl crate::break_glass::BreakGlassOps for Ops {
        fn policy(&self) -> Result<Option<QuorumPolicy>> {
            Ok(Some(self.0.clone()))
        }
        fn ruleset_hash(&self) -> [u8; 32] {
            [1u8; 32]
        }
        fn authorize_unseal(
            &mut self,
            _request: &UnlockRequest,
            _approvals: &[Approval],
            _now_bucket: TimeBucket,
            _output_dir: &str,
        ) -> Result<crate::handoff::UnsealOutput> {
            unreachable!("nothing is authorized")
        }
    }
    let mut ops = Ops(policy_with_epoch(DEFAULT_COOLING_OFF_S));
    let mut session = crate::break_glass::BreakGlassSession::new();
    let body = br#"{"envelope":"vault:1","purpose":"incident","requested_by":"Alice","reason":"incident-review"}"#;
    let reply = crate::break_glass::handle_break_glass(
        &mut ops,
        &mut session,
        "/tmp",
        BUCKET,
        "POST",
        "/breakglass/request",
        body,
    );
    assert_eq!(reply.status, 409);
    assert!(!session.is_open());
}
