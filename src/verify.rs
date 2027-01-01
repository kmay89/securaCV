use anyhow::{anyhow, Result};
use ed25519_dalek::VerifyingKey;
use rusqlite::{Connection, OptionalExtension, Row};
use serde::Serialize;

use crate::crypto::signatures::{
    verify_rotation_attestation, verify_rotation_authorization, PqPublicKey, SignatureMode,
    SignatureSet, DOMAIN_BREAK_GLASS_RECEIPT, DOMAIN_CHECKPOINT, DOMAIN_CLOCK_PROVENANCE,
    DOMAIN_EXPORT_RECEIPT, DOMAIN_POLICY_CHANGE_RECORD, DOMAIN_SEALED_LOG_ENTRY,
};
use crate::{
    approvals_commitment, hash_entry, verify_approval, verify_entry_signature, Approval,
    BreakGlassOutcome, BreakGlassReceipt, QuorumPolicy, SealedLogRecord,
};

/// Which tamper-evident structure a verification failure occurred in.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailedLedger {
    SealedEvents,
    BreakGlassReceipts,
    ExportReceipts,
    Checkpoint,
    KeyLineage,
    /// The signed external high-water-mark (`ENTERPRISE_CUSTODY.md` §2).
    HighWaterMark,
    /// The RFC 3161 anchor table (auxiliary evidence about the ledgers, checked structurally).
    Anchors,
    /// The clock-provenance ledger (device clock vs TSA `genTime`, one
    /// device-signed record per anchor row; `src/clock_provenance.rs`).
    ClockProvenance,
    /// The OpenTimestamps anchor table (`ots_anchors`, auxiliary evidence
    /// about the ledgers, checked structurally; serde `"ots_anchors"`).
    OtsAnchors,
}

/// What kind of check failed. Drives the plain-language diagnosis the CLIs
/// and the offline viewer print alongside the raw error.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    PrevHashMismatch,
    EntryHashMismatch,
    SignatureMismatch,
    KeyRotationInvalid,
    CheckpointInvalid,
    ApprovalsCommitmentMismatch,
    PolicyViolation,
    UntrustedSigner,
    /// The live sealed log is behind the signed external high-water-mark:
    /// tail truncation, whole-file rollback, or a wipe.
    HighWaterRegression,
    /// A head-kind anchor covers a hash that is not in its declared ledger's history, or that survives only in a
    /// checkpoint whose signature does not verify: rollback, truncation, or a different history than the one anchored.
    AnchorRegression,
    /// The break-glass receipt chain's record of token redemptions is
    /// inconsistent: one nonce redeemed twice, a redemption that names no
    /// earlier `Granted` receipt (or restates it wrongly), or a nonce burned
    /// in the anti-replay table with no signed redemption row behind it, or an
    /// unseal record that names no redemption or repeats one.
    TokenRedemption,
    /// An export receipt's link to the break-glass grant that authorized it
    /// (`authorizing_receipt`) does not hold: the grant is missing, is for
    /// another envelope, was never spent, authorized two exports, or the
    /// receipt restates an operator beside it (rules R0–R6).
    ExportAuthorization,
}

/// Structured verification failure. `Display` reproduces the exact legacy
/// error string (`detail`), so `VerifyReport.error` and existing consumers
/// see unchanged text while new consumers can read the typed location/kind.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyFailure {
    pub ledger: FailedLedger,
    /// The row the check failed at; for `ledger == anchors` this is the
    /// `tsa_anchors` row id; for `ots_anchors`, the `ots_anchors` row id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<i64>,
    pub kind: FailureKind,
    pub detail: String,
}

impl std::fmt::Display for VerifyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for VerifyFailure {}

fn fail(
    ledger: FailedLedger,
    entry_id: Option<i64>,
    kind: FailureKind,
    detail: String,
) -> anyhow::Error {
    anyhow::Error::new(VerifyFailure {
        ledger,
        entry_id,
        kind,
        detail,
    })
}

#[derive(Debug, Clone)]
pub struct CheckpointInfo {
    pub chain_head_hash: Option<[u8; 32]>,
    pub signatures: Option<SignatureSet>,
    pub cutoff_event_id: Option<i64>,
    /// The device key that signed this checkpoint (NULL on pre-rotation databases).
    pub signer_public_key: Option<[u8; 32]>,
}

#[derive(Debug, Clone)]
pub struct AlarmEntry {
    pub created_at: i64,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy)]
pub struct BreakGlassReceiptCounts {
    pub total: u64,
    pub granted: u64,
    pub denied: u64,
    /// `TokenRedeemed` rows: one per token actually spent at the unseal gate.
    pub redeemed: u64,
    /// `Unsealed` rows: one per decrypt the device recorded after a redemption.
    pub unsealed: u64,
    /// `Vetoed` rows: one per grant a trustee stopped (custody epoch).
    pub vetoed: u64,
}

/// What a checkpoint's signature was found to cover (see `log::checkpoint_message`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointBinding {
    /// No checkpoint has been written yet.
    Absent,
    /// The signature covers the chain head AND `cutoff_event_id`.
    CutoffSigned,
    /// The signature covers the chain head only — a checkpoint written before the
    /// cutoff was bound, whose `cutoff_event_id` is an unsigned column.
    HeadOnly,
}

pub fn verify_checkpoint_signature(
    verifying_key: &VerifyingKey,
    checkpoint: &CheckpointInfo,
    mode: SignatureMode,
    pq_public_key: Option<&PqPublicKey>,
) -> Result<CheckpointBinding> {
    match (
        checkpoint.chain_head_hash,
        checkpoint.signatures.as_ref(),
        checkpoint.cutoff_event_id,
    ) {
        (None, None, None) => Ok(CheckpointBinding::Absent),
        (Some(head), Some(sig), Some(cutoff)) => {
            let bound = crate::log::checkpoint_message(&head, cutoff);
            if verify_entry_signature(
                verifying_key,
                &bound,
                sig,
                mode,
                pq_public_key,
                DOMAIN_CHECKPOINT,
            )
            .is_ok()
            {
                return Ok(CheckpointBinding::CutoffSigned);
            }
            verify_entry_signature(
                verifying_key,
                &head,
                sig,
                mode,
                pq_public_key,
                DOMAIN_CHECKPOINT,
            )
            .map(|_| CheckpointBinding::HeadOnly)
            .map_err(|e| {
                fail(
                    FailedLedger::Checkpoint,
                    None,
                    FailureKind::CheckpointInvalid,
                    format!("checkpoint signature verification failed: {}", e),
                )
            })
        }
        _ => Err(fail(
            FailedLedger::Checkpoint,
            None,
            FailureKind::CheckpointInvalid,
            "checkpoint is partially populated; integrity verification cannot proceed".to_string(),
        )),
    }
}

/// The checkpoint columns every checkpoint reader decodes, in the order
/// [`decode_checkpoint_row`] expects them.
const CHECKPOINT_COLUMNS: &str =
    "chain_head_hash, signature, pq_signature, pq_scheme, cutoff_event_id, signer_public_key";

/// Decode one `checkpoints` row selected with [`CHECKPOINT_COLUMNS`]. Shared by
/// [`latest_checkpoint`] and [`checkpoint_by_id`] so the two cannot drift.
fn decode_checkpoint_row(row: &Row<'_>) -> Result<CheckpointInfo> {
    let head = blob32(row, 0)?;
    let signature: Vec<u8> = row.get(1)?;
    let pq_signature: Option<Vec<u8>> = row.get(2)?;
    let pq_scheme: Option<String> = row.get(3)?;
    let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;
    let cutoff_event_id: i64 = row.get(4)?;
    let signer_public_key: Option<Vec<u8>> = row.get(5)?;
    let signer_public_key = match signer_public_key {
        Some(bytes) if bytes.len() == 32 => {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            Some(out)
        }
        Some(_) => return Err(anyhow!("corrupt checkpoint signer_public_key length")),
        None => None,
    };
    Ok(CheckpointInfo {
        chain_head_hash: Some(head),
        signatures: Some(signature_set),
        cutoff_event_id: Some(cutoff_event_id),
        signer_public_key,
    })
}

pub fn latest_checkpoint(conn: &Connection) -> Result<CheckpointInfo> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CHECKPOINT_COLUMNS} FROM checkpoints ORDER BY id DESC LIMIT 1"
    ))?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        decode_checkpoint_row(row)
    } else {
        Ok(CheckpointInfo {
            chain_head_hash: None,
            signatures: None,
            cutoff_event_id: None,
            signer_public_key: None,
        })
    }
}

/// One checkpoint row by id — the witness a pruned anchored head survives
/// as. Reading it is a database operation: a missing or undecodable row is a
/// plain `Err`, like the cutoff checkpoint's read; only the signature checks
/// the caller runs on the result decide a verdict.
pub fn checkpoint_by_id(conn: &Connection, id: i64) -> Result<CheckpointInfo> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CHECKPOINT_COLUMNS} FROM checkpoints WHERE id = ?1"
    ))?;
    let mut rows = stmt.query([id])?;
    match rows.next()? {
        Some(row) => decode_checkpoint_row(row),
        None => Err(anyhow!("checkpoint #{id} does not exist")),
    }
}

pub fn count_alarms(conn: &Connection) -> Result<u64> {
    let mut stmt = conn.prepare("SELECT COUNT(*) FROM conformance_alarms")?;
    let count: i64 = stmt.query_row([], |row| row.get(0))?;
    Ok(u64::try_from(count)?)
}

pub fn load_alarms(conn: &Connection) -> Result<Vec<AlarmEntry>> {
    let mut stmt =
        conn.prepare("SELECT created_at, code, message FROM conformance_alarms ORDER BY id ASC")?;
    let mut rows = stmt.query([])?;
    let mut alarms = Vec::new();
    while let Some(row) = rows.next()? {
        alarms.push(AlarmEntry {
            created_at: row.get(0)?,
            code: row.get(1)?,
            message: row.get(2)?,
        });
    }
    Ok(alarms)
}

pub fn load_break_glass_policy(conn: &Connection) -> Result<Option<QuorumPolicy>> {
    let mut stmt = conn.prepare("SELECT policy_json FROM break_glass_policy WHERE id = 1")?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        let policy_json: String = row.get(0)?;
        let policy: QuorumPolicy = serde_json::from_str(&policy_json)?;
        policy.validate()?;
        Ok(Some(policy))
    } else {
        Ok(None)
    }
}

/// The quorum policies that the policy-change history proves were genuinely in
/// force — the ground truth for "was this receipt's declared policy era ever
/// real?". Unlike a naive read of the payloads, this **authenticates the whole
/// ledger** before trusting any era, so a device-key holder cannot inject a
/// fabricated era to launder a forged receipt:
///
/// 1. **Chain + device signature.** Each row must link (`prev_hash`), hash
///    (`entry_hash = SHA256(prev_hash ‖ payload_json)`) and carry a valid
///    device signature under `DOMAIN_POLICY_CHANGE_RECORD`.
/// 2. **Approvals binding.** The stored `approvals_json` must match the
///    `approvals_commitment` inside the signed payload (so approvals cannot be
///    swapped or deleted after signing).
/// 3. **Per-transition quorum consent.** Every non-bootstrap row must carry
///    ≥ `prev_policy.n` distinct valid policy-change approvals from its own
///    `prev_policy` over the recorded `change_hash`, and its `prev_policy` must
///    be the previous row's `new_policy` (era continuity). Only the first row
///    may be a device-key-only bootstrap.
///
/// A row that fails any check makes the whole ledger untrusted (`Err`) — a
/// tamper signal, not a silent skip. On a legacy database with no history table
/// this returns an empty vec and callers keep the pre-history lenient behavior.
///
/// Residual (tracked, ENTERPRISE_CUSTODY §2): a host attacker who deletes the
/// entire ledger and re-bootstraps with their own quorum defeats this, but that
/// re-roots every era — previously-valid receipts stop resolving, and the
/// change is visible against an out-of-band anchor of the history head. That is
/// the same host-trust boundary the external high-water-mark work closes.
pub fn load_authenticated_policy_eras(
    conn: &Connection,
    trusted_signers: &[VerifyingKey],
    pq_public_key: Option<&PqPublicKey>,
) -> Result<Vec<QuorumPolicy>> {
    // The table may not exist on a pre-feature database.
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='policy_change_history' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !exists {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT payload_json, approvals_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme \
         FROM policy_change_history ORDER BY id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut out: Vec<QuorumPolicy> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut expected_prev = [0u8; 32];
    let mut prev_new_commitment: Option<[u8; 32]> = None;
    let mut index = 0u64;
    let mut last_ok_signer = 0usize;
    while let Some(row) = rows.next()? {
        let payload: String = row.get(0)?;
        let approvals_json: String = row.get(1)?;
        let prev_hash = blob32(row, 2)?;
        let entry_hash = blob32(row, 3)?;
        let signature: Vec<u8> = row.get(4)?;
        let pq_signature: Option<Vec<u8>> = row.get(5)?;
        let pq_scheme: Option<String> = row.get(6)?;

        // (1) chain linkage + entry hash.
        if prev_hash != expected_prev {
            return Err(anyhow!(
                "policy-change history broken at row {}: prev_hash does not link",
                index
            ));
        }
        if crate::hash_entry(&expected_prev, payload.as_bytes()) != entry_hash {
            return Err(anyhow!(
                "policy-change history broken at row {}: entry_hash mismatch",
                index
            ));
        }
        // (1) device signature over the entry hash — by any validated lineage
        // key: policy changes recorded after a device-key rotation are signed
        // by the then-current key, not genesis.
        let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;
        verify_entry_signature_any(
            trusted_signers,
            &mut last_ok_signer,
            &entry_hash,
            &signature_set,
            SignatureMode::Compat,
            pq_public_key,
            DOMAIN_POLICY_CHANGE_RECORD,
        )
        .map_err(|e| {
            anyhow!(
                "policy-change history row {}: device signature invalid: {}",
                index,
                e
            )
        })?;

        let record: crate::PolicyChangeRecord = serde_json::from_str(&payload)?;
        record.new_policy.validate()?;

        // (2) approvals binding: the stored approvals must match the signed
        // commitment.
        let approvals: Vec<Approval> = serde_json::from_str(&approvals_json)?;
        if approvals_commitment(&approvals) != record.approvals_commitment {
            return Err(anyhow!(
                "policy-change history row {}: approvals do not match the signed commitment",
                index
            ));
        }

        if record.bootstrap {
            // Only the FIRST row may be a bootstrap (device-key-only).
            if index != 0 {
                return Err(anyhow!(
                    "policy-change history row {}: bootstrap after the first entry",
                    index
                ));
            }
        } else {
            // (3) per-transition quorum consent from the prior era.
            let prev = record.prev_policy.as_ref().ok_or_else(|| {
                anyhow!(
                    "policy-change history row {}: non-bootstrap change without a prev_policy",
                    index
                )
            })?;
            prev.validate()?;
            // Era continuity: this change must start from the era the previous
            // row ended at.
            if let Some(prev_commitment) = prev_new_commitment {
                if prev.full_commitment() != prev_commitment {
                    return Err(anyhow!(
                        "policy-change history row {}: prev_policy is not the prior era",
                        index
                    ));
                }
            }
            // The recorded change_hash must be the one over (prev, new, bucket).
            let expected_change_hash = crate::break_glass::PolicyChangeProposal {
                prev_policy_commitment: prev.full_commitment(),
                new_policy: record.new_policy.clone(),
                time_bucket: record.time_bucket,
            }
            .change_hash();
            if expected_change_hash != record.change_hash {
                return Err(anyhow!(
                    "policy-change history row {}: change_hash does not match its policies",
                    index
                ));
            }
            let valid = crate::break_glass::count_valid_distinct_policy_change_approvals(
                prev,
                &record.change_hash,
                &approvals,
            );
            if valid < prev.n as usize {
                return Err(anyhow!(
                    "policy-change history row {}: only {} of {} required prior-quorum approvals are valid",
                    index,
                    valid,
                    prev.n
                ));
            }
        }

        for policy in [record.prev_policy.clone(), Some(record.new_policy.clone())]
            .into_iter()
            .flatten()
        {
            if policy.validate().is_ok() && seen.insert(policy.commitment()) {
                out.push(policy);
            }
        }
        prev_new_commitment = Some(record.new_policy.full_commitment());
        expected_prev = entry_hash;
        index += 1;
    }
    Ok(out)
}

/// Resolve the quorum policy a receipt should be re-derived against, using the
/// receipt's recorded `policy_commitment`:
/// - zero (a pre-field receipt) or the current policy's commitment → the
///   current policy;
/// - otherwise a historical era: the policy from `history` whose commitment
///   matches. When `history` is non-empty and none matches, the receipt claims
///   an era that never existed — `Err` (a forged/unverifiable receipt).
/// - `Ok(None)` means "unresolved on a legacy database (no history recorded)":
///   the caller preserves the pre-history behavior of not re-deriving, since it
///   cannot prove the era either way.
fn resolve_receipt_policy<'a>(
    current_policy: &'a QuorumPolicy,
    history: &'a [QuorumPolicy],
    receipt: &BreakGlassReceipt,
) -> Result<Option<&'a QuorumPolicy>> {
    if receipt.policy_commitment == [0u8; 32]
        || receipt.policy_commitment == current_policy.commitment()
    {
        return Ok(Some(current_policy));
    }
    if let Some(p) = history
        .iter()
        .find(|p| p.commitment() == receipt.policy_commitment)
    {
        return Ok(Some(p));
    }
    if history.is_empty() {
        // Legacy database: no policy-change history exists, so an era mismatch
        // cannot be distinguished from a legitimate pre-feature rotation.
        // Preserve the historical lenient behavior (do not re-derive) rather
        // than raise a false tamper alarm on an old deployment.
        return Ok(None);
    }
    Err(anyhow!(
        "break-glass receipt policy_commitment {} matches neither the current policy nor any \
         recorded policy-change history entry — the policy era it claims cannot be verified",
        hex::encode(receipt.policy_commitment)
    ))
}

pub fn verify_events_with<F>(
    conn: &Connection,
    verifying_key: &VerifyingKey,
    checkpoint_head: Option<[u8; 32]>,
    mode: SignatureMode,
    pq_public_key: Option<&PqPublicKey>,
    mut on_event: F,
) -> Result<u64>
where
    F: FnMut(i64, [u8; 32]),
{
    let mut stmt = conn.prepare(
        "SELECT id, payload_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme FROM sealed_events ORDER BY id ASC",
    )?;

    let mut rows = stmt.query([])?;
    let mut expected_prev: [u8; 32] = checkpoint_head.unwrap_or([0u8; 32]);
    // The verifying key for the *start* of the walked range. It advances as the chain
    // crosses device-key rotation records, so the whole log stays verifiable across
    // identity changes (anchored to the genesis key the caller seeds here).
    let mut active_key = *verifying_key;
    let mut count = 0u64;

    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let payload: String = row.get(1)?;
        let prev_hash = blob32(row, 2)?;
        let entry_hash = blob32(row, 3)?;
        let signature: Vec<u8> = row.get(4)?;
        let pq_signature: Option<Vec<u8>> = row.get(5)?;
        let pq_scheme: Option<String> = row.get(6)?;
        let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;

        if prev_hash != expected_prev {
            return Err(fail(
                FailedLedger::SealedEvents,
                Some(id),
                FailureKind::PrevHashMismatch,
                format!(
                    "integrity check failed at id {}: prev_hash={}, expected_prev={}",
                    id,
                    hex::encode(prev_hash),
                    hex::encode(expected_prev)
                ),
            ));
        }

        let computed = hash_entry(&expected_prev, payload.as_bytes());
        if computed != entry_hash {
            return Err(fail(
                FailedLedger::SealedEvents,
                Some(id),
                FailureKind::EntryHashMismatch,
                format!(
                    "integrity check failed at id {}: computed_hash={}, stored_hash={}",
                    id,
                    hex::encode(computed),
                    hex::encode(entry_hash)
                ),
            ));
        }

        if verify_entry_signature(
            &active_key,
            &entry_hash,
            &signature_set,
            mode,
            pq_public_key,
            DOMAIN_SEALED_LOG_ENTRY,
        )
        .is_err()
        {
            return Err(fail(
                FailedLedger::SealedEvents,
                Some(id),
                FailureKind::SignatureMismatch,
                format!(
                    "integrity check failed at id {}: signature mismatch (stored={})",
                    id,
                    hex::encode(signature_set.ed25519_signature)
                ),
            ));
        }

        // Follow device-key rotations. A KeyRotation record is signed by the *retiring*
        // key (verified just above as `active_key`); after validating the incoming key's
        // possession attestation we advance the expected verifying key for later entries.
        if let Ok(SealedLogRecord::KeyRotation(rotation)) =
            SealedLogRecord::deserialize_compat(&payload)
        {
            if rotation.prev_public_key != active_key.to_bytes() {
                return Err(fail(
                    FailedLedger::SealedEvents,
                    Some(id),
                    FailureKind::KeyRotationInvalid,
                    format!(
                        "key rotation at id {}: prev_public_key does not match the active verifying key",
                        id
                    ),
                ));
            }
            let new_key = crate::crypto::signatures::verifying_key_strict(&rotation.new_public_key)
                .map_err(|e| {
                    fail(
                        FailedLedger::SealedEvents,
                        Some(id),
                        FailureKind::KeyRotationInvalid,
                        format!("key rotation at id {}: invalid new public key: {}", id, e),
                    )
                })?;
            // Retiring key authorized the successor; the new key proves possession. The entry
            // signature (verified above under `active_key`) already proves the predecessor
            // signed this rotation into the chain, so the explicit authorization is required
            // only when present — legacy records written before the field existed carry an
            // empty authorization and are anchored solely by that entry signature.
            if !rotation.prev_key_authorization.is_empty() {
                verify_rotation_authorization(
                    &active_key,
                    &rotation.prev_public_key,
                    &rotation.new_public_key,
                    &rotation.prev_key_authorization,
                )
                .map_err(|e| {
                    fail(
                        FailedLedger::SealedEvents,
                        Some(id),
                        FailureKind::KeyRotationInvalid,
                        format!("key rotation at id {}: {}", id, e),
                    )
                })?;
            }
            verify_rotation_attestation(
                &new_key,
                &rotation.prev_public_key,
                &rotation.new_public_key,
                &rotation.new_key_attestation,
            )
            .map_err(|e| {
                fail(
                    FailedLedger::SealedEvents,
                    Some(id),
                    FailureKind::KeyRotationInvalid,
                    format!("key rotation at id {}: {}", id, e),
                )
            })?;
            active_key = new_key;
        }

        on_event(id, entry_hash);

        expected_prev = entry_hash;
        count += 1;
    }

    Ok(count)
}

/// Verify an entry-hash signature set against the genesis-anchored device key
/// lineage. Receipt-ledger and policy-change rows are signed by the device key
/// **current at write time**, so a ledger legitimately mixes signers across a
/// `rotate_device_identity`; every lineage key was cryptographically validated
/// during reconstruction (possession attestation + predecessor authorization
/// anchored at genesis), so any of them is an acceptable signer, and a
/// signature that verifies under none of them is a forgery or corruption.
///
/// `last_ok` caches the index of the last key that verified: rows are appended
/// in key order, so contiguous runs verify on the first try.
fn verify_entry_signature_any(
    trusted_signers: &[VerifyingKey],
    last_ok: &mut usize,
    entry_hash: &[u8; 32],
    signatures: &SignatureSet,
    mode: SignatureMode,
    pq_public_key: Option<&PqPublicKey>,
    domain: &str,
) -> Result<()> {
    if trusted_signers.is_empty() {
        return Err(anyhow!("no trusted signer keys supplied"));
    }
    let n = trusted_signers.len();
    let start = (*last_ok).min(n - 1);
    let mut last_err = None;
    for offset in 0..n {
        let idx = (start + offset) % n;
        match verify_entry_signature(
            &trusted_signers[idx],
            entry_hash,
            signatures,
            mode,
            pq_public_key,
            domain,
        ) {
            Ok(()) => {
                *last_ok = idx;
                return Ok(());
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.expect("at least one signer was tried"))
}

pub fn verify_break_glass_receipts_with<F>(
    conn: &Connection,
    trusted_signers: &[VerifyingKey],
    policy: Option<&QuorumPolicy>,
    mode: SignatureMode,
    pq_public_key: Option<&PqPublicKey>,
    mut on_receipt: F,
) -> Result<BreakGlassReceiptCounts>
where
    F: FnMut(i64, [u8; 32]),
{
    let mut stmt = conn.prepare(
        "SELECT id, created_at, payload_json, approvals_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme FROM break_glass_receipts ORDER BY id ASC",
    )?;

    // Ground truth for a receipt's declared policy era: the authenticated
    // policy-change history (chain + device signature + approvals binding +
    // per-transition quorum consent). Loaded once for the whole ledger walk.
    let history = load_authenticated_policy_eras(conn, trusted_signers, pq_public_key)?;

    let mut rows = stmt.query([])?;
    let mut expected_prev = [0u8; 32];
    let mut count = 0u64;
    let mut granted = 0u64;
    let mut denied = 0u64;
    let mut last_ok_signer = 0usize;
    let mut redemptions = RedemptionLedger::default();

    while let Some(row) = rows.next()? {
        let policy = policy.ok_or_else(|| {
            fail(
                FailedLedger::BreakGlassReceipts,
                None,
                FailureKind::PolicyViolation,
                "break-glass quorum policy is not configured".to_string(),
            )
        })?;
        let id: i64 = row.get(0)?;
        let _created_at: i64 = row.get(1)?;
        let payload: String = row.get(2)?;
        let approvals_json: String = row.get(3)?;
        let prev_hash = blob32(row, 4)?;
        let entry_hash = blob32(row, 5)?;
        let signature: Vec<u8> = row.get(6)?;
        let pq_signature: Option<Vec<u8>> = row.get(7)?;
        let pq_scheme: Option<String> = row.get(8)?;
        let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;

        if prev_hash != expected_prev {
            return Err(fail(
                FailedLedger::BreakGlassReceipts,
                Some(id),
                FailureKind::PrevHashMismatch,
                format!(
                    "integrity check failed at receipt id {}: prev_hash={}, expected_prev={}",
                    id,
                    hex::encode(prev_hash),
                    hex::encode(expected_prev)
                ),
            ));
        }

        let computed = hash_entry(&expected_prev, payload.as_bytes());
        if computed != entry_hash {
            return Err(fail(
                FailedLedger::BreakGlassReceipts,
                Some(id),
                FailureKind::EntryHashMismatch,
                format!(
                    "integrity check failed at receipt id {}: computed_hash={}, stored_hash={}",
                    id,
                    hex::encode(computed),
                    hex::encode(entry_hash)
                ),
            ));
        }

        if verify_entry_signature_any(
            trusted_signers,
            &mut last_ok_signer,
            &entry_hash,
            &signature_set,
            mode,
            pq_public_key,
            DOMAIN_BREAK_GLASS_RECEIPT,
        )
        .is_err()
        {
            return Err(fail(
                FailedLedger::BreakGlassReceipts,
                Some(id),
                FailureKind::SignatureMismatch,
                format!(
                    "integrity check failed at receipt id {}: signature mismatch (stored={})",
                    id,
                    hex::encode(signature_set.ed25519_signature)
                ),
            ));
        }

        let receipt: BreakGlassReceipt = serde_json::from_str(&payload)?;
        match receipt.outcome {
            BreakGlassOutcome::Granted => granted += 1,
            BreakGlassOutcome::Denied { .. } => denied += 1,
            BreakGlassOutcome::TokenRedeemed { .. }
            | BreakGlassOutcome::Unsealed { .. }
            | BreakGlassOutcome::Vetoed { .. } => {}
        }
        let approvals: Vec<Approval> = serde_json::from_str(&approvals_json)?;
        let commitment = approvals_commitment(&approvals);
        if commitment != receipt.approvals_commitment {
            return Err(fail(
                FailedLedger::BreakGlassReceipts,
                Some(id),
                FailureKind::ApprovalsCommitmentMismatch,
                format!(
                    "integrity check failed at receipt id {}: stored_commitment={}, expected_commitment={}",
                    id,
                    hex::encode(receipt.approvals_commitment),
                    hex::encode(commitment)
                ),
            ));
        }
        let mut observe = || {
            redemptions
                .observe(&receipt, entry_hash, &approvals)
                .map_err(|e| {
                    fail(
                        FailedLedger::BreakGlassReceipts,
                        Some(id),
                        FailureKind::TokenRedemption,
                        format!("integrity check failed at receipt id {}: {}", id, e),
                    )
                })
        };
        // An unseal record's own rules (U1–U5) run before the per-receipt
        // quorum and attribution check, so a row that names trustees fails
        // as U5 (`token_redemption`) here exactly as in the envelope walks,
        // which carry no quorum check. U5 refuses any approvals or trustee
        // at all, so it is stricter than attribution and nothing is lost.
        // Granted, Denied and #1936's TokenRedeemed rows keep their order.
        let unsealed = matches!(receipt.outcome, BreakGlassOutcome::Unsealed { .. });
        if unsealed {
            observe()?;
        }
        verify_receipt_quorum(policy, &history, &receipt, &approvals).map_err(|e| {
            fail(
                FailedLedger::BreakGlassReceipts,
                Some(id),
                FailureKind::PolicyViolation,
                format!("{}", e),
            )
        })?;
        if !unsealed {
            observe()?;
        }

        on_receipt(id, entry_hash);

        expected_prev = entry_hash;
        count += 1;
    }

    // A burned nonce with no signed redemption row behind it: the unsigned
    // anti-replay table says a token was spent, the chain says it was not.
    redemptions.reconcile_consumed(conn).map_err(|e| {
        fail(
            FailedLedger::BreakGlassReceipts,
            None,
            FailureKind::TokenRedemption,
            format!("integrity check failed on token redemptions: {}", e),
        )
    })?;

    Ok(BreakGlassReceiptCounts {
        total: count,
        granted,
        denied,
        redeemed: redemptions.redeemed(),
        unsealed: redemptions.unsealed(),
        vetoed: redemptions.vetoed(),
    })
}

pub fn verify_export_receipts_with<F>(
    conn: &Connection,
    trusted_signers: &[VerifyingKey],
    mode: SignatureMode,
    pq_public_key: Option<&PqPublicKey>,
    mut on_receipt: F,
) -> Result<u64>
where
    F: FnMut(i64, [u8; 32]),
{
    verify_export_receipts_signed_with(
        conn,
        trusted_signers,
        mode,
        pq_public_key,
        |id, entry_hash, _signer| on_receipt(id, entry_hash),
    )
}

/// [`verify_export_receipts_with`], also handing the callback the one of
/// `trusted_signers` each receipt's Ed25519 signature verified under.
///
/// A receipt is signed by the device key current when it was written, so
/// after a `rotate_device_identity` the ledger mixes lineage keys. A caller
/// that must hold something else to *that receipt's* signer, and not to any
/// key of the lineage (a C2PA sidecar's device-CA binding, in
/// `export_verify`), needs to know which key it was. Verification is strict
/// and every lineage key is refused when weak, so a signature names one key.
pub fn verify_export_receipts_signed_with<F>(
    conn: &Connection,
    trusted_signers: &[VerifyingKey],
    mode: SignatureMode,
    pq_public_key: Option<&PqPublicKey>,
    mut on_receipt: F,
) -> Result<u64>
where
    F: FnMut(i64, [u8; 32], &VerifyingKey),
{
    let mut stmt = conn.prepare(
        "SELECT id, created_at, payload_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme FROM export_receipts ORDER BY id ASC",
    )?;

    let mut rows = stmt.query([])?;
    let mut expected_prev = [0u8; 32];
    let mut count = 0u64;
    let mut last_ok_signer = 0usize;

    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let _created_at: i64 = row.get(1)?;
        let payload: String = row.get(2)?;
        let prev_hash = blob32(row, 3)?;
        let entry_hash = blob32(row, 4)?;
        let signature: Vec<u8> = row.get(5)?;
        let pq_signature: Option<Vec<u8>> = row.get(6)?;
        let pq_scheme: Option<String> = row.get(7)?;
        let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;

        if prev_hash != expected_prev {
            return Err(fail(
                FailedLedger::ExportReceipts,
                Some(id),
                FailureKind::PrevHashMismatch,
                format!(
                    "integrity check failed at receipt id {}: prev_hash={}, expected_prev={}",
                    id,
                    hex::encode(prev_hash),
                    hex::encode(expected_prev)
                ),
            ));
        }

        let computed = hash_entry(&expected_prev, payload.as_bytes());
        if computed != entry_hash {
            return Err(fail(
                FailedLedger::ExportReceipts,
                Some(id),
                FailureKind::EntryHashMismatch,
                format!(
                    "integrity check failed at receipt id {}: computed_hash={}, stored_hash={}",
                    id,
                    hex::encode(computed),
                    hex::encode(entry_hash)
                ),
            ));
        }

        if verify_entry_signature_any(
            trusted_signers,
            &mut last_ok_signer,
            &entry_hash,
            &signature_set,
            mode,
            pq_public_key,
            DOMAIN_EXPORT_RECEIPT,
        )
        .is_err()
        {
            return Err(fail(
                FailedLedger::ExportReceipts,
                Some(id),
                FailureKind::SignatureMismatch,
                format!(
                    "integrity check failed at receipt id {}: signature mismatch (stored={})",
                    id,
                    hex::encode(signature_set.ed25519_signature)
                ),
            ));
        }

        on_receipt(id, entry_hash, &trusted_signers[last_ok_signer]);

        expected_prev = entry_hash;
        count += 1;
    }

    Ok(count)
}

/// Walk the clock-provenance ledger (`src/clock_provenance.rs`) from genesis:
/// every row's `prev_hash` links to the previous entry hash, its entry hash
/// re-derives from the stored `payload_json` literal (never re-serialized),
/// and its device signature verifies under one of `trusted_signers` in the
/// [`DOMAIN_CLOCK_PROVENANCE`] domain. A database without the table (one no
/// upgraded `Kernel::open` has touched) walks as zero rows. Failure details
/// name the row id and at most a 16-hex prefix of a hash: the report that
/// carries them is published retained over MQTT.
pub fn verify_clock_provenance_with<F>(
    conn: &Connection,
    trusted_signers: &[VerifyingKey],
    mode: SignatureMode,
    pq_public_key: Option<&PqPublicKey>,
    mut on_row: F,
) -> Result<u64>
where
    F: FnMut(i64, [u8; 32]),
{
    if !crate::clock_provenance::table_exists(conn)? {
        return Ok(0);
    }
    let mut stmt = conn.prepare(
        "SELECT id, payload_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme \
         FROM clock_provenance ORDER BY id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut expected_prev = [0u8; 32];
    let mut count = 0u64;
    let mut last_ok_signer = 0usize;
    let prefix = |h: &[u8; 32]| hex::encode(&h[..8]);

    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let payload: String = row.get(1)?;
        let prev_hash = blob32(row, 2)?;
        let entry_hash = blob32(row, 3)?;
        let signature: Vec<u8> = row.get(4)?;
        let pq_signature: Option<Vec<u8>> = row.get(5)?;
        let pq_scheme: Option<String> = row.get(6)?;
        let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;

        if prev_hash != expected_prev {
            return Err(fail(
                FailedLedger::ClockProvenance,
                Some(id),
                FailureKind::PrevHashMismatch,
                format!(
                    "integrity check failed at clock-provenance record id {id}: prev_hash={}…, \
                     expected_prev={}…",
                    prefix(&prev_hash),
                    prefix(&expected_prev)
                ),
            ));
        }
        let computed = hash_entry(&expected_prev, payload.as_bytes());
        if computed != entry_hash {
            return Err(fail(
                FailedLedger::ClockProvenance,
                Some(id),
                FailureKind::EntryHashMismatch,
                format!(
                    "integrity check failed at clock-provenance record id {id}: \
                     computed_hash={}…, stored_hash={}…",
                    prefix(&computed),
                    prefix(&entry_hash)
                ),
            ));
        }
        if verify_entry_signature_any(
            trusted_signers,
            &mut last_ok_signer,
            &entry_hash,
            &signature_set,
            mode,
            pq_public_key,
            DOMAIN_CLOCK_PROVENANCE,
        )
        .is_err()
        {
            return Err(fail(
                FailedLedger::ClockProvenance,
                Some(id),
                FailureKind::SignatureMismatch,
                format!(
                    "integrity check failed at clock-provenance record id {id}: signature \
                     mismatch under every device key in the lineage"
                ),
            ));
        }
        on_row(id, entry_hash);
        expected_prev = entry_hash;
        count += 1;
    }
    Ok(count)
}

/// Timeline/coverage audit over an already hash-valid chain.
///
/// Hash-chain verification proves interior integrity but cannot see *tail
/// truncation* (deleting the newest N rows leaves a valid chain) or clock
/// games. This pass cross-checks the record timeline and returns warnings
/// (never errors — the chain is still cryptographically valid):
///
/// 1. `created_at` regressions (softened when a ClockSkew failure record
///    exists in the same bucket — then the daemon witnessed the jump itself);
/// 2. checkpoint `created_at` regressions or far-future stamps;
/// 3. missing heartbeat buckets inside lifecycle segments where the daemon
///    was demonstrably running (skipped entirely on chains that predate
///    heartbeat records);
/// 4. a stale tail: last lifecycle record is `start` but the newest record is
///    older than two buckets — possible tail truncation, crash, or a daemon
///    stopped without a shutdown record.
///
/// Warning text carries coarse bucket starts only (safe for API/MQTT export).
pub fn audit_chain_timeline(conn: &Connection, now_bucket_start: u64) -> Result<Vec<String>> {
    const BUCKET_S: u64 = 600;
    let mut warnings = Vec::new();

    let mut stmt =
        conn.prepare("SELECT id, created_at, payload_json FROM sealed_events ORDER BY id ASC")?;
    let mut rows = stmt.query([])?;

    let mut prev_created_at: Option<(i64, i64)> = None; // (id, created_at)
    let mut clock_skew_buckets: Vec<i64> = Vec::new();
    let mut created_at_regressions: Vec<(i64, i64, i64)> = Vec::new(); // (id, created_at, prev)
    let mut heartbeat_buckets: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Lifecycle segments: (start_bucket, last_record_bucket, closed_cleanly)
    let mut segments: Vec<(u64, u64, bool)> = Vec::new();
    let mut last_record_bucket: Option<u64> = None;
    let mut last_lifecycle_is_start = false;

    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let created_at: i64 = row.get(1)?;
        let payload: String = row.get(2)?;

        if let Some((_, prev)) = prev_created_at {
            if created_at < prev {
                created_at_regressions.push((id, created_at, prev));
            }
        }
        prev_created_at = Some((id, created_at));

        let bucket = u64::try_from(created_at).unwrap_or(0);
        last_record_bucket = Some(bucket);
        if let Some((_, seg_last, closed)) = segments.last_mut() {
            if !*closed {
                *seg_last = bucket;
            }
        }

        // Unknown/corrupt payloads were already accepted by hash verification;
        // the timeline pass only inspects the records it can parse.
        match SealedLogRecord::deserialize_compat(&payload) {
            Ok(SealedLogRecord::Heartbeat(h)) => {
                heartbeat_buckets.insert(h.time_bucket.start_epoch_s);
            }
            Ok(SealedLogRecord::Lifecycle(l)) => match l.phase {
                crate::LifecyclePhase::Start => {
                    segments.push((bucket, bucket, false));
                    last_lifecycle_is_start = true;
                }
                crate::LifecyclePhase::ShutdownClean => {
                    if let Some((_, seg_last, closed)) = segments.last_mut() {
                        *seg_last = bucket;
                        *closed = true;
                    }
                    last_lifecycle_is_start = false;
                }
            },
            Ok(SealedLogRecord::Failure(f)) if f.failure_type == crate::FailureType::ClockSkew => {
                clock_skew_buckets.push(created_at);
            }
            _ => {}
        }
    }

    for (id, created_at, prev) in created_at_regressions {
        if clock_skew_buckets.contains(&created_at) || clock_skew_buckets.contains(&prev) {
            warnings.push(format!(
                "note: created_at regression at id {} (bucket {} after {}); a ClockSkew \
                 failure record covers this jump",
                id, created_at, prev
            ));
        } else {
            warnings.push(format!(
                "created_at regression at id {} (bucket {} after {}) with no ClockSkew \
                 record: possible clock tampering or row manipulation",
                id, created_at, prev
            ));
        }
    }

    // Checkpoint timestamp sanity (created_at here is wall seconds, not a bucket).
    let mut stmt = conn.prepare("SELECT id, created_at FROM checkpoints ORDER BY id ASC")?;
    let mut rows = stmt.query([])?;
    let mut prev_checkpoint_at: Option<i64> = None;
    let future_limit = now_bucket_start.saturating_add(2 * BUCKET_S) as i64;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let created_at: i64 = row.get(1)?;
        if let Some(prev) = prev_checkpoint_at {
            if created_at < prev {
                warnings.push(format!(
                    "checkpoint {} created_at regressed (possible back-dated checkpoint)",
                    id
                ));
            }
        }
        if created_at > future_limit {
            warnings.push(format!(
                "checkpoint {} created_at is in the future (possible forged checkpoint)",
                id
            ));
        }
        prev_checkpoint_at = Some(created_at);
    }

    // Heartbeat cadence inside lifecycle segments. Skip on chains that predate
    // heartbeats (no false alarms on old databases). Segment bounds come from
    // the unsigned created_at column, so a tampered row can stretch a span
    // across centuries: refuse an implausible span and count buckets instead of
    // collecting them, so a hostile database cannot turn boot verify into a
    // hang or an allocation blow-up.
    if !heartbeat_buckets.is_empty() {
        const MAX_SEGMENT_BUCKETS: u64 = 20 * 366 * 24 * 6; // twenty years of 10-min buckets
        for (seg_start, seg_end, _closed) in &segments {
            if seg_end < seg_start {
                continue;
            }
            let span = (seg_end - seg_start) / BUCKET_S + 1;
            if span > MAX_SEGMENT_BUCKETS {
                warnings.push(format!(
                    "lifecycle segment {}..{} spans an implausible {} bucket(s): \
                     possible tampered created_at",
                    seg_start, seg_end, span
                ));
                continue;
            }
            let mut missing: u64 = 0;
            let mut bucket = *seg_start;
            while bucket <= *seg_end {
                if !heartbeat_buckets.contains(&bucket) {
                    missing += 1;
                }
                bucket += BUCKET_S;
            }
            if missing > 0 {
                warnings.push(format!(
                    "no heartbeat for {} bucket(s) in {}..{} while the daemon was running: \
                     possible record deletion",
                    missing, seg_start, seg_end
                ));
            }
        }
    }

    // Stale tail: daemon claims to be running but the chain stopped growing.
    if last_lifecycle_is_start {
        if let Some(last_bucket) = last_record_bucket {
            if last_bucket + 2 * BUCKET_S < now_bucket_start {
                warnings.push(format!(
                    "chain tail is stale: last record bucket {} but now {} and no clean \
                     shutdown record — possible tail truncation, crash, or daemon stopped \
                     without shutdown",
                    last_bucket, now_bucket_start
                ));
            }
        }
    }

    Ok(warnings)
}

/// Coarse classification of a timeline-audit warning string, used to attach
/// plain-language hints in the CLIs and the offline viewer. Classification is
/// substring-based against the exact `format!` literals in
/// [`audit_chain_timeline`] (unit-tested below) so the warning text itself —
/// which flows out over API/MQTT — never has to change. A miss degrades to
/// [`WarningKind::Other`] (no hint), never a wrong verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningKind {
    /// created_at regression covered by a ClockSkew failure record.
    ClockSkewNoted,
    /// created_at regression with no covering ClockSkew record.
    CreatedAtRegression,
    /// Checkpoint created_at regressed or sits in the future.
    CheckpointAnomaly,
    /// Heartbeat buckets missing inside a running segment.
    MissingHeartbeats,
    /// Chain tail stale while the daemon claimed to be running.
    StaleTail,
    /// Timeline audit itself could not run.
    AuditUnavailable,
    /// An anchor row is malformed, or its stored token does not parse or does not cover the hash the row claims.
    AnchorAnomaly,
    /// A clock-provenance record names an anchor that is gone or whose token
    /// was replaced, or measured the device clock beyond one bucket from the
    /// TSA's time (`clock provenance orphan: …` / `clock offset: …`).
    ClockProvenance,
    Other,
}

pub fn classify_warning(warning: &str) -> WarningKind {
    if warning.starts_with("note: created_at regression") {
        WarningKind::ClockSkewNoted
    } else if warning.starts_with("created_at regression") {
        WarningKind::CreatedAtRegression
    } else if warning.starts_with("checkpoint") {
        WarningKind::CheckpointAnomaly
    } else if warning.starts_with("no heartbeat") {
        WarningKind::MissingHeartbeats
    } else if warning.starts_with("chain tail is stale") {
        WarningKind::StaleTail
    } else if warning.starts_with("timeline audit could not run") {
        WarningKind::AuditUnavailable
    } else if warning.starts_with("anchor #") || warning.starts_with("ots anchor #") {
        WarningKind::AnchorAnomaly
    } else if warning.starts_with("clock provenance ") || warning.starts_with("clock offset:") {
        WarningKind::ClockProvenance
    } else {
        WarningKind::Other
    }
}

/// What a redemption or veto row must restate about the grant it names.
#[derive(Debug, Clone)]
struct GrantFacts {
    vault_envelope_id: String,
    ruleset_hash: [u8; 32],
    request_hash: [u8; 32],
    policy_commitment: [u8; 32],
    /// The bucket the grant's token redeems in
    /// (`BreakGlassReceipt::redemption_bucket`): the grant's own bucket, or
    /// the bucket at its not-before under a custody-epoch cooling-off.
    redemption_bucket: crate::TimeBucket,
}

/// The token-redemption bookkeeping of one receipt-chain walk, shared by
/// `verify_break_glass_receipts_with`, the evidence-envelope walk and the
/// `break_glass receipts` CLI so no walk can pass a chain another fails.
///
/// Feed it every receipt in chain order (`observe`); it fails the walk when
/// a `TokenRedeemed` row redeems a nonce the chain already redeemed, names
/// a receipt hash that is not an earlier `Granted` receipt (or redeems one
/// grant twice — a grant mints one token), restates the grant's envelope,
/// ruleset, request hash or bucket wrongly, or carries approvals or named
/// trustees (consent was given once, on the grant). After the walk,
/// `reconcile_consumed` fails when the unsigned anti-replay table burns a
/// nonce the chain never redeemed: a token the ledger shows was spent with
/// no signed row behind it.
///
/// Honest scope note: a redemption row at the chain TAIL can be dropped
/// together with its burn row without breaking any hash in the middle. The
/// walk cannot see that; the anchored receipt head
/// (`tsa::AnchorSubject::BreakGlassReceiptHead`) can.
#[derive(Debug, Default)]
pub struct RedemptionLedger {
    grants: std::collections::HashMap<[u8; 32], GrantFacts>,
    redeemed_nonces: std::collections::HashSet<[u8; 32]>,
    redeemed_grants: std::collections::HashSet<[u8; 32]>,
    /// Redemption rows by their chain hash, so an `Unsealed` row can be
    /// checked against the redemption it completes (U1–U5).
    redemptions: std::collections::HashMap<[u8; 32], RedemptionFacts>,
    unsealed_redemptions: std::collections::HashSet<[u8; 32]>,
    /// Grants a trustee vetoed (custody epoch), by chain hash (V1–V6).
    vetoed_grants: std::collections::HashSet<[u8; 32]>,
}

/// What an `Unsealed` row must restate from the redemption it completes.
#[derive(Debug, Clone)]
struct RedemptionFacts {
    vault_envelope_id: String,
    ruleset_hash: [u8; 32],
    request_hash: [u8; 32],
    time_bucket: crate::TimeBucket,
}

impl RedemptionLedger {
    /// Record one receipt, in chain order, with its chain hash and the
    /// approvals stored beside it.
    pub fn observe(
        &mut self,
        receipt: &BreakGlassReceipt,
        entry_hash: [u8; 32],
        approvals: &[Approval],
    ) -> Result<()> {
        match &receipt.outcome {
            BreakGlassOutcome::Granted => {
                self.grants.insert(
                    entry_hash,
                    GrantFacts {
                        vault_envelope_id: receipt.vault_envelope_id.clone(),
                        ruleset_hash: receipt.ruleset_hash,
                        request_hash: receipt.request_hash,
                        policy_commitment: receipt.policy_commitment,
                        redemption_bucket: receipt.redemption_bucket(),
                    },
                );
                Ok(())
            }
            BreakGlassOutcome::Denied { .. } => Ok(()),
            BreakGlassOutcome::TokenRedeemed {
                nonce,
                receipt_entry_hash,
            } => {
                if *nonce == [0u8; 32] {
                    return Err(anyhow!("redemption row carries a zero nonce"));
                }
                if !self.redeemed_nonces.insert(*nonce) {
                    return Err(anyhow!(
                        "token nonce {} is redeemed twice — a single-use token was spent again",
                        hex::encode(nonce)
                    ));
                }
                let Some(grant) = self.grants.get(receipt_entry_hash) else {
                    return Err(anyhow!(
                        "redemption names receipt {} but no earlier Granted receipt has that hash",
                        hex::encode(receipt_entry_hash)
                    ));
                };
                if !self.redeemed_grants.insert(*receipt_entry_hash) {
                    return Err(anyhow!(
                        "Granted receipt {} is redeemed twice — a grant mints exactly one token",
                        hex::encode(receipt_entry_hash)
                    ));
                }
                if grant.vault_envelope_id != receipt.vault_envelope_id
                    || grant.ruleset_hash != receipt.ruleset_hash
                    || grant.request_hash != receipt.request_hash
                {
                    return Err(anyhow!(
                        "redemption row does not restate the envelope, ruleset and request hash \
                         of the Granted receipt it redeems"
                    ));
                }
                if grant.redemption_bucket != receipt.time_bucket {
                    return Err(anyhow!(
                        "redemption row is stamped outside the bucket its grant was issued in \
                         (a token is only redeemable inside that bucket)"
                    ));
                }
                // V6: the gate refuses a vetoed grant's token for good.
                if self.vetoed_grants.contains(receipt_entry_hash) {
                    return Err(anyhow!(
                        "Granted receipt {} is redeemed after a trustee vetoed it — the unseal \
                         gate refuses a vetoed grant's token",
                        hex::encode(receipt_entry_hash)
                    ));
                }
                if !approvals.is_empty() || !receipt.trustees_used.is_empty() {
                    return Err(anyhow!(
                        "redemption row carries approvals or names trustees — consent is \
                         recorded once, on the grant"
                    ));
                }
                self.redemptions.insert(
                    entry_hash,
                    RedemptionFacts {
                        vault_envelope_id: receipt.vault_envelope_id.clone(),
                        ruleset_hash: receipt.ruleset_hash,
                        request_hash: receipt.request_hash,
                        time_bucket: receipt.time_bucket,
                    },
                );
                Ok(())
            }
            BreakGlassOutcome::Unsealed {
                redemption_entry_hash,
                ..
            } => {
                // U1: names an earlier redemption row.
                let Some(redemption) = self.redemptions.get(redemption_entry_hash) else {
                    return Err(anyhow!(
                        "unseal record names receipt {} but no earlier redemption row has that hash",
                        hex::encode(redemption_entry_hash)
                    ));
                };
                // U2: at most one unseal record per redemption.
                if !self.unsealed_redemptions.insert(*redemption_entry_hash) {
                    return Err(anyhow!(
                        "redemption {} is recorded as unsealed twice — a token releases one cleartext",
                        hex::encode(redemption_entry_hash)
                    ));
                }
                // U3: an export:events token is receipted in the export chain.
                if redemption.vault_envelope_id == crate::EXPORT_EVENTS_ENVELOPE_ID {
                    return Err(anyhow!(
                        "unseal record names the redemption of an export:events token"
                    ));
                }
                // U4: restates its redemption.
                if redemption.vault_envelope_id != receipt.vault_envelope_id
                    || redemption.ruleset_hash != receipt.ruleset_hash
                    || redemption.request_hash != receipt.request_hash
                {
                    return Err(anyhow!(
                        "unseal record does not restate the envelope, ruleset and request hash \
                         of the redemption it records"
                    ));
                }
                if redemption.time_bucket != receipt.time_bucket {
                    return Err(anyhow!(
                        "unseal record is stamped outside its redemption's bucket"
                    ));
                }
                // U5: carries no approvals.
                if !approvals.is_empty() || !receipt.trustees_used.is_empty() {
                    return Err(anyhow!("unseal record carries approvals or names trustees"));
                }
                Ok(())
            }
            BreakGlassOutcome::Vetoed {
                receipt_entry_hash,
                after_redemption,
                ..
            } => {
                // V1: names an earlier Granted receipt.
                let Some(grant) = self.grants.get(receipt_entry_hash) else {
                    return Err(anyhow!(
                        "veto names receipt {} but no earlier Granted receipt has that hash",
                        hex::encode(receipt_entry_hash)
                    ));
                };
                // V2: one veto per grant (one suffices; the kernel refuses a second).
                if !self.vetoed_grants.insert(*receipt_entry_hash) {
                    return Err(anyhow!(
                        "Granted receipt {} is vetoed twice — the kernel records one veto per grant",
                        hex::encode(receipt_entry_hash)
                    ));
                }
                // V3: restates its grant.
                if grant.vault_envelope_id != receipt.vault_envelope_id
                    || grant.ruleset_hash != receipt.ruleset_hash
                    || grant.request_hash != receipt.request_hash
                    || grant.policy_commitment != receipt.policy_commitment
                {
                    return Err(anyhow!(
                        "veto row does not restate the envelope, ruleset, request hash and policy \
                         commitment of the Granted receipt it names"
                    ));
                }
                // V4: carries no approvals and credits nobody with consent.
                if !approvals.is_empty() || !receipt.trustees_used.is_empty() {
                    return Err(anyhow!(
                        "veto row carries approvals or names trustees as approving"
                    ));
                }
                // V5: says truthfully whether the token was already spent.
                let redeemed = self.redeemed_grants.contains(receipt_entry_hash);
                if *after_redemption != redeemed {
                    return Err(anyhow!(
                        "veto row says after_redemption={} but the chain {} a redemption of its \
                         grant before it",
                        after_redemption,
                        if redeemed { "holds" } else { "holds no" }
                    ));
                }
                Ok(())
            }
        }
    }

    /// How many `Vetoed` rows were observed.
    pub fn vetoed(&self) -> u64 {
        self.vetoed_grants.len() as u64
    }

    /// How many redemption rows were observed.
    pub fn redeemed(&self) -> u64 {
        self.redeemed_nonces.len() as u64
    }

    /// How many `Unsealed` rows were observed.
    pub fn unsealed(&self) -> u64 {
        self.unsealed_redemptions.len() as u64
    }

    /// The envelope a `Granted` receipt (by chain hash) was issued for.
    pub(crate) fn grant_envelope(&self, grant: &[u8; 32]) -> Option<&str> {
        self.grants
            .get(grant)
            .map(|facts| facts.vault_envelope_id.as_str())
    }

    /// Whether the chain holds a redemption row for this `Granted` receipt.
    pub(crate) fn grant_redeemed(&self, grant: &[u8; 32]) -> bool {
        self.redeemed_grants.contains(grant)
    }

    /// After the walk: the unsigned `consumed_break_glass_tokens` table and
    /// the signed chain must tell the same story. Every burned nonce needs a
    /// signed redemption row (a token the ledger shows was spent with no row
    /// behind it), and every redemption row needs its burn row (the two land
    /// in one transaction, so a redeemed nonce missing from the table was
    /// deleted — the replay set-up this row exists to defeat). A database
    /// with no redemption rows and no table (never unsealed) passes.
    pub fn reconcile_consumed(&self, conn: &Connection) -> Result<()> {
        let table_exists: bool = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'consumed_break_glass_tokens'",
            [],
            |row| row.get::<_, i64>(0).map(|n| n > 0),
        )?;
        let mut burned = std::collections::HashSet::new();
        if table_exists {
            let mut stmt = conn.prepare(
                "SELECT token_nonce FROM consumed_break_glass_tokens ORDER BY consumed_at ASC, rowid ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let nonce: Vec<u8> = row.get(0)?;
                let nonce = crate::blob32(nonce, "consumed_break_glass_tokens.token_nonce")?;
                if !self.redeemed_nonces.contains(&nonce) {
                    return Err(anyhow!(
                        "token nonce {} is burned in the anti-replay table but the receipt chain \
                         holds no signed redemption row for it — the token was spent by a build \
                         that wrote no redemption rows, or the row was removed from the chain tail",
                        hex::encode(nonce)
                    ));
                }
                burned.insert(nonce);
            }
        }
        for nonce in &self.redeemed_nonces {
            if !burned.contains(nonce) {
                return Err(anyhow!(
                    "token nonce {} has a signed redemption row but no burn row in the \
                     anti-replay table — the two are written together, so the burn row was \
                     deleted (a replay set-up; the signed row is why it did not work)",
                    hex::encode(nonce)
                ));
            }
        }
        Ok(())
    }
}

/// Pure cross-ledger rule (R0–R6) shared by `run_full_verify`, the
/// evidence-envelope walk, `handoff::verify_sidecar` and (mirrored)
/// `viewer/verify_core.js`. `ledger` is a completed walk of the break-glass
/// chain; `exports` are `(row id or envelope index, payload_json)` in chain
/// order. Payloads parse tolerantly (`serde_json::Value`): a receipt without
/// `authorizing_receipt` is a legacy or non-quorum receipt and is skipped.
/// Returns how many receipts name their authorizing grant; on a failure,
/// the offending row and the rule's exact text.
pub fn check_export_authorizations<'a>(
    ledger: &RedemptionLedger,
    exports: impl IntoIterator<Item = (i64, &'a str)>,
) -> std::result::Result<u64, (i64, String)> {
    let mut seen: std::collections::HashMap<[u8; 32], i64> = std::collections::HashMap::new();
    let mut authorized = 0u64;
    for (id, payload) in exports {
        let value: serde_json::Value = match serde_json::from_str(payload) {
            Ok(value) => value,
            // The export walk already parsed (and hashed) every payload;
            // an unparseable one is not this rule's to report.
            Err(_) => continue,
        };
        let Some(grant) = export_authorization_shape(&value).map_err(|why| (id, why))? else {
            continue;
        };
        // R2: names a Granted receipt.
        let Some(envelope) = ledger.grant_envelope(&grant) else {
            return Err((
                id,
                format!(
                    "export receipt names authorizing receipt {} but no Granted break-glass \
                     receipt has that hash",
                    hex::encode(grant)
                ),
            ));
        };
        // R3: the grant is for export:events.
        if envelope != crate::EXPORT_EVENTS_ENVELOPE_ID {
            return Err((
                id,
                format!(
                    "export receipt's authorizing grant {} is for envelope '{}', not export:events",
                    hex::encode(grant),
                    crate::break_glass::display_safe(envelope)
                ),
            ));
        }
        // R4: the grant's token was spent.
        if !ledger.grant_redeemed(&grant) {
            return Err((
                id,
                format!(
                    "export receipt's authorizing grant {} has no redemption row — its token was \
                     never spent",
                    hex::encode(grant)
                ),
            ));
        }
        // R5: one export per grant.
        if let Some(first) = seen.insert(grant, id) {
            return Err((
                id,
                format!(
                    "export receipts {} and {} both name authorizing grant {} — a grant \
                     authorizes one export",
                    first,
                    id,
                    hex::encode(grant)
                ),
            ));
        }
        authorized += 1;
    }
    Ok(authorized)
}

/// The structural export-authorization rules (R0, R1, R6) over one receipt
/// payload, shared with `verify_export_bundle`. `Ok(None)` when the receipt
/// names no authorizing receipt; `Ok(Some(grant))` when its shape holds.
pub(crate) fn export_authorization_shape(
    value: &serde_json::Value,
) -> std::result::Result<Option<[u8; 32]>, String> {
    let Some(raw) = value.get("authorizing_receipt").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    // R0: a 32-byte array.
    let grant = bytes32_from_json(raw)
        .ok_or_else(|| "export receipt's authorizing_receipt is not a 32-byte array".to_string())?;
    // R1: only a break-glass export names a grant.
    match value.get("auth_mode") {
        Some(serde_json::Value::String(mode)) if mode == "break_glass" => {}
        other => {
            // A forged mode reaches log_verify / envelope_verify output, so
            // it goes through display_safe (verify_core.js applies the same
            // displaySafe). A non-string mode is named by kind, not echoed:
            // serde and JSON.stringify render numbers differently, and both
            // verifiers must print the same string.
            let mode = match other {
                None | Some(serde_json::Value::Null) => "absent".to_string(),
                Some(serde_json::Value::String(mode)) => crate::break_glass::display_safe(mode),
                Some(_) => "a non-string value".to_string(),
            };
            return Err(format!(
                "export receipt names an authorizing receipt but its auth_mode is {}, not \
                 break_glass",
                mode
            ));
        }
    }
    // R6: a quorum export's operator is its grant's, never restated.
    if value
        .get("context")
        .and_then(|c| c.get("operator"))
        .is_some_and(|op| !op.is_null())
    {
        return Err(
            "export receipt carries an operator context beside its authorizing receipt \
                    (a quorum export's operator is its grant's)"
                .to_string(),
        );
    }
    Ok(Some(grant))
}

fn bytes32_from_json(value: &serde_json::Value) -> Option<[u8; 32]> {
    let arr = value.as_array()?;
    if arr.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    for (slot, v) in out.iter_mut().zip(arr) {
        *slot = u8::try_from(v.as_u64()?).ok()?;
    }
    Some(out)
}

/// Re-walk the break-glass chain's payloads into a [`RedemptionLedger`],
/// then apply [`check_export_authorizations`] to every export receipt.
/// Runs after both chains verified (it checks no hash or signature).
pub fn verify_export_authorizations(conn: &Connection) -> Result<u64> {
    let mut ledger = RedemptionLedger::default();
    {
        let mut stmt = conn.prepare(
            "SELECT id, payload_json, approvals_json, entry_hash FROM break_glass_receipts ORDER BY id ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let payload: String = row.get(1)?;
            let approvals_json: String = row.get(2)?;
            let receipt: BreakGlassReceipt = serde_json::from_str(&payload)?;
            let approvals: Vec<Approval> = serde_json::from_str(&approvals_json)?;
            let entry_hash = blob32(row, 3)?;
            ledger
                .observe(&receipt, entry_hash, &approvals)
                .map_err(|e| {
                    fail(
                        FailedLedger::BreakGlassReceipts,
                        Some(id),
                        FailureKind::TokenRedemption,
                        format!("integrity check failed at receipt id {}: {}", id, e),
                    )
                })?;
        }
    }
    let mut stmt = conn.prepare("SELECT id, payload_json FROM export_receipts ORDER BY id ASC")?;
    let exports: Vec<(i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    check_export_authorizations(&ledger, exports.iter().map(|(id, p)| (*id, p.as_str()))).map_err(
        |(id, why)| {
            fail(
                FailedLedger::ExportReceipts,
                Some(id),
                FailureKind::ExportAuthorization,
                format!(
                    "integrity check failed at export receipt id {}: {}",
                    id, why
                ),
            )
        },
    )
}

/// Re-derive a break-glass receipt's quorum against the policy that was
/// actually in force when it was authorized (Invariant V). Never trusts the
/// receipt's recorded `outcome`: a device-key holder can forge a `Granted`
/// receipt, but cannot manufacture the trustee signatures the quorum requires.
///
/// A receipt records the `policy_commitment` of its authorizing policy era.
/// Earlier this check simply *skipped* re-derivation whenever that commitment
/// was not the current policy's — which let a forged receipt carrying an
/// arbitrary non-current `policy_commitment` slip through the audit entirely.
/// It now RESOLVES the era against the signed, hash-chained policy-change
/// history (`load_authenticated_policy_eras`) and re-derives against that
/// historical policy's own roster and threshold. A commitment that matches no
/// real era (with history present) is a forgery and fails. On a legacy
/// database with no history the pre-history lenient behavior is preserved
/// (the era cannot be proven either way), so old deployments do not
/// false-alarm.
///
/// An approval that does not count is **skipped**, never an error, on every
/// outcome: one over another request hash, one from a trustee outside the
/// era's roster, and one whose signature does not verify. The approvals are
/// bound by `approvals_commitment` inside the device-signed payload (the
/// caller checks that commitment before this runs), so only the writer could
/// have placed a non-counting approval on the row, and such an approval can
/// neither raise the count nor be named: the count takes only approvals that
/// verify, and [`crate::break_glass::verify_trustee_attribution`] credits only
/// those. The checks that matter are unchanged — at least `n` distinct valid
/// approvals for `Granted`, and exact attribution. Failing the row instead let
/// one stale file handed to `authorize` (which never counted it) poison an
/// honest receipt for good. An unusable public key in the policy stays an
/// error: that is a policy defect, not an approval defect.
pub(crate) fn verify_receipt_quorum(
    current_policy: &QuorumPolicy,
    history: &[QuorumPolicy],
    receipt: &BreakGlassReceipt,
    approvals: &[Approval],
) -> Result<()> {
    // §3.6 context binding: a receipt that records its request's purpose and
    // operator context must re-derive the exact request hash the trustee
    // approvals signed — otherwise the recorded "who asked and why" is not
    // what was consented to. Independent of policy-era resolution (needs no
    // policy), so it runs even for legacy-era receipts; receipts that
    // recorded nothing (pre-§3.6 rows) have nothing to bind and pass.
    receipt
        .verify_context_binding()
        .map_err(|e| anyhow!("receipt context binding failed: {}", e))?;

    let Some(policy) = resolve_receipt_policy(current_policy, history, receipt)? else {
        // Legacy, unresolvable era: keep the pre-history behavior (do not
        // re-derive). The chain hash and device signature the caller already
        // verified remain the tamper evidence for the receipt's bytes.
        return Ok(());
    };

    // A non-counting approval is skipped (see the doc comment): it can
    // neither raise the count nor be named.
    let mut distinct_keys = std::collections::HashSet::new();
    for approval in approvals {
        if approval.request_hash != receipt.request_hash {
            continue;
        }
        let Some(trustee) = policy
            .trustees
            .iter()
            .find(|t| t.id.0 == approval.trustee.0)
        else {
            continue;
        };
        // An unusable key in the policy is a policy defect, not an approval
        // defect: it stays an error. The signature check itself is
        // domain-separated (verify_approval rejects a bare-hash or
        // cross-context signature), matching how authorize signs.
        crate::crypto::signatures::verifying_key_strict(&trustee.public_key)
            .map_err(|_| anyhow!("invalid public key for trustee {}", trustee.id.0))?;
        if !verify_approval(
            &trustee.public_key,
            &approval.request_hash,
            &approval.signature,
        ) {
            continue;
        }
        distinct_keys.insert(trustee.public_key);
    }
    // A Granted receipt MUST carry at least `policy.n` distinct valid trustee
    // approvals. A device-key holder who forges `Granted` over an empty or
    // under-quorum approval set is rejected here — the recorded outcome is not,
    // by itself, evidence that the quorum was met.
    if matches!(receipt.outcome, BreakGlassOutcome::Granted)
        && distinct_keys.len() < policy.n as usize
    {
        return Err(anyhow!(
            "break-glass receipt claims Granted but only {} of the required {} distinct trustee approvals are valid",
            distinct_keys.len(),
            policy.n
        ));
    }
    // Custody epoch: a grant under a policy with a cooling-off carries the
    // schedule its terms imply (the exact not-before, or the emergency
    // threshold met) and the full roster to notify; a grant under one without
    // carries none.
    crate::break_glass::verify_custody_terms(policy, receipt, distinct_keys.len())?;
    // V7: a veto is signed by a trustee of the grant's policy era, under the
    // veto domain, over the grant's entry hash — Ed25519 against that
    // trustee's pinned key.
    if let Some((grant, trustee, signature, _)) = receipt.veto_record() {
        let Some(entry) = policy.trustee(trustee) else {
            return Err(anyhow!(
                "veto is signed as '{}', who is not a trustee of the grant's policy era",
                trustee.0
            ));
        };
        if !crate::break_glass::verify_veto(&entry.public_key, &grant, signature) {
            return Err(anyhow!(
                "veto signature from trustee '{}' does not verify against their key over the \
                 grant's entry hash",
                trustee.0
            ));
        }
    }
    // §3.6 truthful attribution: the trustees the receipt NAMES must be the
    // trustees whose approvals verify — a valid quorum from Alice must not
    // render as "Bob signed".
    crate::break_glass::verify_trustee_attribution(policy, receipt, approvals)?;
    Ok(())
}

fn blob32(row: &Row<'_>, idx: usize) -> Result<[u8; 32]> {
    let bytes: Vec<u8> = row.get(idx)?;
    if bytes.len() != 32 {
        return Err(anyhow!("expected 32-byte blob at col {}", idx));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::signatures::SignatureKeys;
    use crate::sign_entry;
    use ed25519_dalek::SigningKey;

    #[test]
    fn classify_warning_matches_audit_literals() {
        // These mirror the exact `format!` literals in `audit_chain_timeline`
        // (and the runner's audit-unavailable wrapper). If a literal changes,
        // this test fails before the hint mapping silently goes dead.
        assert_eq!(
            classify_warning(
                "note: created_at regression at id 4 (bucket 100 after 200); a ClockSkew \
                 failure record covers this jump"
            ),
            WarningKind::ClockSkewNoted
        );
        assert_eq!(
            classify_warning(
                "created_at regression at id 4 (bucket 100 after 200) with no ClockSkew \
                 record: possible clock tampering or row manipulation"
            ),
            WarningKind::CreatedAtRegression
        );
        assert_eq!(
            classify_warning("checkpoint 2 created_at regressed (possible back-dated checkpoint)"),
            WarningKind::CheckpointAnomaly
        );
        assert_eq!(
            classify_warning(
                "checkpoint 2 created_at is in the future (possible forged checkpoint)"
            ),
            WarningKind::CheckpointAnomaly
        );
        assert_eq!(
            classify_warning(
                "no heartbeat for 3 bucket(s) in 600..2400 while the daemon was running: \
                 possible record deletion"
            ),
            WarningKind::MissingHeartbeats
        );
        assert_eq!(
            classify_warning(
                "chain tail is stale: last record bucket 600 but now 3000 and no clean \
                 shutdown record — possible tail truncation, crash, or daemon stopped \
                 without shutdown"
            ),
            WarningKind::StaleTail
        );
        assert_eq!(
            classify_warning("timeline audit could not run: boom"),
            WarningKind::AuditUnavailable
        );
        assert_eq!(
            classify_warning(
                "anchor #3: row is malformed (subject_hash is not a BLOB); run log_anchor verify"
            ),
            WarningKind::AnchorAnomaly
        );
        assert_eq!(
            classify_warning(
                "anchor #4: stored token does not parse as an RFC 3161 token; run log_anchor verify"
            ),
            WarningKind::AnchorAnomaly
        );
        assert_eq!(classify_warning("something else"), WarningKind::Other);
    }

    #[test]
    fn verify_checkpoint_signature_accepts_genesis() -> Result<()> {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let checkpoint = CheckpointInfo {
            chain_head_hash: None,
            signatures: None,
            cutoff_event_id: None,
            signer_public_key: None,
        };

        verify_checkpoint_signature(&verifying_key, &checkpoint, SignatureMode::Compat, None)?;
        Ok(())
    }

    #[test]
    fn verify_checkpoint_signature_accepts_valid_signature() -> Result<()> {
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let head = [1u8; 32];
        let signature = sign_entry(&SignatureKeys::new(&signing_key), &head, DOMAIN_CHECKPOINT)?;
        let checkpoint = CheckpointInfo {
            chain_head_hash: Some(head),
            signatures: Some(signature),
            cutoff_event_id: Some(42),
            signer_public_key: None,
        };

        verify_checkpoint_signature(&verifying_key, &checkpoint, SignatureMode::Compat, None)?;
        Ok(())
    }

    #[test]
    fn verify_checkpoint_signature_binds_the_cutoff() -> Result<()> {
        let signing_key = SigningKey::from_bytes(&[13u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let keys = SignatureKeys::new(&signing_key);
        let head = [3u8; 32];

        // Signed the current way: the cutoff is part of the message.
        let bound = sign_entry(
            &keys,
            &crate::log::checkpoint_message(&head, 42),
            DOMAIN_CHECKPOINT,
        )?;
        let checkpoint = CheckpointInfo {
            chain_head_hash: Some(head),
            signatures: Some(bound),
            cutoff_event_id: Some(42),
            signer_public_key: None,
        };
        assert_eq!(
            verify_checkpoint_signature(&verifying_key, &checkpoint, SignatureMode::Compat, None)?,
            CheckpointBinding::CutoffSigned
        );

        // Inflating the cutoff of a bound checkpoint breaks its signature.
        let inflated = CheckpointInfo {
            chain_head_hash: Some(head),
            signatures: Some(sign_entry(
                &keys,
                &crate::log::checkpoint_message(&head, 42),
                DOMAIN_CHECKPOINT,
            )?),
            cutoff_event_id: Some(4200),
            signer_public_key: None,
        };
        assert!(verify_checkpoint_signature(
            &verifying_key,
            &inflated,
            SignatureMode::Compat,
            None
        )
        .is_err());

        // A checkpoint from before cutoffs were bound signed the bare head: it
        // still verifies, and the verifier says which form held.
        let legacy = CheckpointInfo {
            chain_head_hash: Some(head),
            signatures: Some(sign_entry(&keys, &head, DOMAIN_CHECKPOINT)?),
            cutoff_event_id: Some(42),
            signer_public_key: None,
        };
        assert_eq!(
            verify_checkpoint_signature(&verifying_key, &legacy, SignatureMode::Compat, None)?,
            CheckpointBinding::HeadOnly
        );
        Ok(())
    }

    #[test]
    fn verify_checkpoint_signature_rejects_invalid_signature() -> Result<()> {
        let signing_key = SigningKey::from_bytes(&[11u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let head = [2u8; 32];
        let mut signature =
            sign_entry(&SignatureKeys::new(&signing_key), &head, DOMAIN_CHECKPOINT)?;
        signature.ed25519_signature[0] ^= 0xff;
        let checkpoint = CheckpointInfo {
            chain_head_hash: Some(head),
            signatures: Some(signature),
            cutoff_event_id: Some(7),
            signer_public_key: None,
        };

        let result =
            verify_checkpoint_signature(&verifying_key, &checkpoint, SignatureMode::Compat, None);
        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn verify_checkpoint_signature_rejects_partial_checkpoint() -> Result<()> {
        let signing_key = SigningKey::from_bytes(&[13u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let checkpoint = CheckpointInfo {
            chain_head_hash: Some([3u8; 32]),
            signatures: None,
            cutoff_event_id: Some(1),
            signer_public_key: None,
        };

        let result =
            verify_checkpoint_signature(&verifying_key, &checkpoint, SignatureMode::Compat, None);
        assert!(result.is_err());
        Ok(())
    }

    // ─── Token redemptions: one signed row per spent nonce, joined to its
    // grant by hash; the walk fails on a replay, a stray row, or a burn the
    // chain does not explain. ───────────────────────────────────────────────

    /// A kernel with a 1-of-1 quorum and one Granted, signed token.
    fn kernel_with_granted_token() -> Result<(
        crate::Kernel,
        QuorumPolicy,
        crate::BreakGlassToken,
        [u8; 32],
    )> {
        use crate::break_glass::{TrusteeEntry, TrusteeId, UnlockRequest};
        use crate::{BreakGlass, Kernel, KernelConfig, TimeBucket, ZonePolicy};

        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: std::time::Duration::from_secs(60),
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
        let bucket = TimeBucket::now(600)?;
        let request = UnlockRequest::new("vault:1", cfg.ruleset_hash, "incident", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
        let (result, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        let mut token = result.expect("1-of-1 quorum grants");
        let granted_hash = kernel.log_break_glass_receipt(&receipt, &[approval])?;
        kernel.sign_break_glass_token(&mut token, granted_hash)?;
        Ok((kernel, policy, token, granted_hash))
    }

    fn walk(kernel: &crate::Kernel, policy: &QuorumPolicy) -> Result<BreakGlassReceiptCounts> {
        verify_break_glass_receipts_with(
            &kernel.conn,
            &[kernel.device_verifying_key()],
            Some(policy),
            SignatureMode::Compat,
            None,
            |_, _| {},
        )
    }

    fn redemption_failure(err: &anyhow::Error) -> String {
        let failure = err
            .downcast_ref::<VerifyFailure>()
            .expect("a typed verification failure");
        assert_eq!(failure.ledger, FailedLedger::BreakGlassReceipts);
        assert_eq!(failure.kind, FailureKind::TokenRedemption);
        failure.detail.clone()
    }

    fn granted_receipt(kernel: &crate::Kernel, hash: [u8; 32]) -> Result<BreakGlassReceipt> {
        let payload: String = kernel.conn.query_row(
            "SELECT payload_json FROM break_glass_receipts WHERE entry_hash = ?1",
            rusqlite::params![hash.to_vec()],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&payload)?)
    }

    #[test]
    fn one_redemption_per_grant_walks_green_and_is_counted() -> Result<()> {
        let (mut kernel, policy, token, _) = kernel_with_granted_token()?;
        let counts = walk(&kernel, &policy)?;
        assert_eq!((counts.granted, counts.redeemed), (1, 0));
        kernel.redeem_token_durably(&token)?;
        let counts = walk(&kernel, &policy)?;
        assert_eq!((counts.total, counts.granted, counts.redeemed), (2, 1, 1));
        Ok(())
    }

    #[test]
    fn two_redemptions_of_one_nonce_fail_the_walk() -> Result<()> {
        let (mut kernel, policy, token, granted_hash) = kernel_with_granted_token()?;
        kernel.redeem_token_durably(&token)?;
        // A device-key holder forges a second redemption row for the same
        // nonce (the gate refuses it; the walk must too).
        let granted = granted_receipt(&kernel, granted_hash)?;
        let again = BreakGlassReceipt::redemption_of(&granted, granted_hash, &token)?;
        kernel.append_break_glass_receipt(&again, &[])?;
        let err = walk(&kernel, &policy).unwrap_err();
        let detail = redemption_failure(&err);
        assert!(detail.contains("redeemed twice"), "{detail}");
        Ok(())
    }

    #[test]
    fn a_grant_redeemed_by_two_nonces_fails_the_walk() -> Result<()> {
        let (mut kernel, policy, token, granted_hash) = kernel_with_granted_token()?;
        kernel.redeem_token_durably(&token)?;
        // Same grant, a different nonce: a grant mints exactly one token.
        let other_nonce = rand::random::<[u8; 32]>();
        let mut other = crate::BreakGlassToken::test_token_with(
            other_nonce,
            token.expires_bucket(),
            "vault:1",
            token.ruleset_hash(),
        );
        other.attach_receipt_signature(granted_hash, &kernel.device_key)?;
        let granted = granted_receipt(&kernel, granted_hash)?;
        let row = BreakGlassReceipt::redemption_of(&granted, granted_hash, &other)?;
        kernel.append_break_glass_receipt(&row, &[])?;
        kernel.conn.execute(
            "INSERT INTO consumed_break_glass_tokens(token_nonce, consumed_at) VALUES (?1, 1)",
            rusqlite::params![other_nonce.to_vec()],
        )?;
        let err = walk(&kernel, &policy).unwrap_err();
        let detail = redemption_failure(&err);
        assert!(detail.contains("exactly one token"), "{detail}");
        Ok(())
    }

    #[test]
    fn redemption_naming_no_grant_fails_the_walk() -> Result<()> {
        let (mut kernel, policy, token, granted_hash) = kernel_with_granted_token()?;
        let granted = granted_receipt(&kernel, granted_hash)?;
        // Build an honest-shaped row, then point it at a hash the chain
        // never held.
        let mut row = BreakGlassReceipt::redemption_of(&granted, granted_hash, &token)?;
        row.outcome = BreakGlassOutcome::TokenRedeemed {
            nonce: token.token_nonce(),
            receipt_entry_hash: [0xEEu8; 32],
        };
        kernel.append_break_glass_receipt(&row, &[])?;
        let err = walk(&kernel, &policy).unwrap_err();
        let detail = redemption_failure(&err);
        assert!(detail.contains("no earlier Granted receipt"), "{detail}");
        Ok(())
    }

    #[test]
    fn redemption_outside_its_grant_bucket_fails_the_walk() -> Result<()> {
        let (mut kernel, policy, token, granted_hash) = kernel_with_granted_token()?;
        let granted = granted_receipt(&kernel, granted_hash)?;
        let mut row = BreakGlassReceipt::redemption_of(&granted, granted_hash, &token)?;
        row.time_bucket.start_epoch_s += 600;
        kernel.append_break_glass_receipt(&row, &[])?;
        kernel.conn.execute(
            "INSERT INTO consumed_break_glass_tokens(token_nonce, consumed_at) VALUES (?1, 1)",
            rusqlite::params![token.token_nonce().to_vec()],
        )?;
        let err = walk(&kernel, &policy).unwrap_err();
        let detail = redemption_failure(&err);
        assert!(detail.contains("outside the bucket"), "{detail}");
        Ok(())
    }

    #[test]
    fn burned_nonce_without_a_redemption_row_fails_the_walk() -> Result<()> {
        // The ledger shows a token was spent (its nonce is burned) but the
        // chain holds no signed row for it: an older build's burn, or a row
        // dropped from the chain tail. Either way the walk names the nonce.
        let (kernel, policy, token, _) = kernel_with_granted_token()?;
        crate::consume_break_glass_token_durably(&kernel.conn, &token)?;
        let err = walk(&kernel, &policy).unwrap_err();
        let detail = redemption_failure(&err);
        assert!(detail.contains("no signed redemption row"), "{detail}");
        assert!(
            detail.contains(&hex::encode(token.token_nonce())),
            "{detail}"
        );
        Ok(())
    }

    #[test]
    fn redemption_row_without_its_burn_row_fails_the_walk() -> Result<()> {
        let (mut kernel, policy, token, _) = kernel_with_granted_token()?;
        kernel.redeem_token_durably(&token)?;
        kernel
            .conn
            .execute("DELETE FROM consumed_break_glass_tokens", [])?;
        let err = walk(&kernel, &policy).unwrap_err();
        let detail = redemption_failure(&err);
        assert!(detail.contains("no burn row"), "{detail}");
        Ok(())
    }

    // ─── H1: the audit verifier re-derives the quorum, never trusting the
    // recorded outcome. Covers both `verify_break_glass_receipts_with` and the
    // CLI `cmd_receipts`, which share `verify_approvals_against_policy`. ─────

    #[test]
    fn granted_receipt_below_quorum_is_rejected() {
        use crate::break_glass::{TrusteeEntry, TrusteeId, UnlockRequest};
        use crate::TimeBucket;

        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let key = SigningKey::from_bytes(&[1u8; 32]);
        let request = UnlockRequest::new("vault:v", [1u8; 32], "incident", bucket).unwrap();
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();

        // Forged: outcome=Granted with an EMPTY approval set (the device-key
        // holder's forgery). Must be rejected — the recorded outcome is not
        // self-authenticating.
        // Forged: outcome=Granted with an EMPTY approval set (the device-key
        // holder's forgery). Commitment matches the current policy so the
        // re-derivation runs; it must be rejected — the recorded outcome is not
        // self-authenticating.
        let forged = BreakGlassReceipt {
            vault_envelope_id: "vault:v".to_string(),
            request_hash: request.request_hash(),
            ruleset_hash: [1u8; 32],
            time_bucket: bucket,
            trustees_used: vec![],
            approvals_commitment: approvals_commitment(&[]),
            policy_commitment: policy.commitment(),
            outcome: BreakGlassOutcome::Granted,
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        };
        assert!(verify_receipt_quorum(&policy, &[], &forged, &[]).is_err());

        // Legit: the same Granted receipt WITH a real trustee approval passes
        // — and it must NAME that trustee (authorize always does; a Granted
        // receipt naming nobody while carrying alice's approval is the
        // attribution forgery shape, refused).
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &key);
        let legit = BreakGlassReceipt {
            trustees_used: vec![TrusteeId::new("alice")],
            ..forged.clone()
        };
        assert!(
            verify_receipt_quorum(&policy, &[], &legit, std::slice::from_ref(&approval)).is_ok()
        );
        assert!(
            verify_receipt_quorum(&policy, &[], &forged, std::slice::from_ref(&approval)).is_err(),
            "a Granted receipt omitting the trustee whose approval it carries must be refused"
        );

        // A Denied receipt carries no quorum floor — empty approvals are fine.
        let denied = BreakGlassReceipt {
            outcome: BreakGlassOutcome::Denied {
                reason: "insufficient".to_string(),
            },
            ..forged.clone()
        };
        assert!(verify_receipt_quorum(&policy, &[], &denied, &[]).is_ok());
    }

    /// §3.6: a receipt that RECORDS its request's purpose/context must
    /// re-derive the stored request hash from those fields — the audit
    /// refuses a receipt whose recorded "who asked and why" is not what the
    /// trustee approvals actually signed, even when the approvals themselves
    /// are valid.
    #[test]
    fn receipt_with_context_that_does_not_rederive_its_hash_is_rejected() {
        use crate::break_glass::{OperatorContext, TrusteeEntry, TrusteeId, UnlockRequest};
        use crate::TimeBucket;

        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let key = SigningKey::from_bytes(&[1u8; 32]);
        let context =
            OperatorContext::new("Alice Operator", "incident-review", None, None).unwrap();
        let request = UnlockRequest::new("vault:v", [1u8; 32], "incident", bucket)
            .unwrap()
            .with_context(context.clone())
            .unwrap();
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &key);

        let honest = BreakGlassReceipt {
            vault_envelope_id: "vault:v".to_string(),
            request_hash: request.request_hash(),
            ruleset_hash: [1u8; 32],
            time_bucket: bucket,
            trustees_used: vec![TrusteeId::new("alice")],
            approvals_commitment: approvals_commitment(std::slice::from_ref(&approval)),
            policy_commitment: policy.commitment(),
            outcome: BreakGlassOutcome::Granted,
            purpose: Some("incident".to_string()),
            context: Some(context),
            request_bucket: Some(bucket),
            custody_terms: None,
        };
        assert!(
            verify_receipt_quorum(&policy, &[], &honest, std::slice::from_ref(&approval)).is_ok()
        );

        // Identical valid approvals, but the recorded narrative was swapped
        // after the fact: the binding check refuses it.
        let mut swapped = honest.clone();
        swapped.purpose = Some("routine maintenance".to_string());
        assert!(
            verify_receipt_quorum(&policy, &[], &swapped, std::slice::from_ref(&approval)).is_err()
        );
    }

    // ─── the era guard is not a bypass: a receipt claiming a policy era that
    // never existed is a forgery when the policy-change history is present. ──

    #[test]
    fn granted_receipt_with_fabricated_policy_era_is_rejected_when_history_present() {
        use crate::break_glass::{TrusteeEntry, TrusteeId, UnlockRequest};
        use crate::TimeBucket;

        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let key = SigningKey::from_bytes(&[1u8; 32]);
        let request = UnlockRequest::new("vault:v", [1u8; 32], "incident", bucket).unwrap();
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();

        // A device-key holder forges Granted with ZERO approvals and stamps a
        // policy_commitment that is neither the current policy nor any real
        // era — the old code skipped re-derivation on any era mismatch, so
        // this passed. With a non-empty history recording the real eras, an
        // era that appears nowhere is a forgery and must fail.
        let forged = BreakGlassReceipt {
            vault_envelope_id: "vault:v".to_string(),
            request_hash: request.request_hash(),
            ruleset_hash: [1u8; 32],
            time_bucket: bucket,
            trustees_used: vec![],
            approvals_commitment: approvals_commitment(&[]),
            policy_commitment: [0x99u8; 32],
            outcome: BreakGlassOutcome::Granted,
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        };
        // history contains only the real current policy's era.
        let history = vec![policy.clone()];
        assert!(
            verify_receipt_quorum(&policy, &history, &forged, &[]).is_err(),
            "a fabricated policy era must be rejected when history is present"
        );
        // On a legacy DB (empty history) the era cannot be disproven, so the
        // pre-history lenient behavior is preserved (not flagged).
        assert!(verify_receipt_quorum(&policy, &[], &forged, &[]).is_ok());
    }

    // ─── R1: historical receipts audit against THEIR policy era, not the
    // mutable current policy — a legitimate rotation must not false-positive. ─

    #[test]
    fn granted_receipt_from_earlier_policy_era_is_not_flagged() {
        use crate::break_glass::{BreakGlass, TrusteeEntry, TrusteeId, UnlockRequest};
        use crate::TimeBucket;

        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let request = UnlockRequest::new("vault:v", [1u8; 32], "incident", bucket).unwrap();

        // Old policy: 1-of-1 (alice). A receipt authorized under it.
        let old_policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
        let (_r, receipt) = BreakGlass::authorize(
            &old_policy,
            &request,
            std::slice::from_ref(&approval),
            bucket,
        );
        assert!(matches!(receipt.outcome, BreakGlassOutcome::Granted));

        // The policy is later rotated to 2-of-2 (alice + bob). Auditing the old
        // 1-of-1 receipt against the NEW policy must NOT flag it: its commitment
        // marks a different era, so the quorum re-derivation is skipped and the
        // receipt is not treated as a forgery.
        let bob = SigningKey::from_bytes(&[2u8; 32]);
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
        )
        .unwrap();
        assert_ne!(new_policy.commitment(), old_policy.commitment());
        // With the old era recorded in history, auditing the old receipt
        // against the NEW current policy resolves it to old_policy and fully
        // re-derives (passing on its real approval) — no false alarm, but no
        // free pass either.
        let history = vec![old_policy.clone(), new_policy.clone()];
        assert!(verify_receipt_quorum(
            &new_policy,
            &history,
            &receipt,
            std::slice::from_ref(&approval)
        )
        .is_ok());
        // And a forged old-era Granted with NO approvals is now caught, where
        // the pre-history code would have waved it through.
        let forged_old = BreakGlassReceipt {
            outcome: BreakGlassOutcome::Granted,
            ..receipt.clone()
        };
        assert!(verify_receipt_quorum(&new_policy, &history, &forged_old, &[]).is_err());

        // Under its OWN (old) policy it still fully re-derives and passes.
        assert!(
            verify_receipt_quorum(&old_policy, &[], &receipt, std::slice::from_ref(&approval))
                .is_ok()
        );
    }
}
