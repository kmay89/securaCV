//! The SIEM projection: the device-signed receipt ledgers reshaped into FHIR
//! R4-shaped `AuditEvent` resources, one per line (NDJSON), plus a header
//! sidecar (`securacv-fhir-audit-projection:v1`).
//!
//! Operator guide: `docs/compliance/SIEM_PROJECTION.md`. Line format:
//! `spec/audit_projection_v1.md`. Reference model and goldens:
//! `spec/fixtures/gen_audit_projection_v1.py`.
//!
//! What this module keeps, and what `tests/audit_projection.rs` holds it to:
//!
//! - **It adds no authority.** Every receipt line is tagged
//!   `derived-from-signed-receipt` and carries the receipt's entry hash, the
//!   device's Ed25519 signature over it, the signing domain and an index into
//!   the header's key lineage. The receipts stay the record.
//! - **The row set is closed.** Break-glass receipts, export receipts, the
//!   policy-change history and the clock-provenance ledger; never the sealed
//!   events, the anchor tables, conformance alarms or checkpoints.
//! - **No selection.** Every run projects every ledger contiguously, from
//!   genesis or from the row after a previous header's heads (Invariant VII).
//! - **Never projected:** requester keys, paired-credential ids, keys,
//!   envelope ids, purpose text, denial text, commitments, nonces, the row's
//!   insertion-time column (never even selected) and any anchor's genTime.
//! - **Time.** Every time on a line is the start of the receipt's own signed
//!   bucket; `period.end` is the start plus the bucket size minus one second.
//!   This module makes no clock call (a source test asserts it).
//! - **Newer rows.** A record holding a key this build does not know, or that
//!   does not parse as this build's type, becomes `unrecognized-record` with
//!   its handles. The outcome matches below are exhaustive with no wildcard
//!   arm, so a new outcome variant is a compile error here, not a silent
//!   default.
//! - **The alarm.** A failed verify pass yields exactly one tool-authored
//!   line, `source-verification-failed`, tagged `projection-alarm`; nothing
//!   is projected and the header's heads do not advance past the cursor.
//!
//! No network code and no listener live here: the output is two byte
//! strings the caller writes to files.

use std::collections::BTreeMap;

use anyhow::{anyhow, Result};
use ed25519_dalek::{Signature, VerifyingKey};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::break_glass::{BreakGlassOutcome, BreakGlassReceipt, OperatorContext, QuorumPolicy};
use crate::crypto::signatures::{
    domain_separated_hash, SignatureMode, DOMAIN_BREAK_GLASS_RECEIPT, DOMAIN_CLOCK_PROVENANCE,
    DOMAIN_EXPORT_RECEIPT, DOMAIN_POLICY_CHANGE_RECORD,
};
use crate::verify::FailureKind;
use crate::verify_runner::{run_full_verify_with_high_water_mark, VerifyReport};
use crate::{
    ClockProvenanceRecord, ExportAuthMode, ExportReceipt, HighWaterMark, PolicyChangeRecord,
    TimeBucket, CLOCK_PROVENANCE_SCHEMA_V1,
};

/// The header's format string.
pub const FORMAT: &str = "securacv-fhir-audit-projection:v1";

/// The canonical base of every `securacv-*` code system, naming system and
/// extension: a `.invalid` name nobody controls, not a locator.
pub const CANONICAL_BASE: &str = "https://securacv.invalid/fhir";

/// DICOM's controlled terminology (DCM). The meanings are pydicom 3.0.2's
/// tables generated from PS3.16, unverified against dicom.nema.org.
pub const DCM_SYSTEM: &str = "http://dicom.nema.org/resources/ontology/DCM";

/// The five `securacv-*` code systems, by id (the JSON definitions live in
/// `spec/fhir/CodeSystem-<id>.json`).
pub const CODE_SYSTEM_IDS: [&str; 5] = [
    "securacv-receipt-kind",
    "securacv-denial-code",
    "securacv-projection-tag",
    "securacv-agent-role",
    "securacv-verify-failure",
];

/// The tag on every line derived from a signed receipt.
pub const TAG_DERIVED: &str = "derived-from-signed-receipt";
/// The tag on the one tool-authored line, the alarm.
pub const TAG_ALARM: &str = "projection-alarm";
/// The receipt-kind code of the alarm line.
pub const KIND_ALARM: &str = "source-verification-failed";
/// The receipt-kind code of a record this build does not know.
pub const KIND_UNRECOGNIZED: &str = "unrecognized-record";

/// The closed `denial_code` set, in order of precedence of their prefixes.
pub const DENIAL_CODES: [&str; 5] = [
    "approval-count-exceeded",
    "request-window-expired",
    "unrecognized-trustee",
    "insufficient-approvals",
    "other",
];

/// The time rule, recorded in the header and on every timed line.
pub const TIME_RULE: &str = "bucket-start";

fn system(id: &str) -> String {
    format!("{CANONICAL_BASE}/CodeSystem/{id}")
}

/// Whether trustee ids and the requester's name and case reference reach the
/// file. There is no default: the operator chooses on every run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamesMode {
    /// Names the signed receipts carry are projected as written.
    Include,
    /// Names are left out; trustees are numbered per file (`trustee-1`, ...).
    Omit,
}

impl NamesMode {
    /// The header's word for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            NamesMode::Include => "include",
            NamesMode::Omit => "omit",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "include" => Ok(NamesMode::Include),
            "omit" => Ok(NamesMode::Omit),
            other => Err(anyhow!(
                "header names mode {other:?} is not include or omit"
            )),
        }
    }
}

/// One of the four projected ledgers, in projection order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ledger {
    /// `break_glass_receipts`.
    BreakGlass,
    /// `export_receipts`.
    Export,
    /// `policy_change_history`.
    Policy,
    /// `clock_provenance`.
    Clock,
}

impl Ledger {
    /// Every projected ledger, in the order lines are written.
    pub const ALL: [Ledger; 4] = [
        Ledger::BreakGlass,
        Ledger::Export,
        Ledger::Policy,
        Ledger::Clock,
    ];

    /// The table name, which is also the header's key for the ledger.
    pub fn table(self) -> &'static str {
        match self {
            Ledger::BreakGlass => "break_glass_receipts",
            Ledger::Export => "export_receipts",
            Ledger::Policy => "policy_change_history",
            Ledger::Clock => "clock_provenance",
        }
    }

    /// The prefix of a line's `id`.
    pub fn short(self) -> &'static str {
        match self {
            Ledger::BreakGlass => "bg",
            Ledger::Export => "ex",
            Ledger::Policy => "pc",
            Ledger::Clock => "cp",
        }
    }

    /// The domain the device signs this ledger's entry hashes under.
    pub fn domain(self) -> &'static str {
        match self {
            Ledger::BreakGlass => DOMAIN_BREAK_GLASS_RECEIPT,
            Ledger::Export => DOMAIN_EXPORT_RECEIPT,
            Ledger::Policy => DOMAIN_POLICY_CHANGE_RECORD,
            Ledger::Clock => DOMAIN_CLOCK_PROVENANCE,
        }
    }
}

/// One stored ledger row as the projection reads it: the literal payload
/// that was hashed, the chain links and the Ed25519 signature. Nothing else
/// is selected from the table.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    /// The exact `payload_json` bytes the entry hash covers.
    pub payload_json: String,
    /// The previous row's entry hash (all zero for the first row).
    pub prev_hash: [u8; 32],
    /// `sha256(prev_hash || payload_json)`.
    pub entry_hash: [u8; 32],
    /// The device's Ed25519 signature over the domain-separated entry hash.
    pub signature: Vec<u8>,
}

/// Every projected ledger's rows, in chain order.
pub type Ledgers = BTreeMap<Ledger, Vec<LedgerRow>>;

/// One ledger's head: the 1-based position of its last row and that row's
/// entry hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    /// 1-based position in the chain.
    pub seq: u64,
    /// The row's entry hash.
    pub entry_hash: [u8; 32],
}

/// A cursor: each ledger's head as a previous header recorded it (`None`
/// for a ledger that was empty, which projects from genesis).
pub type Cursor = BTreeMap<Ledger, Option<Head>>;

/// One validated key of the device-key lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineageKey {
    /// The lineage epoch (0 is genesis).
    pub epoch: i64,
    /// The Ed25519 public key.
    pub public_key: [u8; 32],
}

/// The part of the verify pass the header carries. The pass's own time
/// reading and its timeline warnings are left out: they are not facts about
/// the receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifySummary {
    /// Whether every chain link and signature passed, under the anchor the
    /// pass was given: a pinned key, or else the database's own.
    pub chain_valid: bool,
    /// The verifier's honest verdict label.
    pub verdict: String,
    /// Whether the identity anchor came from outside the database.
    pub identity_verified: bool,
    /// Whether a signed external high-water-mark was checked.
    pub high_water_mark_checked: bool,
    /// The closed failure kind (`securacv-verify-failure`) when the pass
    /// failed.
    pub failure_kind: Option<&'static str>,
}

impl VerifySummary {
    /// Fold a [`VerifyReport`] into the header's summary.
    pub fn from_report(report: &VerifyReport) -> Self {
        let failure_kind = if report.chain_valid {
            None
        } else {
            Some(match &report.failure {
                Some(failure) => failure_kind_code(failure.kind),
                None => "unclassified",
            })
        };
        Self {
            chain_valid: report.chain_valid,
            verdict: report.verdict.clone(),
            identity_verified: report.identity_verified,
            high_water_mark_checked: report.high_water_mark_checked,
            failure_kind,
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "chain_valid": self.chain_valid,
            "verdict": self.verdict,
            "identity_verified": self.identity_verified,
            "high_water_mark_checked": self.high_water_mark_checked,
            "failure_kind": self.failure_kind,
        })
    }
}

/// The closed `securacv-verify-failure` code for a verifier failure kind.
/// Exhaustive with no wildcard arm: a new kind is a compile error here.
pub fn failure_kind_code(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::PrevHashMismatch => "prev-hash-mismatch",
        FailureKind::EntryHashMismatch => "entry-hash-mismatch",
        FailureKind::SignatureMismatch => "signature-mismatch",
        FailureKind::KeyRotationInvalid => "key-rotation-invalid",
        FailureKind::CheckpointInvalid => "checkpoint-invalid",
        FailureKind::ApprovalsCommitmentMismatch => "approvals-commitment-mismatch",
        FailureKind::PolicyViolation => "policy-violation",
        FailureKind::UntrustedSigner => "untrusted-signer",
        FailureKind::HighWaterRegression => "high-water-regression",
        FailureKind::AnchorRegression => "anchor-regression",
        FailureKind::TokenRedemption => "token-redemption",
        FailureKind::ExportAuthorization => "export-authorization",
    }
}

/// The closed `denial_code` of a `Denied` receipt's reason, by prefix. The
/// reason string itself never reaches the file.
pub fn denial_code(reason: &str) -> &'static str {
    if reason.starts_with("approval count ") {
        "approval-count-exceeded"
    } else if reason.starts_with("request time window expired") {
        "request-window-expired"
    } else if reason.starts_with("unrecognized trustee approvals") {
        "unrecognized-trustee"
    } else if reason.starts_with("insufficient approvals") {
        "insufficient-approvals"
    } else {
        "other"
    }
}

/// An epoch second as an RFC 3339 UTC instant at whole seconds.
pub fn instant(epoch_s: u64) -> String {
    let (y, m, d, hh, mm, ss) = crate::epoch_civil_utc(epoch_s);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// The last second an RFC 3339 instant can name: 9999-12-31T23:59:59Z.
pub const LAST_INSTANT_S: u64 = 253_402_300_799;

/// The `(start, inclusive end)` of a bucket, or `None` for a bucket this
/// projection does not place in time: one smaller than the kernel's own
/// minimum ([`crate::MIN_BUCKET_SIZE_S`]), so that no line carries a time
/// finer than the kernel would sign, or one that ends after the last
/// instant there is a four-digit year for ([`LAST_INSTANT_S`]).
pub fn bucket_period(bucket: TimeBucket) -> Option<(String, String)> {
    if bucket.size_s < crate::MIN_BUCKET_SIZE_S {
        return None;
    }
    let end = bucket
        .start_epoch_s
        .checked_add(u64::from(bucket.size_s) - 1)
        .filter(|end| *end <= LAST_INSTANT_S)?;
    Some((instant(bucket.start_epoch_s), instant(end)))
}

// ── Reading ────────────────────────────────────────────────────────────────

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
            [table],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false))
}

fn blob32(bytes: Vec<u8>, what: &str) -> Result<[u8; 32]> {
    bytes
        .try_into()
        .map_err(|b: Vec<u8>| anyhow!("{what} is {} bytes, not 32", b.len()))
}

/// Read every projected ledger in chain order. Selects only the payload,
/// the two hashes and the Ed25519 signature: the row's insertion-time column
/// is never read.
pub fn read_ledgers(conn: &Connection) -> Result<Ledgers> {
    let mut out = Ledgers::new();
    for ledger in Ledger::ALL {
        let table = ledger.table();
        let mut rows = Vec::new();
        if table_exists(conn, table)? {
            let mut stmt = conn.prepare(&format!(
                "SELECT payload_json, prev_hash, entry_hash, signature FROM {table} ORDER BY id ASC"
            ))?;
            let mut cursor = stmt.query([])?;
            while let Some(row) = cursor.next()? {
                rows.push(LedgerRow {
                    payload_json: row.get(0)?,
                    prev_hash: blob32(row.get(1)?, &format!("{table}.prev_hash"))?,
                    entry_hash: blob32(row.get(2)?, &format!("{table}.entry_hash"))?,
                    signature: row.get(3)?,
                });
            }
        }
        out.insert(ledger, rows);
    }
    Ok(out)
}

// ── The cursor and the header ─────────────────────────────────────────────

fn heads_value(heads: &Cursor) -> Value {
    let mut map = Map::new();
    for ledger in Ledger::ALL {
        let head = heads.get(&ledger).copied().flatten();
        map.insert(
            ledger.table().to_string(),
            match head {
                Some(h) => json!({"seq": h.seq, "entry_hash": hex::encode(h.entry_hash)}),
                None => Value::Null,
            },
        );
    }
    Value::Object(map)
}

fn empty_cursor() -> Cursor {
    Ledger::ALL.iter().map(|l| (*l, None)).collect()
}

/// A parsed header sidecar: what `--after` and `check` read back.
#[derive(Debug, Clone, PartialEq)]
pub struct Header {
    /// The names mode the file was written under.
    pub names: NamesMode,
    /// The cursor the file started after (`None` from genesis).
    pub after: Option<Cursor>,
    /// Each ledger's head when the file was written: the next run's cursor.
    pub heads: Cursor,
    /// `sha256` of the NDJSON file, lowercase hex.
    pub ndjson_sha256: String,
    /// How many device keys the header's lineage held when the file was
    /// written; `check` re-derives against that prefix, so a later rotation
    /// does not fail an earlier file.
    pub lineage_len: usize,
    /// Whether the header records a failed verify pass: the file is then
    /// the alarm, which projects nothing.
    pub alarm: bool,
}

fn parse_heads(value: &Value) -> Result<Cursor> {
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow!("header heads is not an object"))?;
    let known: Vec<&str> = Ledger::ALL.iter().map(|l| l.table()).collect();
    if let Some(extra) = obj.keys().find(|k| !known.contains(&k.as_str())) {
        return Err(anyhow!("header heads names an unknown ledger {extra:?}"));
    }
    let mut out = Cursor::new();
    for ledger in Ledger::ALL {
        let head = match obj.get(ledger.table()) {
            None | Some(Value::Null) => None,
            Some(v) => {
                let seq = v
                    .get("seq")
                    .and_then(Value::as_u64)
                    .filter(|s| *s >= 1)
                    .ok_or_else(|| anyhow!("header head {} has no seq", ledger.table()))?;
                let hash_hex = v
                    .get("entry_hash")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("header head {} has no entry_hash", ledger.table()))?;
                let bytes = hex::decode(hash_hex)
                    .map_err(|e| anyhow!("header head {}: {e}", ledger.table()))?;
                Some(Head {
                    seq,
                    entry_hash: blob32(bytes, "header head entry_hash")?,
                })
            }
        };
        out.insert(ledger, head);
    }
    Ok(out)
}

/// Parse a header sidecar. Refuses another format.
pub fn parse_header(bytes: &[u8]) -> Result<Header> {
    let value: Value = serde_json::from_slice(bytes)?;
    let format = value.get("format").and_then(Value::as_str);
    if format != Some(FORMAT) {
        return Err(anyhow!(
            "not a {FORMAT} header (format {:?})",
            format.unwrap_or("absent")
        ));
    }
    let names = NamesMode::parse(
        value
            .get("names")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("header has no names mode"))?,
    )?;
    let after = match value.get("after") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_heads(v)?),
    };
    let heads = parse_heads(
        value
            .get("heads")
            .ok_or_else(|| anyhow!("header has no heads"))?,
    )?;
    let ndjson_sha256 = value
        .get("ndjson_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("header has no ndjson_sha256"))?
        .to_string();
    let lineage_len = value
        .get("lineage")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("header has no lineage"))?
        .len();
    let alarm = !value
        .get("verify")
        .and_then(|v| v.get("chain_valid"))
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow!("header has no verify.chain_valid"))?;
    Ok(Header {
        names,
        after,
        heads,
        ndjson_sha256,
        lineage_len,
        alarm,
    })
}

// ── Projection ────────────────────────────────────────────────────────────

/// The two outputs of one run.
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    /// The NDJSON file: one AuditEvent per line, each line ending in `\n`.
    pub ndjson: Vec<u8>,
    /// The header sidecar (`<file>.header.json`), ending in `\n`.
    pub header: Vec<u8>,
    /// Whether this is the alarm (the verify pass failed).
    pub alarm: bool,
    /// The number of lines in `ndjson`.
    pub lines: usize,
}

fn canonical(value: &Value) -> Result<Vec<u8>> {
    crate::canonical_json::to_canonical_bytes(value)
}

fn coding(system_id: &str, code: &str) -> Value {
    json!({"system": system(system_id), "code": code})
}

fn dcm(code: &str, display: &str) -> Value {
    json!({"system": DCM_SYSTEM, "code": code, "display": display})
}

fn detail(kind: &str, value: impl Into<String>) -> Value {
    json!({"type": kind, "valueString": value.into()})
}

fn agent(role: &str, requestor: bool, who: Option<String>) -> Value {
    let mut a = json!({
        "type": {"coding": [coding("securacv-agent-role", role)]},
        "requestor": requestor,
    });
    if let Some(name) = who {
        a["who"] = json!({"display": name});
    }
    a
}

fn hash_identifier(hash: &[u8; 32]) -> Value {
    json!({"identifier": {
        "system": format!("{CANONICAL_BASE}/NamingSystem/receipt-entry-hash"),
        "value": hex::encode(hash),
    }})
}

/// Per-file name handling: raw names, or trustees numbered by first
/// appearance.
struct Names {
    mode: NamesMode,
    trustees: BTreeMap<String, usize>,
}

impl Names {
    fn trustee(&mut self, id: &str) -> String {
        match self.mode {
            NamesMode::Include => id.to_string(),
            NamesMode::Omit => {
                let next = self.trustees.len() + 1;
                let n = *self.trustees.entry(id.to_string()).or_insert(next);
                format!("trustee-{n}")
            }
        }
    }

    fn requester(&self, ctx: &OperatorContext) -> Option<String> {
        match self.mode {
            NamesMode::Include => Some(ctx.requester_name.clone()),
            NamesMode::Omit => None,
        }
    }

    fn case_ref(&self, ctx: &OperatorContext) -> Option<String> {
        match self.mode {
            NamesMode::Include => ctx.case_ref.clone(),
            NamesMode::Omit => None,
        }
    }
}

/// What one row is, once its key set and type are checked.
enum Shape {
    BreakGlass(BreakGlassReceipt),
    Export(ExportReceipt),
    Policy(PolicyChangeRecord),
    Clock(ClockProvenanceRecord),
    Unrecognized,
}

// The key sets this build knows, per object in each record. A key outside
// them makes the whole record `unrecognized-record`.
const BUCKET_KEYS: &[&str] = &["start_epoch_s", "size_s"];
const OPERATOR_KEYS: &[&str] = &["requester_name", "reason_code", "case_ref", "requester_key"];
const BREAK_GLASS_KEYS: &[&str] = &[
    "vault_envelope_id",
    "request_hash",
    "ruleset_hash",
    "time_bucket",
    "trustees_used",
    "approvals_commitment",
    "policy_commitment",
    "outcome",
    "purpose",
    "context",
    "request_bucket",
];
const DENIED_KEYS: &[&str] = &["reason"];
const REDEEMED_KEYS: &[&str] = &["nonce", "receipt_entry_hash"];
const UNSEALED_KEYS: &[&str] = &[
    "redemption_entry_hash",
    "plaintext_commitment",
    "recipient_commitment",
];
const OUTCOME_VARIANT_KEYS: &[(&str, &[&str])] = &[
    ("Denied", DENIED_KEYS),
    ("TokenRedeemed", REDEEMED_KEYS),
    ("Unsealed", UNSEALED_KEYS),
];
const EXPORT_KEYS: &[&str] = &[
    "time_bucket",
    "ruleset_hash",
    "batch_size",
    "artifact_hash",
    "auth_mode",
    "window",
    "token_id",
    "context",
    "authorizing_receipt",
];
const WINDOW_KEYS: &[&str] = &["start_epoch_s", "end_epoch_s"];
const EXPORT_CONTEXT_KEYS: &[&str] = &["operator", "recipient_commitment"];
const POLICY_RECORD_KEYS: &[&str] = &[
    "prev_policy",
    "new_policy",
    "change_hash",
    "time_bucket",
    "bootstrap",
    "approvals_commitment",
];
const QUORUM_KEYS: &[&str] = &["n", "m", "trustees", "vault"];
const TRUSTEE_KEYS: &[&str] = &["id", "public_key"];
const VAULT_KEYS: &[&str] = &["crypto_mode"];
const CLOCK_KEYS: &[&str] = &[
    "schema",
    "time_bucket",
    "anchor_id",
    "token_sha256",
    "observed_offset_s",
    "poll_gap_s",
    "kernel_version",
];

/// `true` when `value` is an object whose keys are all in `known` (or is
/// absent or null, which the typed parse then judges).
fn keys_ok(value: Option<&Value>, known: &[&str]) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Object(map)) => map.keys().all(|k| known.contains(&k.as_str())),
        Some(Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_)) => true,
    }
}

fn policy_keys_ok(value: Option<&Value>) -> bool {
    if !keys_ok(value, QUORUM_KEYS) {
        return false;
    }
    let Some(policy) = value else {
        return true;
    };
    let trustees_ok = match policy.get("trustees") {
        Some(Value::Array(items)) => items.iter().all(|t| keys_ok(Some(t), TRUSTEE_KEYS)),
        None | Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => true,
        Some(Value::Object(_)) => true,
    };
    trustees_ok && keys_ok(policy.get("vault"), VAULT_KEYS)
}

/// The key-set check, by ledger. Only objects whose fields this build reads
/// or whose meaning it relies on are walked.
fn known_key_set(ledger: Ledger, v: &Value) -> bool {
    if !v.is_object() {
        return false;
    }
    match ledger {
        Ledger::BreakGlass => {
            let outcome_ok = match v.get("outcome") {
                Some(Value::Object(map)) => map.iter().all(|(variant, body)| {
                    // An unknown variant fails the typed parse below.
                    let known = OUTCOME_VARIANT_KEYS
                        .iter()
                        .find(|(name, _)| name == variant)
                        .map_or(&[][..], |(_, keys)| *keys);
                    keys_ok(Some(body), known)
                }),
                None | Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => {
                    true
                }
                Some(Value::Array(_)) => true,
            };
            keys_ok(Some(v), BREAK_GLASS_KEYS)
                && keys_ok(v.get("time_bucket"), BUCKET_KEYS)
                && keys_ok(v.get("request_bucket"), BUCKET_KEYS)
                && keys_ok(v.get("context"), OPERATOR_KEYS)
                && outcome_ok
        }
        Ledger::Export => {
            let ctx = v.get("context");
            keys_ok(Some(v), EXPORT_KEYS)
                && keys_ok(v.get("time_bucket"), BUCKET_KEYS)
                && keys_ok(v.get("window"), WINDOW_KEYS)
                && keys_ok(ctx, EXPORT_CONTEXT_KEYS)
                && keys_ok(ctx.and_then(|c| c.get("operator")), OPERATOR_KEYS)
        }
        Ledger::Policy => {
            keys_ok(Some(v), POLICY_RECORD_KEYS)
                && keys_ok(v.get("time_bucket"), BUCKET_KEYS)
                && policy_keys_ok(v.get("prev_policy"))
                && policy_keys_ok(v.get("new_policy"))
        }
        Ledger::Clock => {
            keys_ok(Some(v), CLOCK_KEYS)
                && keys_ok(v.get("time_bucket"), BUCKET_KEYS)
                && v.get("schema").and_then(Value::as_str) == Some(CLOCK_PROVENANCE_SCHEMA_V1)
        }
    }
}

fn shape_of(ledger: Ledger, payload: &str) -> Shape {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        return Shape::Unrecognized;
    };
    if !known_key_set(ledger, &value) {
        return Shape::Unrecognized;
    }
    let parsed = match ledger {
        Ledger::BreakGlass => serde_json::from_value(value).map(Shape::BreakGlass),
        Ledger::Export => serde_json::from_value(value).map(Shape::Export),
        Ledger::Policy => serde_json::from_value(value).map(Shape::Policy),
        Ledger::Clock => serde_json::from_value(value).map(Shape::Clock),
    };
    parsed.unwrap_or(Shape::Unrecognized)
}

/// What a recognized record says, ready to render.
struct Facts {
    kind: &'static str,
    type_code: (&'static str, &'static str),
    dcm_subtype: Option<(&'static str, &'static str)>,
    outcome: &'static str,
    bucket: TimeBucket,
    denial: Option<&'static str>,
    requester: Option<Option<String>>,
    trustees: Vec<String>,
    details: Vec<Value>,
    linked: Option<(&'static str, [u8; 32])>,
}

const SECURITY_ALERT: (&str, &str) = ("110113", "Security Alert");
const EXPORT: (&str, &str) = ("110106", "Export");
const APPLICATION_ACTIVITY: (&str, &str) = ("110100", "Application Activity");
const OVERRIDE_STARTED: (&str, &str) = ("110127", "Emergency Override Started");
const RESTRICTED_FUNCTION: (&str, &str) = ("110132", "Use of Restricted Function");
const SECURITY_CONFIGURATION: (&str, &str) = ("110129", "Security Configuration");

fn facts(shape: Shape, names: &mut Names) -> Option<Facts> {
    match shape {
        Shape::Unrecognized => None,
        Shape::BreakGlass(r) => {
            let (kind, type_code, dcm_subtype, outcome, denial, linked) = match &r.outcome {
                BreakGlassOutcome::Granted => {
                    ("break-glass-granted", SECURITY_ALERT, None, "0", None, None)
                }
                BreakGlassOutcome::Denied { reason } => (
                    "break-glass-denied",
                    SECURITY_ALERT,
                    None,
                    "4",
                    Some(denial_code(reason)),
                    None,
                ),
                BreakGlassOutcome::TokenRedeemed {
                    nonce: _,
                    receipt_entry_hash,
                } => (
                    "break-glass-token-redeemed",
                    SECURITY_ALERT,
                    Some(OVERRIDE_STARTED),
                    "0",
                    None,
                    Some(("redeemed grant", *receipt_entry_hash)),
                ),
                BreakGlassOutcome::Unsealed {
                    redemption_entry_hash,
                    plaintext_commitment: _,
                    recipient_commitment: _,
                } => (
                    "break-glass-unsealed",
                    EXPORT,
                    Some(RESTRICTED_FUNCTION),
                    "0",
                    None,
                    Some(("redemption", *redemption_entry_hash)),
                ),
                BreakGlassOutcome::Vetoed {
                    receipt_entry_hash, ..
                } => (
                    "break-glass-vetoed",
                    SECURITY_ALERT,
                    None,
                    "0",
                    None,
                    Some(("vetoed grant", *receipt_entry_hash)),
                ),
            };
            let mut details = Vec::new();
            if let Some(case_ref) = r.context.as_ref().and_then(|c| names.case_ref(c)) {
                details.push(detail("case-ref", case_ref));
            }
            Some(Facts {
                kind,
                type_code,
                dcm_subtype,
                outcome,
                bucket: r.time_bucket,
                denial,
                requester: r.context.as_ref().map(|c| names.requester(c)),
                trustees: r
                    .trustees_used
                    .iter()
                    .map(|t| names.trustee(&t.0))
                    .collect(),
                details,
                linked,
            })
        }
        Shape::Export(r) => {
            let kind = match r.auth_mode {
                Some(ExportAuthMode::SelfExport) => "export-self",
                Some(ExportAuthMode::Api) => "export-api",
                Some(ExportAuthMode::Paired) => "export-paired",
                Some(ExportAuthMode::BreakGlass) => "export-break-glass",
                None => "export-unlabeled",
            };
            let operator = r.context.as_ref().and_then(|c| c.operator.as_ref());
            let mut details = vec![detail("batch-size", r.batch_size.to_string())];
            if let Some(case_ref) = operator.and_then(|o| names.case_ref(o)) {
                details.push(detail("case-ref", case_ref));
            }
            Some(Facts {
                kind,
                type_code: EXPORT,
                dcm_subtype: None,
                outcome: "0",
                bucket: r.time_bucket,
                denial: None,
                requester: operator.map(|o| names.requester(o)),
                trustees: Vec::new(),
                details,
                linked: r.authorizing_receipt.map(|h| ("authorizing grant", h)),
            })
        }
        Shape::Policy(r) => {
            let quorum = |p: &QuorumPolicy| format!("{}-of-{}", p.n, p.m);
            let mut details = vec![detail("quorum", quorum(&r.new_policy))];
            if let Some(prev) = &r.prev_policy {
                details.push(detail("prior-quorum", quorum(prev)));
            }
            Some(Facts {
                kind: if r.bootstrap {
                    "policy-bootstrap"
                } else {
                    "policy-change"
                },
                type_code: SECURITY_ALERT,
                dcm_subtype: Some(SECURITY_CONFIGURATION),
                outcome: "0",
                bucket: r.time_bucket,
                denial: None,
                requester: None,
                trustees: Vec::new(),
                details,
                linked: None,
            })
        }
        Shape::Clock(r) => {
            let mut details = Vec::new();
            if let Some(offset) = r.observed_offset_s {
                details.push(detail("observed-offset-s", offset.to_string()));
            }
            if let Some(gap) = r.poll_gap_s {
                details.push(detail("poll-gap-s", gap.to_string()));
            }
            Some(Facts {
                kind: "clock-provenance",
                type_code: APPLICATION_ACTIVITY,
                dcm_subtype: None,
                outcome: "0",
                bucket: r.time_bucket,
                denial: None,
                requester: None,
                trustees: Vec::new(),
                details,
                linked: None,
            })
        }
    }
}

fn lineage_index(
    lineage: &[LineageKey],
    domain: &str,
    entry_hash: &[u8; 32],
    signature: &[u8],
) -> Option<usize> {
    let sig: [u8; 64] = signature.try_into().ok()?;
    let sig = Signature::from_bytes(&sig);
    let message = domain_separated_hash(domain, entry_hash);
    lineage.iter().position(|key| {
        VerifyingKey::from_bytes(&key.public_key)
            .map(|vk| vk.verify_strict(&message, &sig).is_ok())
            .unwrap_or(false)
    })
}

fn line(
    ledger: Ledger,
    seq: u64,
    row: &LedgerRow,
    index: usize,
    names: &mut Names,
) -> Result<Value> {
    let handles = vec![
        detail("ledger", ledger.table()),
        detail("seq", seq.to_string()),
        detail("signing-domain", ledger.domain()),
        detail("ed25519-signature", hex::encode(&row.signature)),
        detail("lineage-index", index.to_string()),
    ];
    let mut event = json!({
        "resourceType": "AuditEvent",
        "id": format!("{}-{}", ledger.short(), seq),
        "meta": {"tag": [coding("securacv-projection-tag", TAG_DERIVED)]},
        "source": {"observer": {"display": "SecuraCV device"}},
    });
    let shape = shape_of(ledger, &row.payload_json);
    let facts = facts(shape, names);
    let period = facts.as_ref().and_then(|f| bucket_period(f.bucket));
    let (Some(f), Some((start, end))) = (facts, period) else {
        event["type"] = dcm(APPLICATION_ACTIVITY.0, APPLICATION_ACTIVITY.1);
        event["subtype"] = json!([coding("securacv-receipt-kind", KIND_UNRECOGNIZED)]);
        event["agent"] = json!([agent("device", false, None)]);
        event["entity"] = json!([{
            "what": hash_identifier(&row.entry_hash),
            "type": coding("securacv-receipt-kind", KIND_UNRECOGNIZED),
            "detail": handles,
        }]);
        return Ok(event);
    };
    event["type"] = dcm(f.type_code.0, f.type_code.1);
    let mut subtype = Vec::new();
    if let Some((code, display)) = f.dcm_subtype {
        subtype.push(dcm(code, display));
    }
    subtype.push(coding("securacv-receipt-kind", f.kind));
    event["subtype"] = Value::Array(subtype);
    event["recorded"] = Value::String(start.clone());
    event["_recorded"] = json!({"extension": [{
        "url": format!("{CANONICAL_BASE}/StructureDefinition/time-rule"),
        "valueCode": TIME_RULE,
    }]});
    event["period"] = json!({"start": start, "end": end});
    event["outcome"] = Value::String(f.outcome.to_string());
    if let Some(code) = f.denial {
        event["extension"] = json!([{
            "url": format!("{CANONICAL_BASE}/StructureDefinition/denial-code"),
            "valueCoding": coding("securacv-denial-code", code),
        }]);
    }
    let mut agents = vec![agent("device", false, None)];
    if let Some(who) = f.requester {
        agents.push(agent("requester", true, who));
    }
    for trustee in f.trustees {
        agents.push(agent("trustee", false, Some(trustee)));
    }
    event["agent"] = Value::Array(agents);
    let mut details = handles;
    details.extend(f.details);
    let mut entities = vec![json!({
        "what": hash_identifier(&row.entry_hash),
        "type": coding("securacv-receipt-kind", f.kind),
        "detail": details,
    })];
    if let Some((description, hash)) = f.linked {
        entities.push(json!({"what": hash_identifier(&hash), "description": description}));
    }
    event["entity"] = Value::Array(entities);
    Ok(event)
}

fn header_bytes(
    names: NamesMode,
    verify: &VerifySummary,
    after: Option<&Cursor>,
    heads: &Cursor,
    lineage: &[LineageKey],
    ndjson: &[u8],
    lines: usize,
) -> Result<Vec<u8>> {
    let lineage: Vec<Value> = lineage
        .iter()
        .enumerate()
        .map(|(index, k)| {
            json!({"index": index, "epoch": k.epoch, "public_key": hex::encode(k.public_key)})
        })
        .collect();
    let header = json!({
        "format": FORMAT,
        "authority": "none: a projection of the device-signed receipt ledgers, which are the record",
        "fhir": "R4-shaped AuditEvent; not a validated FHIR profile",
        "names": names.as_str(),
        "time_rule": TIME_RULE,
        "verify": verify.to_value(),
        "after": after.map(heads_value),
        "heads": heads_value(heads),
        "lineage": lineage,
        "lines": lines,
        "ndjson_sha256": hex::encode(Sha256::digest(ndjson)),
    });
    let mut out = canonical(&header)?;
    out.push(b'\n');
    Ok(out)
}

/// The alarm: exactly one tool-authored line, and a header whose heads are
/// the cursor it was given (a failed run never advances).
pub fn project_alarm(
    verify: &VerifySummary,
    names: NamesMode,
    after: Option<&Cursor>,
) -> Result<Projection> {
    let kind = verify.failure_kind.unwrap_or("unclassified");
    let event = json!({
        "resourceType": "AuditEvent",
        "id": KIND_ALARM,
        "meta": {"tag": [coding("securacv-projection-tag", TAG_ALARM)]},
        "type": dcm(SECURITY_ALERT.0, SECURITY_ALERT.1),
        "subtype": [coding("securacv-receipt-kind", KIND_ALARM)],
        "outcome": "8",
        "extension": [{
            "url": format!("{CANONICAL_BASE}/StructureDefinition/verify-failure"),
            "valueCoding": coding("securacv-verify-failure", kind),
        }],
        "agent": [agent("projection-tool", false, None)],
        "source": {"observer": {"display": "audit_projection"}},
    });
    let mut ndjson = canonical(&event)?;
    ndjson.push(b'\n');
    let heads = after.cloned().unwrap_or_else(empty_cursor);
    let header = header_bytes(names, verify, after, &heads, &[], &ndjson, 1)?;
    Ok(Projection {
        ndjson,
        header,
        alarm: true,
        lines: 1,
    })
}

/// Project ledgers the verify pass has passed; `verify` is that pass's
/// summary, taken as given. Pure: the same rows, lineage, summary, names
/// mode and cursor always give the same bytes. Refuses a broken chain link,
/// a cursor head that is not in its ledger, and a signature no lineage key
/// verifies (the verify pass should have stopped all three).
pub fn project_rows(
    ledgers: &Ledgers,
    lineage: &[LineageKey],
    verify: &VerifySummary,
    names_mode: NamesMode,
    after: Option<&Cursor>,
) -> Result<Projection> {
    project_rows_through(ledgers, lineage, verify, names_mode, after, None)
}

/// Where `head` sits in `rows` (a zero-based index), or an error naming
/// `what` when that head is not in this database's history.
fn head_index(rows: &[LedgerRow], ledger: Ledger, head: Head, what: &str) -> Result<usize> {
    usize::try_from(head.seq.wrapping_sub(1))
        .ok()
        .filter(|i| rows.get(*i).map(|r| r.entry_hash) == Some(head.entry_hash))
        .ok_or_else(|| {
            anyhow!(
                "{what}: {} head #{} {} is not in this database's history",
                ledger.table(),
                head.seq,
                hex::encode(head.entry_hash)
            )
        })
}

/// [`project_rows`], stopping each ledger at `upto`'s head when one is
/// given: the interval an earlier file covered, so receipts appended since
/// do not change what it re-derives to. Refuses an `upto` head that is not
/// in its ledger, or that sits before the `after` cursor.
pub fn project_rows_through(
    ledgers: &Ledgers,
    lineage: &[LineageKey],
    verify: &VerifySummary,
    names_mode: NamesMode,
    after: Option<&Cursor>,
    upto: Option<&Cursor>,
) -> Result<Projection> {
    if !verify.chain_valid {
        return project_alarm(verify, names_mode, after);
    }
    let mut names = Names {
        mode: names_mode,
        trustees: BTreeMap::new(),
    };
    let mut ndjson = Vec::new();
    let mut lines = 0usize;
    let mut heads = Cursor::new();
    for ledger in Ledger::ALL {
        let empty = Vec::new();
        let rows = ledgers.get(&ledger).unwrap_or(&empty);
        let mut expected_prev = [0u8; 32];
        for row in rows {
            if row.prev_hash != expected_prev {
                return Err(anyhow!(
                    "{}: prev_hash sequence broken; refusing to project",
                    ledger.table()
                ));
            }
            expected_prev = row.entry_hash;
        }
        let start = match after.and_then(|c| c.get(&ledger).copied().flatten()) {
            None => 0usize,
            Some(head) => head_index(rows, ledger, head, "--after")? + 1,
        };
        let end = match upto {
            None => rows.len(),
            Some(c) => match c.get(&ledger).copied().flatten() {
                None => 0,
                Some(head) => head_index(rows, ledger, head, "the header's heads")? + 1,
            },
        };
        if end < start {
            return Err(anyhow!(
                "{}: the header's head precedes its --after cursor",
                ledger.table()
            ));
        }
        let rows = &rows[..end];
        for (i, row) in rows.iter().enumerate().skip(start) {
            let seq = i as u64 + 1;
            let index = lineage_index(lineage, ledger.domain(), &row.entry_hash, &row.signature)
                .ok_or_else(|| {
                    anyhow!(
                        "{} #{seq}: no lineage key verifies the signature; refusing to project",
                        ledger.table()
                    )
                })?;
            let event = line(ledger, seq, row, index, &mut names)?;
            ndjson.extend(canonical(&event)?);
            ndjson.push(b'\n');
            lines += 1;
        }
        heads.insert(
            ledger,
            rows.last().map(|r| Head {
                seq: rows.len() as u64,
                entry_hash: r.entry_hash,
            }),
        );
    }
    let header = header_bytes(names_mode, verify, after, &heads, lineage, &ndjson, lines)?;
    Ok(Projection {
        ndjson,
        header,
        alarm: false,
        lines,
    })
}

/// What the verify pass is run with.
#[derive(Debug, Clone, Default)]
pub struct VerifyInputs<'a> {
    /// An out-of-band device public key (hex); `None` anchors on the
    /// database's own key and the verdict says so.
    pub public_key_hex: Option<&'a str>,
    /// A signed external high-water-mark to fail closed against.
    pub high_water_mark: Option<&'a HighWaterMark>,
}

/// Run the verify pass, then project, inside one read transaction so the
/// rows projected are the rows the pass read. A failed pass gives the alarm.
pub fn run(
    conn: &Connection,
    inputs: &VerifyInputs<'_>,
    names: NamesMode,
    after: Option<&Cursor>,
) -> Result<Projection> {
    conn.execute_batch("BEGIN DEFERRED;")?;
    let result = run_in_snapshot(conn, inputs, names, after, None);
    let _ = conn.execute_batch("ROLLBACK;");
    result.map(|(projection, _)| projection)
}

/// The projection and the summary of the verify pass it was made under.
fn run_in_snapshot(
    conn: &Connection,
    inputs: &VerifyInputs<'_>,
    names: NamesMode,
    after: Option<&Cursor>,
    bound: Option<(&Cursor, usize)>,
) -> Result<(Projection, VerifySummary)> {
    let report = run_full_verify_with_high_water_mark(
        conn,
        inputs.public_key_hex,
        None,
        SignatureMode::Compat,
        inputs.high_water_mark,
        |_| {},
    )?;
    let verify = VerifySummary::from_report(&report);
    if !verify.chain_valid {
        return Ok((project_alarm(&verify, names, after)?, verify));
    }
    let genesis = crate::verify_helpers::load_verifying_key(conn, inputs.public_key_hex, None)?;
    let lineage: Vec<LineageKey> =
        crate::reconstruct_device_key_lineage_from(conn, &genesis.to_bytes())?
            .into_iter()
            .map(|e| LineageKey {
                epoch: e.epoch,
                public_key: e.public_key,
            })
            .collect();
    let lineage = match bound {
        None => &lineage[..],
        Some((_, len)) => lineage
            .get(..len)
            .ok_or_else(|| anyhow!("the header's lineage is longer than the database's"))?,
    };
    let ledgers = read_ledgers(conn)?;
    let projection = project_rows_through(
        &ledgers,
        lineage,
        &verify,
        names,
        after,
        bound.map(|(c, _)| c),
    )?;
    Ok((projection, verify))
}

/// What `check` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The file and its header re-derive byte for byte. The summary is this
    /// run's verify pass, which the match makes equal to the header's
    /// `verify` block. Report it as it is: a pass that was given no
    /// out-of-band key says `self-consistent; identity unverified`, and so
    /// must whoever prints the match.
    Match(VerifySummary),
    /// They do not. The reason says which of three things it is about: the
    /// database (its verify pass failed), the lines, or the header.
    Mismatch(String),
}

/// Why a header that parsed is not the header re-derived, as the reason of
/// a mismatch: which top-level members differ. The `verify` block is told
/// apart from the rest because it alone depends on what the pass was given
/// (a pinned key or none, a high-water-mark or none) and not only on the
/// database. Called once the lines are known to re-derive.
fn header_difference(derived: &[u8], given: &[u8]) -> String {
    let members = |bytes: &[u8]| {
        serde_json::from_slice::<Value>(bytes)
            .ok()
            .and_then(|value| value.as_object().cloned())
    };
    let (Some(derived), Some(given)) = (members(derived), members(given)) else {
        return "the lines re-derive, but the header does not".to_string();
    };
    let differing: std::collections::BTreeSet<&str> = derived
        .keys()
        .chain(given.keys())
        .filter(|key| derived.get(*key) != given.get(*key))
        .map(String::as_str)
        .collect();
    let differing: Vec<&str> = differing.into_iter().collect();
    let block = |header: &Map<String, Value>| match header.get("verify") {
        None => "no verify block".to_string(),
        Some(v) => canonical(v)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_else(|| v.to_string()),
    };
    match differing.as_slice() {
        [] => "the lines re-derive, and the header says what the database gives, but not \
               in the canonical bytes the tool writes"
            .to_string(),
        ["verify"] => format!(
            "the lines re-derive, and so does the header apart from its verify block: the \
             header records {}, and this run's pass gives {}. That block records what the \
             projecting run was given, so run check with the same --public-key and \
             --high-water-mark choice",
            block(&given),
            block(&derived)
        ),
        names => format!(
            "the lines re-derive, but the header does not: {} not what the database gives",
            match names {
                [one] => format!("its `{one}` member is"),
                many => format!("its members `{}` are", many.join("`, `")),
            }
        ),
    }
}

/// Re-derive a projection from the database and compare it with a file and
/// its header byte for byte, after checking the file's digest against the
/// header. The names mode and the cursor are read from the header.
///
/// The database is judged before the file: when this run's verify pass
/// fails, nothing re-derives, and the reason says that instead of naming a
/// difference in a file that may be sound. The header's `verify` block
/// records the pass the projecting run made, so it re-derives only under
/// the inputs that run had; a difference there alone is reported as that,
/// with both blocks, and not as a header that does not re-derive.
pub fn check(
    conn: &Connection,
    inputs: &VerifyInputs<'_>,
    ndjson: &[u8],
    header_bytes: &[u8],
) -> Result<CheckOutcome> {
    let header = parse_header(header_bytes)?;
    let digest = hex::encode(Sha256::digest(ndjson));
    if digest != header.ndjson_sha256 {
        return Ok(CheckOutcome::Mismatch(format!(
            "the file's sha256 {digest} is not the header's {}",
            header.ndjson_sha256
        )));
    }
    // Re-derive only the interval the file covered: from its cursor through
    // its recorded heads, against the lineage prefix it recorded. Receipts
    // appended since must not fail an earlier file; a recorded head that is
    // not in this database's history is refused.
    conn.execute_batch("BEGIN DEFERRED;")?;
    let derived = run_in_snapshot(
        conn,
        inputs,
        header.names,
        header.after.as_ref(),
        Some((&header.heads, header.lineage_len)),
    );
    let _ = conn.execute_batch("ROLLBACK;");
    let (derived, verify) = match derived {
        Ok(d) => d,
        Err(e) => {
            return Ok(CheckOutcome::Mismatch(format!(
                "the file's interval does not re-derive: {e}"
            )))
        }
    };
    if derived.alarm {
        let kind = verify.failure_kind.unwrap_or("unclassified");
        return Ok(CheckOutcome::Mismatch(
            if derived.ndjson == ndjson && derived.header == header_bytes {
                format!(
                    "the database does not verify ({kind}); the file is the alarm it \
                     re-derives to, which projects nothing"
                )
            } else {
                format!(
                    "the database does not verify ({kind}), so nothing re-derives from it; \
                     that is a finding about the database, or about the key it was checked \
                     against, and not about the file"
                )
            },
        ));
    }
    if header.alarm {
        return Ok(CheckOutcome::Mismatch(
            "the header records a failed verify pass: the file is an alarm, which projects \
             nothing to check (this run's pass succeeds)"
                .to_string(),
        ));
    }
    if derived.ndjson != ndjson {
        let first = derived
            .ndjson
            .split(|b| *b == b'\n')
            .zip(ndjson.split(|b| *b == b'\n'))
            .position(|(a, b)| a != b)
            .map(|i| format!("line {}", i + 1))
            .unwrap_or_else(|| "the line count".to_string());
        return Ok(CheckOutcome::Mismatch(format!(
            "the file does not re-derive from the database's receipts; first difference at \
             {first}"
        )));
    }
    if derived.header != header_bytes {
        return Ok(CheckOutcome::Mismatch(header_difference(
            &derived.header,
            header_bytes,
        )));
    }
    Ok(CheckOutcome::Match(verify))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denial_codes_by_prefix() {
        assert_eq!(
            denial_code("approval count 65 exceeds maximum 64"),
            "approval-count-exceeded"
        );
        assert_eq!(
            denial_code("request time window expired: opened in bucket 0+600s, now 600+600s"),
            "request-window-expired"
        );
        assert_eq!(
            denial_code("unrecognized trustee approvals: mallory"),
            "unrecognized-trustee"
        );
        assert_eq!(
            denial_code("insufficient approvals: 1/2"),
            "insufficient-approvals"
        );
        assert_eq!(denial_code("the vault is sealed"), "other");
        assert_eq!(denial_code(""), "other");
        for code in ["approval-count-exceeded", "other"] {
            assert!(DENIAL_CODES.contains(&code));
        }
    }

    #[test]
    fn bucket_period_is_inclusive_and_whole_seconds() {
        let bucket = TimeBucket {
            start_epoch_s: 1_767_225_600,
            size_s: 600,
        };
        assert_eq!(
            bucket_period(bucket),
            Some((
                "2026-01-01T00:00:00Z".to_string(),
                "2026-01-01T00:09:59Z".to_string()
            ))
        );
        // No line carries a time finer than the kernel's own minimum
        // bucket: a smaller one gives no period, and the record's line is
        // then `unrecognized-record`, which has no time on it at all.
        for size_s in [0, 1, 60, crate::MIN_BUCKET_SIZE_S - 1] {
            assert_eq!(
                bucket_period(TimeBucket {
                    start_epoch_s: 0,
                    size_s
                }),
                None,
                "a {size_s} s bucket"
            );
        }
        assert_eq!(
            bucket_period(TimeBucket {
                start_epoch_s: 0,
                size_s: crate::MIN_BUCKET_SIZE_S
            }),
            Some((
                "1970-01-01T00:00:00Z".to_string(),
                "1970-01-01T00:04:59Z".to_string()
            ))
        );
        // Nor does a bucket that ends after the last instant with a
        // four-digit year, or past what a u64 holds.
        assert_eq!(
            bucket_period(TimeBucket {
                start_epoch_s: LAST_INSTANT_S - 599,
                size_s: 600
            }),
            Some((
                "9999-12-31T23:50:00Z".to_string(),
                "9999-12-31T23:59:59Z".to_string()
            ))
        );
        for start_epoch_s in [LAST_INSTANT_S - 598, u64::MAX - 10] {
            assert_eq!(
                bucket_period(TimeBucket {
                    start_epoch_s,
                    size_s: 600
                }),
                None,
                "a bucket starting at {start_epoch_s}"
            );
        }
    }

    /// The corner records both implementations answer alike: the committed
    /// table is read here and by the reference model
    /// (`spec/fixtures/gen_audit_projection_v1.py`), and each must give
    /// every case the answer the table records.
    #[test]
    fn the_corner_records_get_the_answer_the_table_records() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/spec/fixtures/audit_projection_v1/corners.json"
        );
        let table: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(cases.len() >= 10, "the table lost its cases");
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let ledger = Ledger::ALL
                .into_iter()
                .find(|l| l.table() == case["table"].as_str().unwrap())
                .unwrap_or_else(|| panic!("{name}: unknown table"));
            let mut names = Names {
                mode: NamesMode::Omit,
                trustees: BTreeMap::new(),
            };
            let recognized = facts(
                shape_of(ledger, case["payload"].as_str().unwrap()),
                &mut names,
            )
            .and_then(|f| bucket_period(f.bucket))
            .is_some();
            assert_eq!(recognized, case["recognized"].as_bool().unwrap(), "{name}");
        }
    }

    #[test]
    fn unknown_keys_make_a_record_unrecognized() {
        let export = r#"{"time_bucket":{"start_epoch_s":0,"size_s":600},"ruleset_hash":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"batch_size":1,"artifact_hash":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}"#;
        assert!(matches!(shape_of(Ledger::Export, export), Shape::Export(_)));
        let newer = export.replacen("\"batch_size\"", "\"recipient\":\"x\",\"batch_size\"", 1);
        assert!(matches!(
            shape_of(Ledger::Export, &newer),
            Shape::Unrecognized
        ));
        let nested = export.replacen(
            "\"start_epoch_s\":0,",
            "\"start_epoch_s\":0,\"precise_s\":7,",
            1,
        );
        assert!(matches!(
            shape_of(Ledger::Export, &nested),
            Shape::Unrecognized
        ));
        assert!(matches!(
            shape_of(Ledger::Export, "[]"),
            Shape::Unrecognized
        ));
        assert!(matches!(
            shape_of(Ledger::Export, "not json"),
            Shape::Unrecognized
        ));
        let auth = export.replacen(
            "\"batch_size\"",
            "\"auth_mode\":\"courier\",\"batch_size\"",
            1,
        );
        assert!(matches!(
            shape_of(Ledger::Export, &auth),
            Shape::Unrecognized
        ));
    }

    #[test]
    fn omitted_names_number_trustees_by_first_appearance() {
        let mut names = Names {
            mode: NamesMode::Omit,
            trustees: BTreeMap::new(),
        };
        assert_eq!(names.trustee("bob"), "trustee-1");
        assert_eq!(names.trustee("alice"), "trustee-2");
        assert_eq!(names.trustee("bob"), "trustee-1");
        let ctx = OperatorContext::new("Dana", "drill", Some("C-1"), None).unwrap();
        assert_eq!(names.requester(&ctx), None);
        assert_eq!(names.case_ref(&ctx), None);
        let mut include = Names {
            mode: NamesMode::Include,
            trustees: BTreeMap::new(),
        };
        assert_eq!(include.trustee("bob"), "bob");
        assert_eq!(include.requester(&ctx).as_deref(), Some("Dana"));
    }

    #[test]
    fn the_alarm_is_one_tagged_line_and_keeps_the_cursor() {
        let verify = VerifySummary {
            chain_valid: false,
            verdict: "verification failed".into(),
            identity_verified: true,
            high_water_mark_checked: false,
            failure_kind: Some("entry-hash-mismatch"),
        };
        let mut cursor = empty_cursor();
        cursor.insert(
            Ledger::Export,
            Some(Head {
                seq: 3,
                entry_hash: [7u8; 32],
            }),
        );
        let p = project_alarm(&verify, NamesMode::Omit, Some(&cursor)).unwrap();
        assert!(p.alarm);
        assert_eq!(p.lines, 1);
        let text = String::from_utf8(p.ndjson.clone()).unwrap();
        assert_eq!(text.matches('\n').count(), 1);
        assert!(text.contains(TAG_ALARM) && !text.contains(TAG_DERIVED));
        assert!(text.contains("\"outcome\":\"8\""));
        let header = parse_header(&p.header).unwrap();
        assert_eq!(header.heads, cursor);
        assert_eq!(header.after, Some(cursor));
    }

    #[test]
    fn every_failure_kind_has_a_kebab_code() {
        let kinds = [
            FailureKind::PrevHashMismatch,
            FailureKind::EntryHashMismatch,
            FailureKind::SignatureMismatch,
            FailureKind::KeyRotationInvalid,
            FailureKind::CheckpointInvalid,
            FailureKind::ApprovalsCommitmentMismatch,
            FailureKind::PolicyViolation,
            FailureKind::UntrustedSigner,
            FailureKind::HighWaterRegression,
            FailureKind::AnchorRegression,
            FailureKind::TokenRedemption,
            FailureKind::ExportAuthorization,
        ];
        let codes: std::collections::BTreeSet<&str> =
            kinds.iter().map(|k| failure_kind_code(*k)).collect();
        assert_eq!(codes.len(), kinds.len());
        for code in codes {
            let serde = code.replace('-', "_");
            assert!(serde.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
        }
    }
}
