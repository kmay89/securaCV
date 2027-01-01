//! The SIEM projection end to end (`audit-projection` feature): a
//! deterministic fixture database built through the kernel's own writers,
//! its rows pinned to `spec/fixtures/audit_projection_v1/rows.json`, and the
//! Rust projection compared byte for byte with the goldens the independent
//! Python reference model (`spec/fixtures/gen_audit_projection_v1.py`)
//! writes from those rows. Then the binary itself (`project`, `check`, the
//! forced names choice, the alarm's exit status), and the source test that
//! the projection module reads no insertion-time column and makes no clock
//! or network call.
//!
//! Regenerate the rows after a deliberate change with
//! `AUDIT_PROJECTION_WRITE_ROWS=1 cargo test --features audit-projection --test audit_projection`,
//! then `python3 -I spec/fixtures/gen_audit_projection_v1.py`.
#![cfg(feature = "audit-projection")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use ed25519_dalek::{Signer, SigningKey};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use witness_kernel::audit_projection::{
    self, check, project_rows, project_rows_through, read_ledgers, CheckOutcome, Cursor, Head,
    Ledger, LineageKey, NamesMode, VerifyInputs, VerifySummary,
};
use witness_kernel::break_glass::{
    approvals_commitment, sign_policy_change_approval, Approval, BreakGlass, BreakGlassOutcome,
    BreakGlassReceipt, OperatorContext, PolicyChangeProposal, QuorumPolicy, TrusteeEntry,
    TrusteeId, UnlockRequest,
};
use witness_kernel::crypto::signatures::{domain_separated_hash, DOMAIN_EXPORT_RECEIPT};
use witness_kernel::{
    CandidateEvent, ClockProvenanceRecord, EventType, ExportAuthMode, ExportContext, ExportReceipt,
    InferenceBackend, Kernel, KernelConfig, ModuleDescriptor, PolicyChangeOutcome, TimeBucket,
    ZonePolicy, CLOCK_PROVENANCE_SCHEMA_V1,
};

const GOLDEN_DIR: &str = "spec/fixtures/audit_projection_v1";
const BASE_EPOCH: u64 = 1_767_225_600; // 2026-01-01T00:00:00Z

fn repo(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

/// 32 bytes derived at run time from a label, so no key material is a
/// literal in the source.
fn derived(label: &str) -> [u8; 32] {
    Sha256::digest(format!("securacv:audit-projection:fixture:{label}").as_bytes()).into()
}

fn device_seed() -> String {
    hex::encode(derived("device-seed"))
}

fn key(label: &str) -> SigningKey {
    SigningKey::from_bytes(&derived(label))
}

fn bucket(k: u64) -> TimeBucket {
    TimeBucket {
        start_epoch_s: BASE_EPOCH + 600 * k,
        size_s: 600,
    }
}

fn entry(id: &str, k: &SigningKey) -> TrusteeEntry {
    TrusteeEntry {
        id: TrusteeId::new(id),
        public_key: k.verifying_key().to_bytes(),
    }
}

fn cfg(db: &Path) -> KernelConfig {
    KernelConfig {
        db_path: db.to_string_lossy().to_string(),
        ruleset_id: "ruleset:fixture".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:fixture"),
        kernel_version: "0.0.0-fixture".to_string(),
        retention: std::time::Duration::from_secs(3600),
        device_key_seed: device_seed(),
        zone_policy: ZonePolicy::default(),
    }
}

fn db_key() -> String {
    let signing = witness_kernel::signing_key_from_seed(&device_seed()).unwrap();
    witness_kernel::resolve_db_encryption_key(&signing, None).to_string()
}

fn public_key_hex() -> String {
    let signing = witness_kernel::signing_key_from_seed(&device_seed()).unwrap();
    hex::encode(signing.verifying_key().to_bytes())
}

fn open_ro(db: &Path) -> Connection {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.pragma_update(None, "key", format!("x'{}'", db_key()))
        .unwrap();
    conn
}

fn open_rw(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.pragma_update(None, "key", format!("x'{}'", db_key()))
        .unwrap();
    conn
}

/// Build the fixture database: every receipt kind the projection maps, a
/// denial of every closed `denial_code`, names under both modes, and one
/// export receipt carrying a key this build does not know.
fn build_fixture(db: &Path) {
    assert!(
        std::env::var(witness_kernel::DB_KEY_SEED_ENV).is_err(),
        "the fixture needs the seed-derived database key"
    );
    let mut kernel = Kernel::open(&cfg(db)).unwrap();
    let (alice, bob, carol, mallory) = (key("alice"), key("bob"), key("carol"), key("mallory"));
    let ruleset = KernelConfig::ruleset_hash_from_id("ruleset:fixture");

    // Policy: the bootstrap, then a quorum-consented change adding carol.
    let p1 = QuorumPolicy::new(2, vec![entry("alice", &alice), entry("bob", &bob)]).unwrap();
    assert_eq!(
        kernel
            .set_break_glass_policy_gated(&p1, &[], bucket(0))
            .unwrap(),
        PolicyChangeOutcome::Bootstrapped
    );
    let p2 = QuorumPolicy::new(
        2,
        vec![
            entry("alice", &alice),
            entry("bob", &bob),
            entry("carol", &carol),
        ],
    )
    .unwrap();
    let change = PolicyChangeProposal {
        prev_policy_commitment: p1.full_commitment(),
        new_policy: p2.clone(),
        time_bucket: bucket(1),
    }
    .change_hash();
    let consent: Vec<Approval> = [("alice", &alice), ("bob", &bob)]
        .into_iter()
        .map(|(id, k)| {
            Approval::new(
                TrusteeId::new(id),
                change,
                sign_policy_change_approval(k, &change).to_vec(),
            )
        })
        .collect();
    assert_eq!(
        kernel
            .set_break_glass_policy_gated(&p2, &consent, bucket(1))
            .unwrap(),
        PolicyChangeOutcome::Replaced
    );

    // A grant with operator context, its redemption and its unseal record.
    let requester_key = hex::encode(key("requester").verifying_key().to_bytes());
    let dana = OperatorContext::new(
        "Dana Reyes",
        "incident-review",
        Some("CASE-2026-0007"),
        Some(&requester_key),
    )
    .unwrap();
    let request = UnlockRequest::new(
        "vault:porch-clip-01",
        ruleset,
        "review the porch clip",
        bucket(2),
    )
    .unwrap()
    .with_context(dana.clone())
    .unwrap();
    let approvals = vec![
        Approval::signed(TrusteeId::new("bob"), request.request_hash(), &bob),
        Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice),
    ];
    let (token, granted) = BreakGlass::authorize(&p2, &request, &approvals, bucket(2));
    token.expect("the grant is issued");
    let granted_hash = kernel
        .log_break_glass_receipt(&granted, &approvals)
        .unwrap();
    let nonce = derived("token-nonce");
    let redemption = BreakGlassReceipt {
        vault_envelope_id: granted.vault_envelope_id.clone(),
        request_hash: granted.request_hash,
        ruleset_hash: granted.ruleset_hash,
        time_bucket: granted.time_bucket,
        trustees_used: vec![],
        approvals_commitment: approvals_commitment(&[]),
        policy_commitment: granted.policy_commitment,
        outcome: BreakGlassOutcome::TokenRedeemed {
            nonce,
            receipt_entry_hash: granted_hash,
        },
        purpose: None,
        context: None,
        request_bucket: None,
        custody_terms: None,
    };
    let redeemed_hash = kernel.append_break_glass_receipt(&redemption, &[]).unwrap();
    kernel
        .conn
        .execute(
            "INSERT INTO consumed_break_glass_tokens(token_nonce, consumed_at) VALUES (?1, 0)",
            params![nonce.to_vec()],
        )
        .unwrap();
    kernel
        .record_unsealed(
            redeemed_hash,
            derived("plaintext-commitment"),
            Some(derived("recipient-commitment")),
        )
        .unwrap();

    // One denial for every closed denial_code.
    let sam = OperatorContext::new("Sam Ortiz", "maintenance-audit", None, None).unwrap();
    let second = UnlockRequest::new("vault:garage-clip-02", ruleset, "second look", bucket(3))
        .unwrap()
        .with_context(sam)
        .unwrap();
    let hash2 = second.request_hash();
    let (_, insufficient) = BreakGlass::authorize(
        &p2,
        &second,
        &[Approval::signed(TrusteeId::new("carol"), hash2, &carol)],
        bucket(3),
    );
    let (_, unknown) = BreakGlass::authorize(
        &p2,
        &second,
        &[Approval::signed(TrusteeId::new("mallory"), hash2, &mallory)],
        bucket(3),
    );
    let (_, expired) = BreakGlass::authorize(&p2, &second, &[], bucket(4));
    let flood = vec![Approval::signed(TrusteeId::new("alice"), hash2, &alice); 65];
    let (_, too_many) = BreakGlass::authorize(&p2, &second, &flood, bucket(3));
    let mut other = insufficient.clone();
    other.outcome = BreakGlassOutcome::Denied {
        reason: "the vault envelope is held for maintenance".to_string(),
    };
    for (receipt, presented) in [
        (
            &insufficient,
            vec![Approval::signed(TrusteeId::new("carol"), hash2, &carol)],
        ),
        (
            &unknown,
            vec![Approval::signed(TrusteeId::new("mallory"), hash2, &mallory)],
        ),
        (&expired, vec![]),
        (&too_many, flood.clone()),
        (
            &other,
            vec![Approval::signed(TrusteeId::new("carol"), hash2, &carol)],
        ),
    ] {
        assert!(matches!(receipt.outcome, BreakGlassOutcome::Denied { .. }));
        kernel.log_break_glass_receipt(receipt, &presented).unwrap();
    }

    // Exports: one of each credential class, then one with a newer key.
    let export = |k: u64, mode: Option<ExportAuthMode>| ExportReceipt {
        time_bucket: bucket(k),
        ruleset_hash: ruleset,
        batch_size: 3 + k as usize,
        artifact_hash: derived(&format!("artifact-{k}")),
        auth_mode: mode,
        window: None,
        token_id: None,
        context: None,
        authorizing_receipt: None,
    };
    let mut self_export = export(5, Some(ExportAuthMode::SelfExport));
    self_export.context = ExportContext::new(
        Some(
            OperatorContext::new(
                "Dana Reyes",
                "legal-request",
                Some("CASE-2026-0009"),
                Some(&requester_key),
            )
            .unwrap(),
        ),
        Some(derived("export-recipient")),
    )
    .unwrap();
    let mut paired = export(6, Some(ExportAuthMode::Paired));
    paired.token_id = Some("a1b2c3d4".to_string());
    for receipt in [
        self_export,
        export(5, Some(ExportAuthMode::Api)),
        paired,
        export(7, Some(ExportAuthMode::BreakGlass)),
        export(8, None),
    ] {
        kernel.append_export_receipt(&receipt).unwrap();
    }
    let device = witness_kernel::signing_key_from_seed(&device_seed()).unwrap();
    let prev: Vec<u8> = kernel
        .conn
        .query_row(
            "SELECT entry_hash FROM export_receipts ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let base = serde_json::to_string(&export(9, Some(ExportAuthMode::Api))).unwrap();
    let newer = format!(
        "{},\"recipient_class\":\"courier\"}}",
        &base[..base.len() - 1]
    );
    let mut hasher = Sha256::new();
    hasher.update(&prev);
    hasher.update(newer.as_bytes());
    let entry_hash: [u8; 32] = hasher.finalize().into();
    let signature = device
        .sign(&domain_separated_hash(DOMAIN_EXPORT_RECEIPT, &entry_hash))
        .to_bytes();
    kernel
        .conn
        .execute(
            "INSERT INTO export_receipts(created_at, payload_json, prev_hash, entry_hash, signature) \
             VALUES (0, ?1, ?2, ?3, ?4)",
            params![newer, prev, entry_hash.to_vec(), signature.to_vec()],
        )
        .unwrap();

    // Clock provenance: one measured record, one binding-only.
    for (anchor_id, offset, gap) in [(1, Some(-4), Some(60)), (2, None, None)] {
        kernel
            .append_clock_provenance(&ClockProvenanceRecord {
                schema: CLOCK_PROVENANCE_SCHEMA_V1.to_string(),
                time_bucket: bucket(10),
                anchor_id,
                token_sha256: hex::encode(derived(&format!("token-{anchor_id}"))),
                observed_offset_s: offset,
                poll_gap_s: gap,
                kernel_version: "0.0.0-fixture".to_string(),
            })
            .unwrap();
    }
    drop(kernel);
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("witness.db");
    build_fixture(&db);
    Fixture { _dir: dir, db }
}

fn inputs(key: &str) -> VerifyInputs<'_> {
    VerifyInputs {
        public_key_hex: Some(key),
        high_water_mark: None,
    }
}

fn hex32(v: &Value) -> [u8; 32] {
    hex::decode(v.as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap()
}

fn golden(name: &str) -> Vec<u8> {
    std::fs::read(repo(&format!("{GOLDEN_DIR}/{name}")))
        .unwrap_or_else(|e| panic!("{GOLDEN_DIR}/{name}: {e} (run the Python generator)"))
}

fn rows_fixture() -> Value {
    serde_json::from_slice(&golden("rows.json")).unwrap()
}

fn cursor_of(v: &Value) -> Cursor {
    Ledger::ALL
        .iter()
        .map(|l| {
            let head = match &v[l.table()] {
                Value::Null => None,
                h => Some(Head {
                    seq: h["seq"].as_u64().unwrap(),
                    entry_hash: hex32(&h["entry_hash"]),
                }),
            };
            (*l, head)
        })
        .collect()
}

/// The rows the fixture database holds, in the committed rows file's shape.
fn rows_value(conn: &Connection, verify: &VerifySummary) -> Value {
    let ledgers = read_ledgers(conn).unwrap();
    let mut by_table = serde_json::Map::new();
    for (ledger, rows) in &ledgers {
        let rows: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!({
                    "payload_json": r.payload_json,
                    "prev_hash": hex::encode(r.prev_hash),
                    "entry_hash": hex::encode(r.entry_hash),
                    "signature": hex::encode(&r.signature),
                })
            })
            .collect();
        by_table.insert(ledger.table().to_string(), Value::Array(rows));
    }
    let head = |ledger: Ledger, seq: usize| {
        let r = &ledgers[&ledger][seq - 1];
        json!({"seq": seq, "entry_hash": hex::encode(r.entry_hash)})
    };
    let policy_len = ledgers[&Ledger::Policy].len();
    json!({
        "comment": "Written by tests/audit_projection.rs from its deterministic fixture database \
                    (AUDIT_PROJECTION_WRITE_ROWS=1); read by gen_audit_projection_v1.py, which \
                    writes the goldens beside it.",
        "lineage": [{"epoch": 0, "public_key": public_key_hex()}],
        "verify": {
            "chain_valid": verify.chain_valid,
            "verdict": verify.verdict,
            "identity_verified": verify.identity_verified,
            "high_water_mark_checked": verify.high_water_mark_checked,
            "failure_kind": verify.failure_kind,
        },
        "ledgers": Value::Object(by_table),
        "cases": {
            "after": {
                "break_glass_receipts": head(Ledger::BreakGlass, 3),
                "export_receipts": head(Ledger::Export, 2),
                "policy_change_history": head(Ledger::Policy, policy_len),
                "clock_provenance": Value::Null,
            },
            "alarm": {
                "verify": {
                    "chain_valid": false,
                    "verdict": "verification failed",
                    "identity_verified": true,
                    "high_water_mark_checked": false,
                    "failure_kind": "entry-hash-mismatch",
                }
            }
        }
    })
}

fn tamper(db: &Path) {
    let conn = open_rw(db);
    let n = conn
        .execute(
            "UPDATE export_receipts SET payload_json = replace(payload_json, '\"batch_size\":8', \
             '\"batch_size\":80') WHERE id = 2",
            [],
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn fixture_rows_match_the_committed_rows_file() {
    let f = fixture();
    let key = public_key_hex();
    let conn = open_ro(&f.db);
    let p = audit_projection::run(&conn, &inputs(&key), NamesMode::Include, None).unwrap();
    assert!(!p.alarm, "the fixture database must verify");
    let header: Value = serde_json::from_slice(&p.header).unwrap();
    let verify = VerifySummary {
        chain_valid: header["verify"]["chain_valid"].as_bool().unwrap(),
        verdict: header["verify"]["verdict"].as_str().unwrap().to_string(),
        identity_verified: header["verify"]["identity_verified"].as_bool().unwrap(),
        high_water_mark_checked: header["verify"]["high_water_mark_checked"]
            .as_bool()
            .unwrap(),
        failure_kind: None,
    };
    let rows = rows_value(&conn, &verify);
    if std::env::var("AUDIT_PROJECTION_WRITE_ROWS").is_ok() {
        let mut text = serde_json::to_string_pretty(&rows).unwrap();
        text.push('\n');
        std::fs::create_dir_all(repo(GOLDEN_DIR)).unwrap();
        std::fs::write(repo(&format!("{GOLDEN_DIR}/rows.json")), text).unwrap();
    }
    assert_eq!(
        rows,
        rows_fixture(),
        "the fixture database no longer writes the committed rows; if the change is \
         deliberate, regenerate (see this file's header)"
    );
}

#[test]
fn projection_matches_the_reference_model_goldens() {
    let f = fixture();
    let key = public_key_hex();
    let conn = open_ro(&f.db);
    for (names, stem) in [(NamesMode::Include, "include"), (NamesMode::Omit, "omit")] {
        let p = audit_projection::run(&conn, &inputs(&key), names, None).unwrap();
        assert_eq!(
            String::from_utf8(p.ndjson).unwrap(),
            String::from_utf8(golden(&format!("{stem}.ndjson"))).unwrap(),
            "{stem}.ndjson"
        );
        assert_eq!(
            String::from_utf8(p.header).unwrap(),
            String::from_utf8(golden(&format!("{stem}.ndjson.header.json"))).unwrap(),
            "{stem} header"
        );
    }
    let cursor = cursor_of(&rows_fixture()["cases"]["after"]);
    let p = audit_projection::run(&conn, &inputs(&key), NamesMode::Include, Some(&cursor)).unwrap();
    assert_eq!(p.ndjson, golden("after.ndjson"));
    assert_eq!(p.header, golden("after.ndjson.header.json"));
}

#[test]
fn the_alarm_matches_its_golden_and_never_advances() {
    let f = fixture();
    tamper(&f.db);
    let key = public_key_hex();
    let conn = open_ro(&f.db);
    let p = audit_projection::run(&conn, &inputs(&key), NamesMode::Include, None).unwrap();
    assert!(p.alarm);
    assert_eq!(p.ndjson, golden("alarm.ndjson"));
    assert_eq!(p.header, golden("alarm.ndjson.header.json"));
    // With a cursor, the alarm's heads are the cursor's: it does not advance.
    let cursor = cursor_of(&rows_fixture()["cases"]["after"]);
    let p = audit_projection::run(&conn, &inputs(&key), NamesMode::Omit, Some(&cursor)).unwrap();
    let header = audit_projection::parse_header(&p.header).unwrap();
    assert_eq!(header.heads, cursor);
}

#[test]
fn never_projected_fields_stay_out_of_every_golden() {
    let rows = rows_fixture();
    let mut forbidden: Vec<String> = vec![
        "requester_key".into(),
        "token_id".into(),
        "a1b2c3d4".into(),
        "vault:porch-clip-01".into(),
        "vault:garage-clip-02".into(),
        "review the porch clip".into(),
        "second look".into(),
        "insufficient approvals".into(),
        "held for maintenance".into(),
        "created_at".into(),
        "recipient_class".into(),
        hex::encode(derived("token-nonce")),
        hex::encode(derived("plaintext-commitment")),
        hex::encode(derived("recipient-commitment")),
        hex::encode(derived("export-recipient")),
        hex::encode(derived("token-1")),
        hex::encode(key("requester").verifying_key().to_bytes()),
        hex::encode(key("alice").verifying_key().to_bytes()),
    ];
    forbidden.push(
        rows["lineage"][0]["public_key"]
            .as_str()
            .unwrap()
            .to_string(),
    );
    for stem in ["include", "omit", "after", "alarm"] {
        let text = String::from_utf8(golden(&format!("{stem}.ndjson"))).unwrap();
        for needle in &forbidden {
            assert!(
                !text.contains(needle.as_str()),
                "{stem}.ndjson carries {needle}"
            );
        }
    }
    let omit = String::from_utf8(golden("omit.ndjson")).unwrap();
    for name in [
        "Dana Reyes",
        "Sam Ortiz",
        "CASE-2026",
        "\"alice\"",
        "\"bob\"",
    ] {
        assert!(!omit.contains(name), "omit.ndjson carries {name}");
    }
    assert!(omit.contains("trustee-1") && omit.contains("trustee-2"));
    let include = String::from_utf8(golden("include.ndjson")).unwrap();
    assert!(include.contains("Dana Reyes") && include.contains("CASE-2026-0007"));
    // Every line is a receipt line, and every timed line is a bucket start.
    for line in include.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["meta"]["tag"][0]["code"], "derived-from-signed-receipt");
        if let Some(recorded) = v["recorded"].as_str() {
            assert!(recorded.ends_with(":00Z") && recorded[14..16].ends_with('0'));
            assert_eq!(v["period"]["start"], v["recorded"]);
            assert!(v["period"]["end"].as_str().unwrap().ends_with("9:59Z"));
        }
    }
    let kinds: Vec<String> = include
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            v["entity"][0]["type"]["code"].as_str().unwrap().to_string()
        })
        .collect();
    for kind in [
        "break-glass-granted",
        "break-glass-token-redeemed",
        "break-glass-unsealed",
        "break-glass-denied",
        "export-self",
        "export-api",
        "export-paired",
        "export-break-glass",
        "export-unlabeled",
        "unrecognized-record",
        "policy-bootstrap",
        "policy-change",
        "clock-provenance",
    ] {
        assert!(kinds.iter().any(|k| k == kind), "no {kind} line");
    }
    for code in [
        "approval-count-exceeded",
        "request-window-expired",
        "unrecognized-trustee",
        "insufficient-approvals",
        "other",
    ] {
        assert!(
            include.contains(&format!("\"code\":\"{code}\"")),
            "no {code}"
        );
    }
}

#[test]
fn every_code_on_a_line_is_defined_in_its_code_system() {
    let mut defined: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in audit_projection::CODE_SYSTEM_IDS {
        let cs: Value = serde_json::from_slice(
            &std::fs::read(repo(&format!("spec/fhir/CodeSystem-{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(cs["resourceType"], "CodeSystem");
        assert_eq!(
            cs["url"],
            format!("{}/CodeSystem/{id}", audit_projection::CANONICAL_BASE)
        );
        let codes: Vec<String> = cs["concept"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["code"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(cs["count"].as_u64().unwrap() as usize, codes.len());
        defined.insert(cs["url"].as_str().unwrap().to_string(), codes);
    }
    let failure = &defined[&format!(
        "{}/CodeSystem/securacv-verify-failure",
        audit_projection::CANONICAL_BASE
    )];
    assert!(failure.contains(&"unclassified".to_string()));
    let denial = &defined[&format!(
        "{}/CodeSystem/securacv-denial-code",
        audit_projection::CANONICAL_BASE
    )];
    assert_eq!(
        denial,
        &audit_projection::DENIAL_CODES.map(String::from).to_vec()
    );
    fn walk(v: &Value, defined: &BTreeMap<String, Vec<String>>) {
        match v {
            Value::Object(map) => {
                if let (Some(Value::String(system)), Some(Value::String(code))) =
                    (map.get("system"), map.get("code"))
                {
                    if let Some(codes) = defined.get(system) {
                        assert!(codes.contains(code), "{code} is not in {system}");
                    } else {
                        assert!(
                            system == audit_projection::DCM_SYSTEM,
                            "unknown system {system}"
                        );
                    }
                }
                map.values().for_each(|x| walk(x, defined));
            }
            Value::Array(items) => items.iter().for_each(|x| walk(x, defined)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    for stem in ["include", "omit", "alarm"] {
        for line in String::from_utf8(golden(&format!("{stem}.ndjson")))
            .unwrap()
            .lines()
        {
            walk(&serde_json::from_str(line).unwrap(), &defined);
        }
    }
}

#[test]
fn project_rows_refuses_a_cursor_outside_the_history_and_a_broken_link() {
    let rows = rows_fixture();
    let mut ledgers = BTreeMap::new();
    for ledger in Ledger::ALL {
        let list = rows["ledgers"][ledger.table()]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| audit_projection::LedgerRow {
                payload_json: r["payload_json"].as_str().unwrap().to_string(),
                prev_hash: hex32(&r["prev_hash"]),
                entry_hash: hex32(&r["entry_hash"]),
                signature: hex::decode(r["signature"].as_str().unwrap()).unwrap(),
            })
            .collect::<Vec<_>>();
        ledgers.insert(ledger, list);
    }
    let lineage = vec![LineageKey {
        epoch: 0,
        public_key: hex32(&rows["lineage"][0]["public_key"]),
    }];
    let verify = VerifySummary {
        chain_valid: true,
        verdict: "valid".into(),
        identity_verified: true,
        high_water_mark_checked: false,
        failure_kind: None,
    };
    // From rows alone, the Rust projection equals the golden too.
    let p = project_rows(&ledgers, &lineage, &verify, NamesMode::Omit, None).unwrap();
    assert_eq!(p.ndjson, golden("omit.ndjson"));

    let mut cursor = cursor_of(&rows["cases"]["after"]);
    cursor.insert(
        Ledger::Export,
        Some(Head {
            seq: 2,
            entry_hash: [9u8; 32],
        }),
    );
    let err = project_rows(&ledgers, &lineage, &verify, NamesMode::Omit, Some(&cursor))
        .unwrap_err()
        .to_string();
    assert!(err.contains("not in this database's history"), "{err}");

    let mut broken = ledgers.clone();
    broken.get_mut(&Ledger::Export).unwrap()[1].prev_hash = [1u8; 32];
    assert!(project_rows(&broken, &lineage, &verify, NamesMode::Omit, None).is_err());

    let stranger = vec![LineageKey {
        epoch: 0,
        public_key: key("stranger").verifying_key().to_bytes(),
    }];
    assert!(project_rows(&ledgers, &stranger, &verify, NamesMode::Omit, None).is_err());
}

fn bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_audit_projection"));
    c.env_remove("SECURACV_DB_KEY")
        .env_remove("DEVICE_KEY_SEED")
        .env_remove("SECURACV_HWM_PATH")
        .env_remove(witness_kernel::DB_KEY_SEED_ENV);
    c
}

fn source_args(db: &Path) -> Vec<String> {
    vec![
        "--db".into(),
        db.to_string_lossy().to_string(),
        "--db-key".into(),
        db_key(),
        "--public-key".into(),
        public_key_hex(),
    ]
}

/// A run pinned to a key that is not the device's cannot tell a database
/// that was swapped from a key that was mistyped: either way the verify pass
/// failed. `project` raises the alarm, and `check` names both readings. The
/// alarm's kind is whatever the first signature to fail is reported as, and
/// that depends on what the database holds.
#[test]
fn a_run_pinned_to_another_key_raises_the_alarm_and_check_says_what_that_can_mean() {
    let f = fixture();
    let dir = f.db.parent().unwrap().to_path_buf();
    let good = dir.join("good.ndjson");
    let run = bin()
        .arg("project")
        .args(source_args(&f.db))
        .args(["--omit-names", "--out"])
        .arg(&good)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let stranger = hex::encode(key("stranger").verifying_key().to_bytes());
    let pinned_elsewhere = |subcommand: &str| {
        let mut c = bin();
        c.arg(subcommand).arg("--db").arg(&f.db).args([
            "--db-key",
            &db_key(),
            "--public-key",
            &stranger,
        ]);
        c
    };

    let out = dir.join("other.ndjson");
    let run = pinned_elsewhere("project")
        .args(["--omit-names", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(
        run.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let header: Value =
        serde_json::from_slice(&std::fs::read(dir.join("other.ndjson.header.json")).unwrap())
            .unwrap();
    assert_eq!(header["verify"]["chain_valid"], json!(false));
    // The fixture holds receipts and no sealed event, so the first signature
    // the pass checks is row 0 of the policy-change history, and a failure
    // there is an error with no kind of its own (sweep A157). When that
    // error is given a kind, this assertion and the guide move with it.
    assert_eq!(header["verify"]["failure_kind"], json!("unclassified"));
    assert_eq!(
        std::fs::read(&out)
            .unwrap()
            .iter()
            .filter(|b| **b == b'\n')
            .count(),
        1,
        "the alarm is one line"
    );

    let check = pinned_elsewhere("check")
        .arg("--in")
        .arg(&good)
        .output()
        .unwrap();
    assert_eq!(check.status.code(), Some(1));
    let said = String::from_utf8_lossy(&check.stdout);
    assert!(
        said.contains(
            "MISMATCH: the database does not verify (unclassified), so nothing re-derives \
             from it; that is a finding about the database, or about the key it was checked \
             against, and not about the file"
        ),
        "{said}"
    );

    // A device's database holds sealed events too, and the pass reads them
    // before any receipt: there the same wrong key fails at a signature
    // that does have a kind.
    {
        let config = cfg(&f.db);
        let mut kernel = Kernel::open(&config).unwrap();
        let module = ModuleDescriptor {
            id: "fixture_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        kernel
            .append_event_checked(
                &module,
                CandidateEvent {
                    event_type: EventType::BoundaryCrossingObjectLarge,
                    time_bucket: TimeBucket {
                        start_epoch_s: 0,
                        size_s: 600,
                    },
                    zone_id: "zone:fixture".to_string(),
                    confidence: 0.5,
                    correlation_token: None,
                    attestation: None,
                },
                &config.kernel_version,
                &config.ruleset_id,
                config.ruleset_hash,
            )
            .unwrap();
    }
    let out = dir.join("other_with_an_event.ndjson");
    let run = pinned_elsewhere("project")
        .args(["--omit-names", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(
        run.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let header: Value = serde_json::from_slice(
        &std::fs::read(dir.join("other_with_an_event.ndjson.header.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        header["verify"]["failure_kind"],
        json!("signature-mismatch")
    );

    // Sealed events are never projected: under the right key the earlier
    // file still re-derives from the database that now holds one.
    let check = bin()
        .arg("check")
        .args(source_args(&f.db))
        .arg("--in")
        .arg(&good)
        .output()
        .unwrap();
    assert_eq!(
        check.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

/// Exit status 2 means nothing was written, also when the failure came
/// after a file was. The header path here is a link to nowhere: the first
/// look (which follows links) sees no file, the file is written, and the
/// header's exclusive create then refuses the link.
#[cfg(unix)]
#[test]
fn a_header_that_cannot_be_written_takes_the_file_back() {
    let f = fixture();
    let dir = f.db.parent().unwrap().to_path_buf();
    let out = dir.join("audit.ndjson");
    let header_path = dir.join("audit.ndjson.header.json");
    std::os::unix::fs::symlink(dir.join("nowhere"), &header_path).unwrap();

    let run = bin()
        .arg("project")
        .args(source_args(&f.db))
        .args(["--omit-names", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("audit.ndjson.header.json (an existing file is never overwritten)"),
        "{stderr}"
    );
    assert!(!out.exists(), "the file was left without its header");
    assert!(
        std::fs::symlink_metadata(&header_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "what was already at the header's name is not the tool's to touch"
    );
    assert!(
        !dir.join("nowhere").exists(),
        "nothing was written through the link"
    );
}

/// A file that could only be written in part is removed again. The binary
/// runs under a file-size limit smaller than the file (the signal that goes
/// with the limit is ignored, so the write fails with an error instead of
/// ending the process). The database is first taken out of WAL mode, so
/// that reading it creates no file of SQLite's own for the limit to refuse.
#[cfg(target_os = "linux")]
#[test]
fn a_file_cut_short_by_a_failed_write_is_removed() {
    use std::os::unix::process::CommandExt;

    const LIMIT: u64 = 4096;
    assert!(
        golden("omit.ndjson").len() as u64 > LIMIT,
        "the file must be larger than the limit for the write to fail"
    );
    let f = fixture();
    {
        let conn = Connection::open(&f.db).unwrap();
        conn.pragma_update(None, "key", format!("x'{}'", db_key()))
            .unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    let dir = f.db.parent().unwrap().to_path_buf();
    let out = dir.join("audit.ndjson");

    let mut limited = bin();
    limited
        .arg("project")
        .args(source_args(&f.db))
        .args(["--omit-names", "--out"])
        .arg(&out);
    // SAFETY: between fork and exec, two async-signal-safe calls and no
    // allocation.
    unsafe {
        limited.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: LIMIT,
                rlim_max: LIMIT,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            Ok(())
        });
    }
    let run = limited.output().unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(2), "{stderr}");
    // The failure is the write of the file itself, not something earlier
    // that would leave no file whatever the tool did.
    assert!(
        stderr.contains(&format!("writing {}", out.display())),
        "{stderr}"
    );
    assert!(!out.exists(), "a file cut short was left behind");
    assert!(!dir.join("audit.ndjson.header.json").exists());

    // The same database projects in full once the limit is gone.
    let run = bin()
        .arg("project")
        .args(source_args(&f.db))
        .args(["--omit-names", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(std::fs::read(&out).unwrap(), golden("omit.ndjson"));
}

#[test]
fn the_binary_projects_checks_and_raises_the_alarm() {
    let f = fixture();
    let dir = f.db.parent().unwrap().to_path_buf();
    let out = dir.join("audit.ndjson");

    // The names choice is forced: neither flag is a usage error.
    let none = bin()
        .arg("project")
        .args(source_args(&f.db))
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(none.status.code(), Some(2));
    assert!(!out.exists());

    let run = bin()
        .arg("project")
        .args(source_args(&f.db))
        .args(["--omit-names", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(std::fs::read(&out).unwrap(), golden("omit.ndjson"));
    let header_path = dir.join("audit.ndjson.header.json");
    assert_eq!(
        std::fs::read(&header_path).unwrap(),
        golden("omit.ndjson.header.json")
    );

    // An existing file is never overwritten.
    let again = bin()
        .arg("project")
        .args(source_args(&f.db))
        .args(["--omit-names", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(again.status.code(), Some(2));

    let ok = bin()
        .arg("check")
        .args(source_args(&f.db))
        .arg("--in")
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stdout)
    );
    let said = String::from_utf8_lossy(&ok.stdout).to_string();
    assert!(
        said.contains("verify pass: valid (signatures checked against the pinned device key)"),
        "{said}"
    );

    // A cursor run after everything projects nothing and keeps the heads.
    let next = dir.join("next.ndjson");
    let run = bin()
        .arg("project")
        .args(source_args(&f.db))
        .args(["--include-names", "--after"])
        .arg(&header_path)
        .arg("--out")
        .arg(&next)
        .output()
        .unwrap();
    assert!(run.status.success());
    assert!(std::fs::read(&next).unwrap().is_empty());

    // An edited line fails check (its digest no longer matches the header).
    let edited = String::from_utf8(golden("omit.ndjson")).unwrap().replacen(
        "\"outcome\":\"4\"",
        "\"outcome\":\"0\"",
        1,
    );
    let forged = dir.join("forged.ndjson");
    std::fs::write(&forged, &edited).unwrap();
    let mut header: Value = serde_json::from_slice(&golden("omit.ndjson.header.json")).unwrap();
    header["ndjson_sha256"] = Value::String(hex::encode(Sha256::digest(edited.as_bytes())));
    std::fs::write(
        dir.join("forged.ndjson.header.json"),
        witness_kernel::canonical_json::to_canonical_bytes(&header).unwrap(),
    )
    .unwrap();
    let bad = bin()
        .arg("check")
        .args(source_args(&f.db))
        .arg("--in")
        .arg(&forged)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad.stdout).contains("first difference at line"));

    // A database that does not verify: the alarm, exit 1, nothing projected.
    tamper(&f.db);
    let alarm = dir.join("alarm.ndjson");
    let run = bin()
        .arg("project")
        .args(source_args(&f.db))
        .args(["--include-names", "--out"])
        .arg(&alarm)
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(1));
    assert_eq!(std::fs::read(&alarm).unwrap(), golden("alarm.ndjson"));
    // The file written above is sound and the database is not: the reason
    // is about the database, and names no difference in the file.
    let conn = open_ro(&f.db);
    let key = public_key_hex();
    assert_eq!(
        check(
            &conn,
            &inputs(&key),
            &std::fs::read(&out).unwrap(),
            &std::fs::read(&header_path).unwrap()
        )
        .unwrap(),
        CheckOutcome::Mismatch(
            "the database does not verify (entry-hash-mismatch), so nothing re-derives from \
             it; that is a finding about the database, or about the key it was checked \
             against, and not about the file"
                .to_string()
        )
    );
    // The alarm itself re-derives, and still never matches.
    assert_eq!(
        check(
            &conn,
            &inputs(&key),
            &std::fs::read(&alarm).unwrap(),
            &std::fs::read(dir.join("alarm.ndjson.header.json")).unwrap()
        )
        .unwrap(),
        CheckOutcome::Mismatch(
            "the database does not verify (entry-hash-mismatch); the file is the alarm it \
             re-derives to, which projects nothing"
                .to_string()
        )
    );
}

/// What a match is allowed to say. With no pinned key the verify pass
/// anchors on the database's own key, and its verdict is `self-consistent;
/// identity unverified`: the binary prints that verdict and what it rests
/// on, and does not call the receipts verified (AGENTS.md rule 4).
#[test]
fn a_match_says_the_verdict_of_its_own_verify_pass() {
    let f = fixture();
    let dir = f.db.parent().unwrap().to_path_buf();
    let unpinned = |command: &str| {
        let mut c = bin();
        c.arg(command)
            .arg("--db")
            .arg(&f.db)
            .args(["--db-key", &db_key()]);
        c
    };
    let out = dir.join("unpinned.ndjson");
    let run = unpinned("project")
        .args(["--omit-names", "--out"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let ok = unpinned("check").arg("--in").arg(&out).output().unwrap();
    let said = String::from_utf8_lossy(&ok.stdout).to_string();
    assert!(ok.status.success(), "{said}");
    assert!(
        said.contains(
            "verify pass: self-consistent; identity unverified (no device key was pinned"
        ),
        "{said}"
    );
    assert!(
        !said.contains("verified receipts") && !said.contains(": valid"),
        "an unpinned match must not read as a pinned one: {said}"
    );

    // The library hands the same summary to any other caller.
    let conn = open_ro(&f.db);
    let none = VerifyInputs {
        public_key_hex: None,
        high_water_mark: None,
    };
    let ndjson = std::fs::read(&out).unwrap();
    let header = std::fs::read(dir.join("unpinned.ndjson.header.json")).unwrap();
    match check(&conn, &none, &ndjson, &header).unwrap() {
        CheckOutcome::Match(verify) => {
            assert!(verify.chain_valid && !verify.identity_verified);
            assert_eq!(verify.verdict, "self-consistent; identity unverified");
        }
        other => panic!("expected a match, got {other:?}"),
    }
}

/// `check` says which thing a mismatch is about. The lines of a sound file
/// re-derive whatever the verify pass was given; the header's `verify`
/// block does not, because it records what the projecting run was given.
#[test]
fn check_tells_the_verify_block_from_the_rest_of_the_header() {
    let f = fixture();
    let device_key = public_key_hex();
    let conn = open_ro(&f.db);
    let pinned = inputs(&device_key);
    let unpinned = VerifyInputs {
        public_key_hex: None,
        high_water_mark: None,
    };
    let with_key = audit_projection::run(&conn, &pinned, NamesMode::Omit, None).unwrap();
    let without = audit_projection::run(&conn, &unpinned, NamesMode::Omit, None).unwrap();
    assert_eq!(with_key.ndjson, without.ndjson, "the lines hold no verdict");
    assert_ne!(with_key.header, without.header);

    let valid = r#"{"chain_valid":true,"failure_kind":null,"high_water_mark_checked":false,"identity_verified":true,"verdict":"valid"}"#;
    let self_consistent = r#"{"chain_valid":true,"failure_kind":null,"high_water_mark_checked":false,"identity_verified":false,"verdict":"self-consistent; identity unverified"}"#;
    let reason = |header_says: &str, run_gives: &str| {
        CheckOutcome::Mismatch(format!(
            "the lines re-derive, and so does the header apart from its verify block: the \
             header records {header_says}, and this run's pass gives {run_gives}. That block \
             records what the projecting run was given, so run check with the same \
             --public-key and --high-water-mark choice"
        ))
    };
    // Written with the key pinned, checked without it, and the reverse.
    assert_eq!(
        check(&conn, &unpinned, &with_key.ndjson, &with_key.header).unwrap(),
        reason(valid, self_consistent)
    );
    assert_eq!(
        check(&conn, &pinned, &without.ndjson, &without.header).unwrap(),
        reason(self_consistent, valid)
    );
    // Under the inputs each was written with, each matches.
    assert!(matches!(
        check(&conn, &pinned, &with_key.ndjson, &with_key.header).unwrap(),
        CheckOutcome::Match(verify) if verify.identity_verified && verify.verdict == "valid"
    ));
    assert!(matches!(
        check(&conn, &unpinned, &without.ndjson, &without.header).unwrap(),
        CheckOutcome::Match(verify) if !verify.identity_verified
    ));

    // Any other member is the header not re-deriving, and is named.
    let rewrite = |edit: &dyn Fn(&mut Value)| {
        let mut header: Value = serde_json::from_slice(&with_key.header).unwrap();
        edit(&mut header);
        let mut bytes = witness_kernel::canonical_json::to_canonical_bytes(&header).unwrap();
        bytes.push(b'\n');
        bytes
    };
    let stranger = hex::encode(key("stranger").verifying_key().to_bytes());
    let other_key = rewrite(&|h| h["lineage"][0]["public_key"] = json!(stranger));
    assert_eq!(
        check(&conn, &pinned, &with_key.ndjson, &other_key).unwrap(),
        CheckOutcome::Mismatch(
            "the lines re-derive, but the header does not: its `lineage` member is not what \
             the database gives"
                .to_string()
        )
    );
    let two = rewrite(&|h| {
        h["lines"] = json!(h["lines"].as_u64().unwrap() + 1);
        h["time_rule"] = json!("bucket-end");
    });
    assert_eq!(
        check(&conn, &pinned, &with_key.ndjson, &two).unwrap(),
        CheckOutcome::Mismatch(
            "the lines re-derive, but the header does not: its members `lines`, `time_rule` \
             are not what the database gives"
                .to_string()
        )
    );
    // The same members in other bytes is not the file the tool wrote.
    let header: Value = serde_json::from_slice(&with_key.header).unwrap();
    let pretty = serde_json::to_vec_pretty(&header).unwrap();
    assert_eq!(
        check(&conn, &pinned, &with_key.ndjson, &pretty).unwrap(),
        CheckOutcome::Mismatch(
            "the lines re-derive, and the header says what the database gives, but not in \
             the canonical bytes the tool writes"
                .to_string()
        )
    );

    // An alarm never matches, and against a database that verifies the
    // reason says what the file is instead of counting lines.
    let failed = VerifySummary {
        chain_valid: false,
        verdict: "verification failed".to_string(),
        identity_verified: true,
        high_water_mark_checked: false,
        failure_kind: Some("entry-hash-mismatch"),
    };
    let alarm = audit_projection::project_alarm(&failed, NamesMode::Omit, None).unwrap();
    assert_eq!(
        check(&conn, &pinned, &alarm.ndjson, &alarm.header).unwrap(),
        CheckOutcome::Mismatch(
            "the header records a failed verify pass: the file is an alarm, which projects \
             nothing to check (this run's pass succeeds)"
                .to_string()
        )
    );
}

/// A file stays checkable after the device appends receipts: `check`
/// re-derives only the interval the file's header recorded. The file here
/// covers genesis through the `after` case's heads, as one written before
/// the later rows existed would; the database holds every row.
#[test]
fn check_holds_an_earlier_file_after_later_receipts_land() {
    let f = fixture();
    let key = public_key_hex();
    let conn = open_ro(&f.db);
    let full = audit_projection::run(&conn, &inputs(&key), NamesMode::Include, None).unwrap();
    let header: Value = serde_json::from_slice(&full.header).unwrap();
    let lineage: Vec<LineageKey> = header["lineage"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| LineageKey {
            epoch: k["epoch"].as_i64().unwrap(),
            public_key: hex::decode(k["public_key"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap(),
        })
        .collect();
    let verify = VerifySummary {
        chain_valid: true,
        verdict: header["verify"]["verdict"].as_str().unwrap().to_string(),
        identity_verified: header["verify"]["identity_verified"].as_bool().unwrap(),
        high_water_mark_checked: header["verify"]["high_water_mark_checked"]
            .as_bool()
            .unwrap(),
        failure_kind: None,
    };
    let ledgers = read_ledgers(&conn).unwrap();
    let earlier_heads = cursor_of(&rows_fixture()["cases"]["after"]);
    let earlier = project_rows_through(
        &ledgers,
        &lineage,
        &verify,
        NamesMode::Include,
        None,
        Some(&earlier_heads),
    )
    .unwrap();
    assert!(
        earlier.lines < full.lines,
        "the earlier file must cover fewer rows"
    );
    assert!(matches!(
        check(&conn, &inputs(&key), &earlier.ndjson, &earlier.header).unwrap(),
        CheckOutcome::Match(_)
    ));
    // A recorded head the database never held is refused, not matched.
    let mut forged = earlier_heads.clone();
    if let Some(Some(h)) = forged.get_mut(&Ledger::Export) {
        h.entry_hash[0] ^= 1;
    }
    let forged = project_rows_through(
        &ledgers,
        &lineage,
        &verify,
        NamesMode::Include,
        None,
        Some(&forged),
    );
    assert!(forged.is_err());
}

/// The design record's source test: the projection module and its binary
/// name no insertion-time column and no clock call, carry no network code,
/// and hold no wildcard match arm.
#[test]
fn the_projection_source_reads_no_clock_and_no_network() {
    for path in ["src/audit_projection.rs", "src/bin/audit_projection.rs"] {
        let src = std::fs::read_to_string(repo(path)).unwrap();
        for needle in [
            "created_at",
            "SystemTime",
            "Instant",
            "now(",
            "now_10min",
            "UNIX_EPOCH",
            "chrono",
            "std::net",
            "TcpListener",
            "TcpStream",
            "UdpSocket",
            "ureq",
            "tokio",
            "hyper",
            "_ =>",
        ] {
            assert!(!src.contains(needle), "{path} names {needle:?}");
        }
    }
}
