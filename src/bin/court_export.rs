//! court_export - assemble a court-ready disclosure kit around an export bundle
//!
//! Takes an ALREADY-AUTHORIZED export bundle (written by `export_events`,
//! either auth mode) plus the kernel database, verifies the bundle end to end,
//! and assembles the package a lawyer actually files under FRE 902(13)/(14):
//! the evidence, its digests, a custody-and-control record rendered from the
//! signed receipts, every RFC 3161 anchor token that fixes it in time,
//! pre-filled certification drafts (28 U.S.C. § 1746 form), a plain-English
//! system description (the "silent witness" foundation), and verification
//! instructions runnable by opposing counsel with `sha256sum` and `openssl`
//! alone.
//!
//! This tool authorizes nothing and touches no raw media: it packages what an
//! authorized export already disclosed. It fails closed — a bundle that does
//! not verify, or whose receipt is not in this database's export-receipt
//! chain, is refused, never packaged. (spec/quorum_unseal_v2.md §5;
//! docs/security/PROVENANCE_INTEROP.md §1.1)

use anyhow::{anyhow, Result};
use clap::Parser;
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use witness_kernel::break_glass::{display_safe, BreakGlassReceipt};
use witness_kernel::clock_provenance::{self, ClockProvenanceRow};
use witness_kernel::crypto::signatures::{SignatureMode, DOMAIN_CLOCK_PROVENANCE};
use witness_kernel::handoff;
use witness_kernel::ots;
use witness_kernel::tsa::AnchorSubject;
use witness_kernel::{
    hash_entry, tsa, verify, verify_export_bundle, verify_helpers, ExportAuthMode, ExportBundle,
};

#[path = "../ui.rs"]
mod ui;

#[derive(Parser, Debug)]
#[command(author, version, about)]
#[command(after_help = "\
The kit is a deliberate disclosure: hand the whole directory to the receiving \
party. The certifications are DRAFTS for the person who performed the \
verification to review, complete, and sign — this tool provides engineering \
support, not legal advice.")]
struct Args {
    /// The export bundle JSON written by `export_events`.
    #[arg(long, value_name = "FILE")]
    bundle: String,
    /// Path to the witness database (source of receipts and anchors).
    #[arg(long, default_value = "witness.db")]
    db: String,
    /// Directory to assemble the kit into (created; must be absent or empty —
    /// the manifest attests every file in it).
    #[arg(long, value_name = "DIR")]
    output_dir: PathBuf,
    /// Device key seed — used only to derive the database encryption key
    /// (like log_verify). Not needed for an unencrypted database.
    #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
    device_key_seed: Option<String>,
    /// Explicit SQLCipher key (hex), overriding the seed derivation.
    #[arg(
        long,
        env = "SECURACV_DB_KEY",
        hide_env_values = true,
        conflicts_with = "device_key_seed",
        value_name = "HEX"
    )]
    db_key: Option<String>,
    /// The device's genesis public key (64 hex chars), obtained OUT OF BAND
    /// (the pairing receipt, the operator's record), to confirm the identity
    /// the database and bundle claim. Without it the kit is self-consistent
    /// under the key the database names, and says so.
    #[arg(long, value_name = "HEX", conflicts_with = "public_key_file")]
    public_key: Option<String>,
    /// Same as `--public-key`, read from a file.
    #[arg(long, value_name = "FILE")]
    public_key_file: Option<String>,
    /// UI mode for stderr progress (auto|plain|pretty)
    #[arg(long, default_value = "auto", value_name = "MODE")]
    ui: String,
}

/// What a packaged token covers — decided by HASH equality (the bundle
/// bytes, this disclosure's own export receipt entry hash), never by the
/// row's subject text; chain-head tokens are the only label-selected kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Covers {
    BundleBytes,
    ReceiptEntry,
    ChainHead,
}

impl Covers {
    fn as_str(self) -> &'static str {
        match self {
            Covers::BundleBytes => "bundle_bytes",
            Covers::ReceiptEntry => "receipt_entry",
            Covers::ChainHead => "chain_head",
        }
    }
}

/// One packaged anchor token, with what it proves.
struct KitAnchor {
    /// The `tsa_anchors` row id — the locator a clock-provenance record names.
    id: i64,
    /// SHA-256 (64 hex) of the packaged token bytes, what `sha256sum` prints.
    token_sha256: String,
    file_name: String,
    /// The row's stored subject literal (reported, not re-derived).
    subject: String,
    gen_time: String,
    tsa_url: String,
    covers: Covers,
    /// The anchor-policy entry name the operator declared, if any.
    declared_tsa: Option<String>,
    /// SHA-256 of the TSA signing certificate embedded in the token, when
    /// readable (manifest key `tsa.signer_cert_sha256`).
    signer_fingerprint: Option<String>,
    /// The embedded certificate's commonName, display only.
    signer_cn: Option<String>,
    /// The token's `SignerInfo` identity (`TsaSigner::sid_hex`), for the
    /// custody record when no certificate is embedded.
    signer_sid: Option<String>,
}

/// The handoff sidecar the kit carries beside the bundle.
struct KitHandoff {
    /// `<bundle>.securacv-handoff.json`, under `evidence/`.
    file_name: String,
    /// SHA-256 (64 hex) of the sidecar bytes as packaged.
    sha256: String,
    /// `supplied` (verified and copied verbatim) or `generated`.
    source: &'static str,
    /// The sidecar's recipient binding.
    binding: handoff::RecipientBinding,
    /// The sidecar's pairing (always `export_receipt` for a kit's sidecar).
    pairing: handoff::Pairing,
}

/// Locate the handoff sidecar beside the bundle (verify it, or generate one)
/// BEFORE the kit directory exists, so a contradicting sidecar refuses the
/// whole kit. Returns the bytes to package and their description.
fn kit_handoff(
    conn: &Connection,
    bundle_path: &str,
    bundle_bytes: &[u8],
    bundle_file_name: &str,
    trusted_genesis: Option<&ed25519_dalek::VerifyingKey>,
) -> Result<(Vec<u8>, KitHandoff)> {
    let beside = handoff::sidecar_path_for(Path::new(bundle_path));
    let file_name = format!("{}{}", bundle_file_name, handoff::HANDOFF_SUFFIX);
    let (bytes, source) = if beside.exists() {
        let bytes = std::fs::read(&beside)
            .map_err(|e| anyhow!("cannot read {}: {}", beside.display(), e))?;
        let report = handoff::verify_sidecar_with_db(
            conn,
            &bytes,
            Path::new(bundle_path),
            &handoff::VerifyOptions {
                pinned: trusted_genesis.copied(),
                anchors_dir: None,
                tsa_cas: &[],
            },
        )?;
        if let Some(fail) = report.first_failure() {
            return Err(anyhow!(
                "custody break: the handoff sidecar beside the bundle does not describe this \
                 bundle ({}: {}). Remove or replace {} (handoff_sidecar emit writes a fresh one) \
                 — a kit must not carry a sidecar that contradicts its evidence. Refusing to \
                 package.",
                fail.subject,
                fail.detail,
                beside.display()
            ));
        }
        // A verified sidecar can still describe another disclosure: an
        // unseal sidecar whose `file` happens to name these bytes passes
        // every structural check (its pairing is only declared). A kit
        // carries the export sidecar of its own bundle and nothing else.
        // For an export sidecar the verifier already pins pairing to the
        // embedded export receipt and that receipt to this bundle's.
        let parsed = handoff::HandoffSidecar::parse(&bytes)?;
        if parsed.disclosure != handoff::Disclosure::Export {
            return Err(anyhow!(
                "custody break: the handoff sidecar beside the bundle does not describe this \
                 bundle (records: this is an unseal sidecar; a kit carries the export sidecar \
                 of its bundle). Remove or replace {} (handoff_sidecar emit writes a fresh \
                 one) — a kit must not carry a sidecar that contradicts its evidence. \
                 Refusing to package.",
                beside.display()
            ));
        }
        (bytes, "supplied")
    } else {
        let sidecar = handoff::build_export_sidecar(
            conn,
            bundle_bytes,
            bundle_file_name,
            None,
            handoff::handoff_bucket_now()?,
            env!("CARGO_PKG_VERSION"),
        )?;
        (sidecar.to_canonical_bytes()?, "generated")
    };
    let parsed = handoff::HandoffSidecar::parse(&bytes)?;
    Ok((
        bytes.clone(),
        KitHandoff {
            file_name,
            sha256: hex::encode(Sha256::digest(&bytes)),
            source,
            binding: parsed.recipient_binding,
            pairing: parsed.pairing,
        },
    ))
}

/// One packaged OpenTimestamps proof. Its state is derived from the proof,
/// never from the row's cache columns, and is rendered as "attests":
/// confirmation is the comparison the reader runs against a header.
struct KitOtsAnchor {
    file_name: String,
    subject: String,
    /// The digest the proof covers (what `ots verify -d` takes).
    digest_hex: String,
    covers: Covers,
    calendar_url: String,
    state: ots::ProofState,
    /// Explorer byte order, of the lowest-height Bitcoin leaf.
    merkle_root_display: Option<String>,
    pending_uris: Vec<String>,
}

impl KitOtsAnchor {
    /// `"bitcoin"` (the proof attests a Bitcoin block — nothing confirmed),
    /// `"pending"`, or `"none"`.
    fn attestation(&self) -> &'static str {
        match self.state {
            ots::ProofState::Bitcoin { .. } => "bitcoin",
            ots::ProofState::Pending => "pending",
            ots::ProofState::NoKnownAttestation => "none",
        }
    }

    fn height(&self) -> Option<u64> {
        self.state.height()
    }
}

/// The strongest state among proofs covering `covers`: `bitcoin` >
/// `pending` > `none`.
fn ots_strongest(ots_anchors: &[KitOtsAnchor], covers: Covers) -> &'static str {
    let mine: Vec<&KitOtsAnchor> = ots_anchors.iter().filter(|a| a.covers == covers).collect();
    if mine.iter().any(|a| a.attestation() == "bitcoin") {
        "bitcoin"
    } else if mine.iter().any(|a| a.attestation() == "pending") {
        "pending"
    } else {
        "none"
    }
}

/// A database-supplied subject as a path component.
fn safe_subject(subject: &str) -> String {
    subject
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect()
}

/// The OpenTimestamps proofs this disclosure can use, selected by the same
/// rule as the RFC 3161 tokens — by hash first, label last — and copied
/// verbatim to `anchors/ots-NNNN-<subject>.ots`. Read-only: an absent
/// table is an empty list.
fn package_ots_anchors(
    conn: &Connection,
    kit_dir: &Path,
    bundle_sha256: &[u8; 32],
    receipt_entry_hash: &[u8; 32],
) -> Result<Vec<KitOtsAnchor>> {
    let mut out = Vec::new();
    for row in ots::list_ots_anchors(conn)? {
        let covers = if &row.subject_hash == bundle_sha256 {
            Covers::BundleBytes
        } else if &row.subject_hash == receipt_entry_hash {
            Covers::ReceiptEntry
        } else if row.subject_kind_or_digest() == AnchorSubject::ChainHead {
            Covers::ChainHead
        } else {
            continue;
        };
        let proof = match ots::Proof::parse(&row.proof) {
            Ok(p) if p.digest == row.subject_hash => p,
            Ok(p) => {
                eprintln!(
                    "WARNING: ots anchor #{} excluded from the kit: its proof covers {}, not the \
                     digest the anchor row claims ({}). Run `log_anchor verify` on this database.",
                    row.id,
                    hex::encode(p.digest),
                    hex::encode(row.subject_hash)
                );
                continue;
            }
            Err(e) => {
                eprintln!(
                    "WARNING: ots anchor #{} excluded from the kit: its stored proof does not \
                     parse as an OpenTimestamps proof ({e}). Run `log_anchor verify` on this \
                     database.",
                    row.id
                );
                continue;
            }
        };
        if covers == Covers::ChainHead
            && tsa::hash_in_ledger(conn, &row.subject_hash, AnchorSubject::ChainHead)?.is_none()
        {
            eprintln!(
                "WARNING: ots anchor #{} excluded from the kit: it claims to anchor a chain \
                 head, but the anchored hash is not in this database's chain history. Run \
                 `log_anchor verify` on this database.",
                row.id
            );
            continue;
        }
        let state = proof.state();
        let merkle_root_display = proof
            .leaves()
            .into_iter()
            .filter_map(|l| match l.attestation {
                ots::Attestation::Bitcoin { height } => Some((height, l.msg)),
                _ => None,
            })
            .min_by_key(|(h, _)| *h)
            .map(|(_, msg)| ots::display_hex(&msg));
        let file_name = format!("ots-{:04}-{}.ots", row.id, safe_subject(&row.subject));
        let dir = kit_dir.join("anchors");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(&file_name), &row.proof)?;
        out.push(KitOtsAnchor {
            file_name,
            subject: row.subject.clone(),
            digest_hex: hex::encode(row.subject_hash),
            covers,
            calendar_url: row.calendar_url.clone(),
            state,
            merkle_root_display,
            pending_uris: proof.pending_leaves().into_iter().map(|(u, _)| u).collect(),
        });
    }
    Ok(out)
}

/// The custody record's "Disclosure context" section. A quorum export's
/// operator fields are read from its authorizing grant (trustee-consented,
/// bound into the request hash the trustees approved); a self-export's are
/// the exporting operator's declaration.
fn disclosure_context_section(
    conn: &Connection,
    receipt: &witness_kernel::ExportReceipt,
    auth_label: &str,
    handoff: &KitHandoff,
) -> Result<String> {
    let quorum = receipt.auth_mode == Some(ExportAuthMode::BreakGlass);
    let mut grant: Option<BreakGlassReceipt> = None;
    let grant_row = match receipt.authorizing_receipt {
        Some(h) => {
            let payload: Option<String> = conn
                .query_row(
                    "SELECT payload_json FROM break_glass_receipts WHERE entry_hash = ?1",
                    [h.to_vec()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(p) = payload {
                grant = serde_json::from_str(&p).ok();
            }
            let trustees = grant
                .as_ref()
                .map(|g| {
                    g.trustees_used
                        .iter()
                        .map(|t| display_safe(&t.0))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_else(|| "(the grant row was not found in this database)".to_string());
            format!(
                "`{}` — the trustee-approved break-glass receipt this export spent; trustees \
                 named: {}",
                hex::encode(h),
                trustees
            )
        }
        None if quorum => "not recorded (the receipt predates the field)".to_string(),
        None => "not applicable (not a quorum export)".to_string(),
    };
    let declared_op = receipt.context.as_ref().and_then(|c| c.operator.as_ref());
    let (op, source) = match (&grant, declared_op) {
        (Some(g), _) if g.context.is_some() => (
            g.context.clone(),
            format!(
                "trustee-consented: bound into the request hash the trustees approved (grant \
                 {}…)",
                &hex::encode(receipt.authorizing_receipt.unwrap_or_default())[..16]
            ),
        ),
        (_, Some(op)) => (
            Some(op.clone()),
            "declared by the exporting operator (device-key holder), recorded in the \
             device-signed receipt; not trustee-consented"
                .to_string(),
        ),
        _ => (None, "not recorded".to_string()),
    };
    let committed = receipt
        .context
        .as_ref()
        .is_some_and(|c| c.recipient_commitment.is_some());
    let recipient = match (committed, handoff.binding) {
        (true, handoff::RecipientBinding::ReceiptCommitment) => {
            "committed in the signed receipt; named in the handoff sidecar"
        }
        (true, _) => "committed in the signed receipt; not named in this kit",
        (false, handoff::RecipientBinding::Declared) => {
            "named in the handoff sidecar only (declared; no signed commitment)"
        }
        (false, _) => "none recorded",
    };
    let (name, reason, case_ref, key) = match &op {
        Some(op) => (
            display_safe(&op.requester_name),
            display_safe(&op.reason_code),
            op.case_ref
                .as_deref()
                .map(display_safe)
                .unwrap_or_else(|| "none recorded".to_string()),
            op.requester_key
                .as_deref()
                .map(|k| {
                    format!(
                        "{} (claimed; recorded, not checked against a registry)",
                        display_safe(k)
                    )
                })
                .unwrap_or_else(|| "none recorded".to_string()),
        ),
        None => (
            "none recorded".to_string(),
            "none recorded".to_string(),
            "none recorded".to_string(),
            "none recorded".to_string(),
        ),
    };
    Ok(format!(
        "## Disclosure context\n\n\
         | Field | Value |\n\
         |---|---|\n\
         | Authorization | {auth} |\n\
         | Authorizing grant | {grant} |\n\
         | Requester | {name} |\n\
         | Reason code | {reason} |\n\
         | Case reference | {case_ref} |\n\
         | Requester key | {key} |\n\
         | Source of these fields | {source} |\n\
         | Recipient | {recipient} |\n\n",
        auth = auth_label,
        grant = grant_row,
    ))
}

fn open_db(args: &Args) -> Result<Connection> {
    // Mirrors log_verify; read-only (this tool packages evidence and must
    // never mutate its source). Shared with handoff_sidecar.
    verify_helpers::open_db_read_only(
        &args.db,
        args.device_key_seed.as_deref(),
        args.db_key.as_deref(),
        "court_export",
    )
}

/// Confirm the bundle's receipt entry is a genuine row of THIS database's
/// export-receipt chain, produced by THIS database's device identity, and that
/// the WHOLE chain verifies — every row's prev-hash link, entry hash, and
/// device signature, from genesis to head. A single-row re-derivation is not
/// enough: the custody record says "receipt N of M in the signed export
/// chain", and packaging that sentence over a ledger whose other rows are
/// broken would describe an intact chain that does not exist. The entry hash
/// alone is not enough either: the hashed payload carries no device identity,
/// so two devices exporting identical content in the same bucket produce
/// colliding entry hashes — the identity and signature checks below are what
/// tie the row to the bundle's signer. Returns the receipt's 1-based ORDINAL
/// position in the chain (counted from genesis) and the chain length.
fn locate_receipt_in_chain(
    conn: &Connection,
    bundle: &ExportBundle,
    trusted_genesis: Option<&ed25519_dalek::VerifyingKey>,
) -> Result<(i64, i64, Vec<ed25519_dalek::VerifyingKey>)> {
    // The database's pinned device identity must BE the bundle's signer.
    let db_device_key = witness_kernel::device_public_key_from_db(conn)
        .map_err(|e| anyhow!("could not read the database's device identity: {}", e))?;
    // The bundle stamps the device key CURRENT at export time; the database
    // pins the genesis anchor. After a key rotation those legitimately differ,
    // so custody is "the bundle's signer belongs to this database's validated
    // key lineage", not bytewise equality with genesis.
    //
    // The lineage is anchored at the key supplied out of band when there is
    // one: a database rewritten under a fresh key carries that key as its
    // own identity, so anchoring at the database's word would confirm the
    // rewrite. The database's identity must then itself sit in the trusted
    // lineage.
    let anchor = trusted_genesis.copied().unwrap_or(db_device_key);
    let lineage_keys = verify_helpers::lineage_verifying_keys(conn, &anchor)?;
    if trusted_genesis.is_some()
        && !lineage_keys
            .iter()
            .any(|key| key.to_bytes() == db_device_key.to_bytes())
    {
        return Err(anyhow!(
            "custody break: the database's device identity is not in the lineage of the              public key supplied with --public-key — this is not that device's database.              Refusing to package."
        ));
    }
    if !lineage_keys
        .iter()
        .any(|key| key.to_bytes() == bundle.device_public_key)
    {
        return Err(anyhow!(
            "custody break: the bundle's signing key is not in this database's device key \
             lineage — the bundle was produced by a different device. Refusing to package."
        ));
    }

    // Full-chain verification under the database's pinned key. The PQ key is
    // taken from the database when stored (Compat mode: the PQ signature is
    // verified when a key is available, mandatory in neither).
    let pq_public_key = verify_helpers::load_pq_verifying_key(conn, None, None)?;
    // The custody record says "receipt N of M in the signed export chain", so N
    // must be the receipt's ordinal position (its rank from genesis), NOT its
    // SQLite rowid. AUTOINCREMENT never reuses ids, so a chain that survived a
    // tail truncation and kept appending carries rowid gaps: rowid 4 in a
    // 2-long chain would render "receipt 4 of 2" — a false custody statement.
    // Track the running ordinal here and keep the rowid only to re-read the row.
    let mut matched: Option<(i64, i64)> = None; // (1-based ordinal, SQLite rowid)
    let mut ordinal: i64 = 0;
    let total = witness_kernel::verify::verify_export_receipts_with(
        conn,
        &lineage_keys,
        SignatureMode::Compat,
        pq_public_key.as_ref(),
        |id, entry_hash| {
            ordinal += 1;
            if entry_hash == bundle.receipt_entry.entry_hash {
                matched = Some((ordinal, id));
            }
        },
    )
    .map_err(|e| {
        anyhow!(
            "custody break: this database's export-receipt chain does not verify ({}). The \
             custody record must describe an intact chain — refusing to package.",
            e
        )
    })? as i64;
    let Some((chain_position, id)) = matched else {
        return Err(anyhow!(
            "custody break: the bundle's export receipt is not present in this database's \
             export-receipt chain — this bundle did not come from this database, or the \
             chain has been altered. Refusing to package."
        ));
    };

    // Bind the stored row to the bundle's copy of the receipt entry.
    let row: Option<(String, Vec<u8>, Vec<u8>)> = conn
        .query_row(
            "SELECT payload_json, prev_hash, signature FROM export_receipts \
             WHERE id = ?1 LIMIT 1",
            rusqlite::params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((payload_json, prev_hash, signature)) = row else {
        return Err(anyhow!(
            "custody break: the receipt row disappeared between verification and read"
        ));
    };
    if prev_hash.len() != 32 || prev_hash != bundle.receipt_entry.prev_hash.to_vec() {
        return Err(anyhow!(
            "custody break: the stored receipt's chain link does not match the bundle's"
        ));
    }
    let mut prev = [0u8; 32];
    prev.copy_from_slice(&prev_hash);
    if hash_entry(&prev, payload_json.as_bytes()) != bundle.receipt_entry.entry_hash {
        return Err(anyhow!(
            "custody break: the stored receipt bytes do not re-derive the bundle's entry hash"
        ));
    }
    // Ed25519 signing is deterministic (RFC 8032): the stored row's signature
    // over this entry hash must be byte-identical to the bundle's, proving the
    // same key signed both.
    if signature != bundle.receipt_entry.signatures.ed25519_signature {
        return Err(anyhow!(
            "custody break: the stored receipt's device signature differs from the bundle's"
        ));
    }
    Ok((chain_position, total, lineage_keys))
}

/// The manifest's `clock_provenance_ledger` value. Never "verified": the
/// ledger is checked under the key lineage the kit already derived, and
/// whether that lineage was pinned out of band is `identity_verified`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClockLedgerStatus {
    /// The ledger has no rows (table absent or empty).
    Absent,
    /// Chain and device signatures check under the derived lineage.
    SelfConsistent,
    /// The walk failed: nothing from the ledger is packaged (fail closed).
    Failed,
}

impl ClockLedgerStatus {
    fn as_str(self) -> &'static str {
        match self {
            ClockLedgerStatus::Absent => "absent",
            ClockLedgerStatus::SelfConsistent => "self-consistent; identity unverified",
            ClockLedgerStatus::Failed => "verification failed",
        }
    }
}

/// One packaged clock-provenance record (`clock_provenance/clock-NNNN.json`
/// beside the verbatim `clock-NNNN.payload.json`), for the anchor at
/// `anchor_index` in the kit's anchor list.
struct KitClock {
    file_name: String,
    payload_file_name: String,
    record_id: i64,
    anchor_index: usize,
    observed_offset_s: Option<i32>,
    poll_gap_s: Option<u32>,
    /// `anchor.created_bucket.start − genTime`, when the token's time reads.
    lag_s: Option<i64>,
    /// The record's `time_bucket.start_epoch_s`, for the step-2 arithmetic.
    bucket_start: u64,
    /// Hex literals VERIFICATION.md writes into its commands, so the recipe
    /// needs no JSON parser.
    prev_hash_hex: String,
    entry_hash_hex: String,
    signature_hex: String,
    /// The lineage key the record verifies under (`None` only if none does,
    /// which a walked ledger rules out).
    signer_hex: Option<String>,
}

struct ClockKit {
    status: ClockLedgerStatus,
    records: Vec<KitClock>,
    /// Records left out because they bind a token other than the packaged
    /// one (each named on stderr).
    withheld: usize,
}

/// Verify the clock-provenance ledger under the kit's lineage and package
/// the record of every anchor the kit carries, requiring the record's
/// `token_sha256` to equal the hash of the token bytes actually packaged.
/// A ledger that does not verify packages nothing and is reported as such
/// (fail closed); a record whose hash does not match its packaged token is
/// left out with a warning. `clock_provenance_head` anchor rows never reach
/// this function: `package_anchors` excludes every head kind but
/// `chain_head`.
fn package_clock_provenance(
    conn: &Connection,
    kit_dir: &Path,
    anchors: &[KitAnchor],
    anchor_records: &[tsa::AnchorRecord],
    lineage_keys: &[ed25519_dalek::VerifyingKey],
) -> Result<ClockKit> {
    if clock_provenance::row_count(conn)? == 0 {
        return Ok(ClockKit {
            status: ClockLedgerStatus::Absent,
            records: Vec::new(),
            withheld: 0,
        });
    }
    let pq_public_key = verify_helpers::load_pq_verifying_key(conn, None, None)?;
    // Only the rows the walk checked: witnessd may commit a record between
    // the walk and the listing, and an unchecked record must never be
    // packaged under "self-consistent".
    let mut walked: Vec<(i64, [u8; 32])> = Vec::new();
    let rows: Vec<ClockProvenanceRow> = match verify::verify_clock_provenance_with(
        conn,
        lineage_keys,
        SignatureMode::Compat,
        pq_public_key.as_ref(),
        |id, entry_hash| walked.push((id, entry_hash)),
    )
    .and_then(|_| clock_provenance::list_walked_rows(conn, &walked))
    {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!(
                "WARNING: the clock-provenance ledger does not verify ({e:#}); no clock record \
                 is packaged and the manifest says so. Run `log_anchor verify` on this database."
            );
            return Ok(ClockKit {
                status: ClockLedgerStatus::Failed,
                records: Vec::new(),
                withheld: 0,
            });
        }
    };
    let mut records = Vec::new();
    let mut withheld = 0usize;
    for (anchor_index, anchor) in anchors.iter().enumerate() {
        let Some(row) = clock_provenance::record_for_anchor(&rows, anchor.id) else {
            continue;
        };
        if row.record.token_sha256 != anchor.token_sha256 {
            eprintln!(
                "WARNING: clock-provenance record #{} for anchor #{} is not packaged: it binds a \
                 token (sha256 {}…) that is not the one stored now ({}…). Run `log_anchor \
                 verify` on this database.",
                row.id,
                anchor.id,
                row.record.token_sha256.chars().take(16).collect::<String>(),
                &anchor.token_sha256[..16]
            );
            withheld += 1;
            continue;
        }
        if records.is_empty() {
            std::fs::create_dir_all(kit_dir.join("clock_provenance"))?;
        }
        let signer = clock_provenance::signer_of(
            row,
            lineage_keys,
            SignatureMode::Compat,
            pq_public_key.as_ref(),
        )
        .map(|k| hex::encode(k.to_bytes()));
        let file_name = format!("clock-{:04}.json", row.id);
        let payload_file_name = format!("clock-{:04}.payload.json", row.id);
        let dir = kit_dir.join("clock_provenance");
        // The payload bytes go down verbatim: they are what the entry hash
        // covers, and a re-serialization would be a different document.
        std::fs::write(dir.join(&payload_file_name), row.payload_json.as_bytes())?;
        let sidecar = serde_json::json!({
            "format": "securacv-clock-provenance-record:v1",
            "record_id": row.id,
            "anchor_id": anchor.id,
            "anchor_file": format!("anchors/{}", anchor.file_name),
            "payload_file": format!("clock_provenance/{payload_file_name}"),
            "created_bucket_start": row.created_at,
            "prev_hash": hex::encode(row.prev_hash),
            "entry_hash": hex::encode(row.entry_hash),
            "signing_domain": DOMAIN_CLOCK_PROVENANCE,
            "signature": {
                "ed25519_scheme": row.signatures.ed25519_scheme,
                "ed25519": hex::encode(&row.signatures.ed25519_signature),
                "pq_scheme": row.signatures.pq_signature.as_ref().map(|p| p.scheme_id.clone()),
                "pq": row.signatures.pq_signature.as_ref().map(|p| hex::encode(&p.signature)),
            },
            "signer_public_key": signer.clone(),
            "record": row.record,
        });
        std::fs::write(
            dir.join(&file_name),
            format!("{}\n", serde_json::to_string_pretty(&sidecar)?),
        )?;
        let lag_s = anchor_records
            .iter()
            .find(|a| a.id == anchor.id)
            .and_then(|a| clock_provenance::assess(&row.record, a))
            .map(|a| a.lag_s);
        records.push(KitClock {
            file_name,
            payload_file_name,
            record_id: row.id,
            anchor_index,
            observed_offset_s: row.record.observed_offset_s,
            poll_gap_s: row.record.poll_gap_s,
            lag_s,
            bucket_start: row.record.time_bucket.start_epoch_s,
            prev_hash_hex: hex::encode(row.prev_hash),
            entry_hash_hex: hex::encode(row.entry_hash),
            signature_hex: hex::encode(&row.signatures.ed25519_signature),
            signer_hex: signer.clone(),
        });
    }
    Ok(ClockKit {
        status: ClockLedgerStatus::SelfConsistent,
        records,
        withheld,
    })
}

/// Copy the relevant stored RFC 3161 anchor tokens into `anchors/`: tokens
/// over the exact bundle bytes (subject_hash == SHA-256(bundle file)), tokens
/// over this disclosure's own signed export receipt entry hash, and
/// chain-head anchors (they fix the chain that contains the export receipt,
/// the second, indirect leg of the timing proof).
fn package_anchors(
    conn: &Connection,
    kit_dir: &Path,
    bundle_sha256: &[u8; 32],
    receipt_entry_hash: &[u8; 32],
) -> Result<Vec<KitAnchor>> {
    // The database is opened read-only, so the anchors table cannot be
    // created here; a database that never anchored simply has no table.
    if !tsa::anchor_table_exists(conn)? {
        return Ok(Vec::new());
    }
    let anchors = tsa::list_anchors(conn)?;
    // Include ONLY what proves something about THIS disclosure, decided by
    // hash first and label last: tokens over the bundle's exact bytes (any
    // subject text), tokens over this disclosure's own export receipt entry
    // hash (any subject text — `export_receipt_head`, a legacy `digest` row
    // made by anchoring the receipt hash by hand, or unknown text; that hash
    // is already proven a member of the verified chain by
    // `locate_receipt_in_chain`, so packaging it discloses nothing beyond the
    // kit's own contents), and chain-head tokens. Everything else — digest
    // anchors for OTHER exports, later export-receipt heads, break-glass and
    // policy heads, empty-ledger sentinels — proves nothing here and would
    // over-disclose that those acts exist, their hashes, and when they were
    // anchored, so it stays out silently: no terminal line names it.
    //
    // And a token only proves what IT embeds: the anchor row's subject_hash
    // is a database column, not the token. Before any token is packaged (or
    // counted as covering the bundle), its DER message imprint must parse and
    // equal the row's claimed subject hash — otherwise "anchored" would be
    // asserted on the strength of an unexamined blob. A chain-head anchor
    // must additionally reference a hash actually recorded in this database's
    // chain history, or it fixes nothing about THIS ledger.
    //
    // The issuance time rendered into the kit must come from the TOKEN, not the
    // anchor row's `gen_time` column: the row is database-supplied and could
    // diverge from the countersigned genTime, so presenting it as fact would
    // repeat the same "trust the row, not the token" mistake the imprint check
    // above exists to prevent. We already parse the token here, so take its
    // genTime while we have it. (Carried alongside each kept anchor.)
    let mut relevant: Vec<(tsa::AnchorRecord, String, Covers)> = Vec::new();
    for a in anchors {
        let covers = if &a.subject_hash == bundle_sha256 {
            Covers::BundleBytes
        } else if &a.subject_hash == receipt_entry_hash {
            Covers::ReceiptEntry
        } else if a.subject_kind_or_digest() == AnchorSubject::ChainHead {
            Covers::ChainHead
        } else {
            continue;
        };
        let token_gen_time = match tsa::parse_token(&a.token_der) {
            Ok(token) if token.imprint.as_slice() == a.subject_hash.as_slice() => token.gen_time,
            Ok(token) => {
                eprintln!(
                    "WARNING: anchor #{} excluded from the kit: its token's message imprint \
                     ({}) is not the digest the anchor row claims ({}). Run `log_anchor \
                     verify` on this database.",
                    a.id,
                    hex::encode(&token.imprint),
                    hex::encode(a.subject_hash)
                );
                continue;
            }
            Err(e) => {
                eprintln!(
                    "WARNING: anchor #{} excluded from the kit: its stored token does not \
                     parse as an RFC 3161 timestamp token ({}). Run `log_anchor verify` on \
                     this database.",
                    a.id, e
                );
                continue;
            }
        };
        // `ReceiptEntry` needs no history check: `locate_receipt_in_chain`
        // already proved that hash is a verified row of this chain.
        if covers == Covers::ChainHead
            && tsa::hash_in_ledger(conn, &a.subject_hash, AnchorSubject::ChainHead)?.is_none()
        {
            eprintln!(
                "WARNING: anchor #{} excluded from the kit: it claims to anchor a chain \
                 head, but the anchored hash is not in this database's chain history. Run \
                 `log_anchor verify` on this database.",
                a.id
            );
            continue;
        }
        relevant.push((a, token_gen_time, covers));
    }
    if relevant.is_empty() {
        return Ok(Vec::new());
    }
    let dir = kit_dir.join("anchors");
    std::fs::create_dir_all(&dir)?;
    let mut out = Vec::new();
    for (anchor, token_gen_time, covers) in relevant {
        // Identity as the TOKEN states it (best-effort, unvalidated here;
        // the kit's openssl step is what validates the countersignature).
        let signer = tsa::parse_token_signer(&anchor.token_der).ok();
        // The subject is database-supplied TEXT: sanitize before it becomes a
        // path component, so a tampered row cannot steer the write outside
        // `anchors/`.
        let safe_subject = safe_subject(&anchor.subject);
        // `token_der` is the bare DER TimeStampToken the TSA's response
        // carried (tsa::parse_response unwraps the TimeStampResp), so the
        // file is named `.der`, not `.tsr`: a `.tsr` is a full response and
        // openssl verifies the two with different flags. Naming a bare token
        // `.tsr` sent recipients down the wrong `openssl ts -verify` form.
        let file_name = format!("anchor-{:04}-{}.der", anchor.id, safe_subject);
        std::fs::write(dir.join(&file_name), &anchor.token_der)?;
        out.push(KitAnchor {
            id: anchor.id,
            token_sha256: clock_provenance::token_sha256_hex(&anchor.token_der),
            file_name,
            subject: anchor.subject,
            gen_time: token_gen_time,
            tsa_url: anchor.tsa_url,
            covers,
            declared_tsa: anchor.tsa_name,
            // Identity is what the PACKAGED token carries — never the row's
            // cache columns. A kit is handed to third parties who can only
            // reproduce what the token embeds; a cached value the token no
            // longer supports would be a statement the kit's own evidence
            // contradicts, so a token without a readable identity renders as
            // exactly that.
            signer_fingerprint: signer
                .as_ref()
                .and_then(|s| s.signer_fingerprint.map(hex::encode)),
            signer_sid: signer.as_ref().map(|s| s.sid_hex.clone()),
            signer_cn: signer.and_then(|s| s.signer_common_name),
        });
    }
    Ok(out)
}

fn auth_mode_label(mode: Option<ExportAuthMode>) -> &'static str {
    match mode {
        Some(ExportAuthMode::BreakGlass) => {
            "break-glass (n-of-m trustee quorum authorized this disclosure)"
        }
        Some(ExportAuthMode::SelfExport) => {
            "self-export (device owner, authenticated by possession of the device key seed)"
        }
        Some(ExportAuthMode::Api) => "local capability-token API",
        Some(ExportAuthMode::Paired) => {
            "paired bearer (a long-lived credential issued to Home Assistant by a pairing code; \
             the receipt's token_id names it)"
        }
        None => "legacy receipt (predates the auth_mode field)",
    }
}

fn bucket_utc(start_epoch_s: u64) -> String {
    // Coarse, bucket-level rendering only: the kit is an external disclosure,
    // and event timing stays at the 10-minute granularity the receipts carry
    // (Invariant III). Minute precision — never seconds.
    let (y, m, d, hh, mm, _ss) = witness_kernel::epoch_civil_utc(start_epoch_s);
    format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", y, m, d, hh, mm)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let is_tty = std::io::stderr().is_terminal();
    let stdout_is_tty = std::io::stdout().is_terminal();
    let ui = ui::Ui::from_args(Some(&args.ui), is_tty, !stdout_is_tty);

    // ── 1. Read and VERIFY the bundle before anything is packaged ────────
    let bundle_bytes = ui.stage("Read export bundle").end(
        std::fs::read(&args.bundle)
            .map_err(|e| anyhow!("failed to read bundle {}: {}", args.bundle, e)),
    )?;
    let bundle_sha256: [u8; 32] = Sha256::digest(&bundle_bytes).into();
    let bundle: ExportBundle = serde_json::from_slice(&bundle_bytes)
        .map_err(|e| anyhow!("not an export bundle ({}): {}", args.bundle, e))?;
    ui.stage("Verify bundle")
        .end(verify_export_bundle(&bundle).map_err(|e| {
            anyhow!(
                "the bundle does not verify ({}). A court kit must only ever package \
                 verified evidence — refusing.",
                e
            )
        }))?;

    // ── 2. Custody: the receipt must be a real row of this chain ─────────
    let conn = ui.stage("Open database").end(open_db(&args))?;
    let trusted_genesis = match (args.public_key.as_deref(), args.public_key_file.as_deref()) {
        (None, None) => None,
        (hex, file) => Some(verify_helpers::load_verifying_key(&conn, hex, file)?),
    };
    let identity_verified = trusted_genesis.is_some();
    let (chain_position, chain_length, lineage_keys) =
        ui.stage("Locate receipt in chain")
            .end(locate_receipt_in_chain(
                &conn,
                &bundle,
                trusted_genesis.as_ref(),
            ))?;
    let bundle_file_name = Path::new(&args.bundle)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export_bundle.json")
        .to_string();
    // The handoff sidecar: verified and copied when one sits beside the
    // bundle, generated otherwise — decided before the kit directory exists.
    let (handoff_bytes, kit_handoff) = ui.stage("Handoff sidecar").end(kit_handoff(
        &conn,
        &args.bundle,
        &bundle_bytes,
        &bundle_file_name,
        trusted_genesis.as_ref(),
    ))?;

    // ── 3. Assemble the kit ──────────────────────────────────────────────
    // The output directory must be fresh: MANIFEST.json attests every file in
    // the kit, so a pre-existing file (a stale anchor token, a leftover
    // evidence file, anything) would sit inside the directory the manifest
    // claims to describe without being listed in it. Empty-or-absent only.
    let kit = &args.output_dir;
    if kit.exists() {
        if !kit.is_dir() {
            return Err(anyhow!(
                "{} exists and is not a directory — pick a fresh directory",
                kit.display()
            ));
        }
        if std::fs::read_dir(kit)?.next().is_some() {
            return Err(anyhow!(
                "{} already exists and is not empty — the kit manifest attests every file \
                 in the directory, so the kit must be assembled into a fresh (or empty) one",
                kit.display()
            ));
        }
    }
    std::fs::create_dir_all(kit.join("evidence"))?;

    std::fs::write(kit.join("evidence").join(&bundle_file_name), &bundle_bytes)?;
    handoff::write_sidecar_new(
        &kit.join("evidence").join(&kit_handoff.file_name),
        &handoff_bytes,
    )?;

    // A C2PA sidecar beside the input bundle travels with it: it signs these
    // exact bytes and is meaningless apart from them.
    let sidecar_src = PathBuf::from(format!("{}.c2pa", args.bundle));
    let sidecar_name = if sidecar_src.exists() {
        let name = format!("{}.c2pa", bundle_file_name);
        std::fs::copy(&sidecar_src, kit.join("evidence").join(&name))?;
        Some(name)
    } else {
        None
    };

    let anchors = ui.stage("Package anchor tokens").end(package_anchors(
        &conn,
        kit,
        &bundle_sha256,
        &bundle.receipt_entry.entry_hash,
    ))?;
    let clock = {
        let stage = ui.stage("Package clock-provenance records");
        // The anchor rows again, for the lag arithmetic the custody record
        // renders (a read-only re-read; the table cannot be absent when any
        // anchor was packaged, and an empty list is fine otherwise).
        let anchor_records = if anchors.is_empty() || !tsa::anchor_table_exists(&conn)? {
            Vec::new()
        } else {
            tsa::list_anchors(&conn)?
        };
        stage.end(package_clock_provenance(
            &conn,
            kit,
            &anchors,
            &anchor_records,
            &lineage_keys,
        ))?
    };
    let ots_anchors = ui
        .stage("Package OpenTimestamps proofs")
        .end(package_ots_anchors(
            &conn,
            kit,
            &bundle_sha256,
            &bundle.receipt_entry.entry_hash,
        ))?;
    let digest_anchors: Vec<&KitAnchor> = anchors
        .iter()
        .filter(|a| a.covers == Covers::BundleBytes)
        .collect();
    let anchored = !digest_anchors.is_empty();
    let receipt_anchored = anchors.iter().any(|a| a.covers == Covers::ReceiptEntry);

    let receipt = &bundle.receipt_entry.receipt;
    let bundle_hex = hex::encode(bundle_sha256);
    let artifact_hash_hex = hex::encode(receipt.artifact_hash);
    let entry_hash_hex = hex::encode(bundle.receipt_entry.entry_hash);
    let device_key_hex = hex::encode(bundle.device_public_key);
    let ruleset_hash_hex = hex::encode(receipt.ruleset_hash);
    let created = bucket_utc(receipt.time_bucket.start_epoch_s);
    let window_text = match &receipt.window {
        Some(w) => format!(
            "{} .. {} (bucket-aligned)",
            bucket_utc(w.start_epoch_s),
            bucket_utc(w.end_epoch_s)
        ),
        None => "full retained history at export time".to_string(),
    };
    let event_count: usize = bundle
        .artifact
        .batches
        .iter()
        .flat_map(|b| b.buckets.iter())
        .map(|bucket| bucket.events.len())
        .sum();

    {
        let stage = ui.stage("Write kit documents");
        write_readme(
            kit,
            &bundle_file_name,
            anchored,
            &clock,
            &kit_handoff,
            &ots_anchors,
        )?;
        write_system_description(kit)?;
        let disclosure_context = disclosure_context_section(
            &conn,
            receipt,
            auth_mode_label(receipt.auth_mode),
            &kit_handoff,
        )?;
        write_custody_record(
            kit,
            &bundle_file_name,
            &bundle_hex,
            &artifact_hash_hex,
            &entry_hash_hex,
            &device_key_hex,
            &ruleset_hash_hex,
            &created,
            &window_text,
            event_count,
            auth_mode_label(receipt.auth_mode),
            chain_position,
            chain_length,
            identity_verified,
            &anchors,
            &ots_anchors,
            &clock,
            &disclosure_context,
            &kit_handoff,
        )?;
        write_verification(
            kit,
            &bundle_file_name,
            &bundle_hex,
            &entry_hash_hex,
            receipt_anchored,
            &device_key_hex,
            &anchors,
            &ots_anchors,
            &clock,
            &kit_handoff,
        )?;
        write_certifications(kit, &bundle_file_name, &bundle_hex, &artifact_hash_hex)?;
        write_manifest(
            kit,
            &bundle_file_name,
            sidecar_name.as_deref(),
            &bundle_hex,
            &artifact_hash_hex,
            &entry_hash_hex,
            &device_key_hex,
            receipt.auth_mode,
            anchored,
            receipt_anchored,
            identity_verified,
            &anchors,
            &ots_anchors,
            &clock,
            receipt,
            &kit_handoff,
        )?;
        stage.done();
    }

    println!("Court disclosure kit assembled: {}", kit.display());
    if identity_verified {
        println!("  identity:  confirmed against the public key supplied out of band");
    } else {
        println!(
            "  identity:  NOT independently confirmed — the device key came from the              database under review; rerun with --public-key to confirm it"
        );
    }
    println!("  evidence:  evidence/{}", bundle_file_name);
    println!(
        "  handoff:   evidence/{} ({}); recipient: {}",
        kit_handoff.file_name,
        if kit_handoff.source == "supplied" {
            "supplied, verified"
        } else {
            "generated"
        },
        handoff::binding_str(kit_handoff.binding)
    );
    println!("  digest:    sha256 {}", bundle_hex);
    println!(
        "  custody:   receipt {} of {} in the signed export chain",
        chain_position, chain_length
    );
    println!(
        "  anchors:   {} token(s), {} covering the bundle bytes, {} covering this disclosure's export receipt",
        anchors.len(),
        digest_anchors.len(),
        anchors
            .iter()
            .filter(|a| a.covers == Covers::ReceiptEntry)
            .count()
    );
    println!(
        "  ots:       {} proof(s), {} attest a Bitcoin block, {} pending",
        ots_anchors.len(),
        ots_anchors
            .iter()
            .filter(|a| a.attestation() == "bitcoin")
            .count(),
        ots_anchors
            .iter()
            .filter(|a| a.attestation() == "pending")
            .count()
    );
    println!(
        "  clock:     {} clock-provenance record(s) packaged; ledger {}",
        clock.records.len(),
        clock.status.as_str()
    );
    if !anchored {
        println!();
        println!(
            "WARNING: no RFC 3161 anchor covers this bundle's bytes — its timing rests on \
             the device clock and key alone. Anchor it now, then re-assemble:"
        );
        println!(
            "  log_anchor request --db {} --url https://freetsa.org/tsr --digest {}",
            args.db, bundle_hex
        );
        println!(
            "  (offline: log_anchor query --db {} --file {} --out bundle.tsq, submit it, then log_anchor import --response bundle.tsr)",
            args.db, args.bundle
        );
        if args.db_key.is_some() || args.device_key_seed.is_some() {
            println!(
                "  (encrypted database: log_anchor accepts the same --device-key-seed / \
                 --db-key flags and environment variables used here)"
            );
        }
    }
    Ok(())
}

fn write_readme(
    kit: &Path,
    bundle_file_name: &str,
    anchored: bool,
    clock: &ClockKit,
    kit_handoff: &KitHandoff,
    ots_anchors: &[KitOtsAnchor],
) -> Result<()> {
    // By state, derived from the proofs: a pending proof is in no Bitcoin
    // block and is not yet evidence of time, so it is never described as
    // tying anything to the blockchain.
    let attested = ots_anchors
        .iter()
        .filter(|a| a.attestation() == "bitcoin")
        .count();
    let ots_sentence = if ots_anchors.is_empty() {
        ""
    } else if attested == ots_anchors.len() {
        " OpenTimestamps proofs in `anchors/*.ots` attest Bitcoin blocks for digests named \
         in `CUSTODY_AND_CONTROL.md`; `VERIFICATION.md` shows the `ots` command and the \
         block to look up."
    } else if attested > 0 {
        " OpenTimestamps proofs in `anchors/*.ots` attest Bitcoin blocks for digests named \
         in `CUSTODY_AND_CONTROL.md`, except those it lists as pending (not yet in a Bitcoin \
         block), which are not yet evidence of time; `VERIFICATION.md` shows the `ots` \
         command and the block to look up."
    } else {
        " OpenTimestamps proofs in `anchors/*.ots` are pending (not yet in a Bitcoin block) \
         and are not yet evidence of time; `VERIFICATION.md` shows how to upgrade and check \
         them."
    };
    // Item 7 says what the custody record and the manifest say: the same
    // three ledger states, and "none recorded" only when that is the case.
    let mut clock_item = match clock.status {
        ClockLedgerStatus::SelfConsistent if !clock.records.is_empty() => {
            "7. `clock_provenance/` — the producing device's own clock measured against each \
             packaged token's time, as device-signed records (`clock-NNNN.json` beside the \
             verbatim signed bytes `clock-NNNN.payload.json`); `CUSTODY_AND_CONTROL.md` \
             \"Time source\" reads them and `VERIFICATION.md` step 3b checks them.\n"
                .to_string()
        }
        ClockLedgerStatus::SelfConsistent => {
            "7. `clock_provenance/` — absent: no packaged token has a clock-provenance record \
             that matches it in the producing database's (self-consistent) ledger.\n"
                .to_string()
        }
        ClockLedgerStatus::Failed => {
            "7. `clock_provenance/` — not packaged: the clock-provenance ledger did not verify \
             when the kit was assembled (`clock_provenance_ledger: \"verification failed\"` in \
             `MANIFEST.json`); see `CUSTODY_AND_CONTROL.md`.\n"
                .to_string()
        }
        ClockLedgerStatus::Absent => {
            "7. `clock_provenance/` — absent: the producing database holds no \
             clock-provenance record (`clock_provenance_ledger: \"absent\"` in \
             `MANIFEST.json`).\n"
                .to_string()
        }
    };
    if clock.withheld > 0 {
        clock_item.push_str(&format!(
            "   {} record(s) were left out because they bind a token other than the one \
             packaged; see `CUSTODY_AND_CONTROL.md`.\n",
            clock.withheld
        ));
    }
    let anchor_note = if anchored {
        "RFC 3161 timestamp tokens in `anchors/` fix this exact file in time; \
         `VERIFICATION.md` shows how to check them with openssl."
    } else {
        "NOTE: no timestamp token in this kit covers the evidence file itself — see the \
         warning in `VERIFICATION.md`."
    };
    let text = format!(
        "# SecuraCV court disclosure kit\n\
         \n\
         This directory is a self-contained disclosure package assembled by \
         `court_export`. Reading order:\n\
         \n\
         1. `SYSTEM_DESCRIPTION.md` — what produced this evidence and why its output \
         is accurate (the FRE 901(b)(9) / \"silent witness\" foundation).\n\
         2. `CUSTODY_AND_CONTROL.md` — the item, its digests, its authorization, and \
         its position in the signed, hash-chained receipt ledger.\n\
         3. `VERIFICATION.md` — steps any party can run with `sha256sum` and \
         `openssl` (plus `xxd`, `cut` and `date` for the clock records); no SecuraCV \
         software required for the trust-critical checks.{ots_sentence}\n\
         4. `CERTIFICATION_FRE_902_13.md` / `CERTIFICATION_FRE_902_14.md` — draft \
         self-authentication certifications for the person who performed the \
         verification to review, complete, and sign.\n\
         5. `evidence/{bundle}` — the evidence itself: the privacy-filtered event \
         artifact and its signed export receipt, exactly as exported.\n\
         6. `MANIFEST.json` — machine-readable list of every file here with its \
         SHA-256.\n\
         {clock_item}\
         8. `evidence/{handoff}` — the handoff sidecar: this disclosure's signed records, \
         for a downstream chain-of-custody system (`docs/handoff_sidecars.md`).\n\
         \n\
         {anchor_note}\n\
         \n\
         Under FRE 902(11), the proponent must give the adverse party reasonable \
         written notice of the intent to offer the record and make it available for \
         inspection — hand over this entire directory.\n\
         \n\
         The certifications are drafts prepared by software; review them with \
         counsel. Nothing in this kit is legal advice.\n",
        bundle = bundle_file_name,
        anchor_note = anchor_note,
        clock_item = clock_item,
        handoff = kit_handoff.file_name,
        ots_sentence = ots_sentence,
    );
    std::fs::write(kit.join("README.md"), text)?;
    Ok(())
}

fn write_system_description(kit: &Path) -> Result<()> {
    let text = format!(
        "# System description (for the record)\n\
         \n\
         Produced by SecuraCV witness-kernel version {version}. This document \
         describes, in plain language, the process that produced the evidence in \
         this kit — the foundation FRE 901(b)(9) asks for: evidence describing a \
         process or system and showing that it produces an accurate result.\n\
         \n\
         ## What the system records\n\
         \n\
         SecuraCV is witness infrastructure: it turns camera and sensor input into \
         semantic event records (for example, \"person present in zone A during a \
         ten-minute window\"). The exported artifact contains those event records \
         only. By construction it contains no video frames, no audio, no faces, no \
         license plates, and no biometric identifiers; event times are deliberately \
         coarsened to ten-minute buckets. These are structural properties of the \
         software (the recording pipeline has no code path that exports raw media \
         without a separate, quorum-authorized process), not configuration options.\n\
         \n\
         ## Why the records are accurate and tamper-evident\n\
         \n\
         1. **Append-only signed chain.** Every event record is appended to a \
         hash-chained ledger: each entry stores the SHA-256 hash of the previous \
         entry plus its own content, and is signed with the device's Ed25519 \
         private key. Altering, reordering, or deleting any interior record breaks \
         the chain arithmetic and the signatures, which the verification tools \
         detect.\n\
         2. **Signed export receipts.** Every disclosure (including this one) \
         appends a signed receipt to a second hash-chained ledger, recording what \
         was exported, when (to the ten-minute bucket), under what authorization, \
         and the SHA-256 hash of the exported artifact. The receipt for this \
         disclosure travels inside the evidence file itself.\n\
         3. **Independent timestamping.** The operator can anchor chain state and \
         exported files at public RFC 3161 Time Stamping Authorities. A timestamp \
         token is a countersignature by a third party over a SHA-256 hash: it \
         proves the hashed bytes existed no later than the token's time, on the \
         authority of a party that is not the device, the operator, or the vendor.\n\
         4. **Independent verification.** The hash and signature checks are \
         verifiable with standard tools (`sha256sum`, `openssl`); SecuraCV also \
         ships two independent verifier implementations (Rust and JavaScript) that \
         must agree, so no single implementation is trusted.\n\
         \n\
         ## Honest limits\n\
         \n\
         - \"Verified\" in this kit means: an Ed25519 signature checked against a \
         stated public key, and SHA-256 hashes recomputed and compared. It does not \
         mean any assessment of what the events depict.\n\
         - Event records are the output of detection software operating on sensor \
         input; the ruleset version that produced them is permanently recorded in \
         the receipt (`ruleset_hash`) so its documentation can be examined.\n\
         - Timestamp tokens bound timing from above (\"existed no later than\"); \
         records after the most recent anchor are bounded only by the device clock \
         and key.\n",
        version = env!("CARGO_PKG_VERSION"),
    );
    std::fs::write(kit.join("SYSTEM_DESCRIPTION.md"), text)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_custody_record(
    kit: &Path,
    bundle_file_name: &str,
    bundle_hex: &str,
    artifact_hash_hex: &str,
    entry_hash_hex: &str,
    device_key_hex: &str,
    ruleset_hash_hex: &str,
    created: &str,
    window_text: &str,
    event_count: usize,
    auth_label: &str,
    chain_position: i64,
    chain_length: i64,
    identity_verified: bool,
    anchors: &[KitAnchor],
    ots_anchors: &[KitOtsAnchor],
    clock: &ClockKit,
    disclosure_context: &str,
    kit_handoff: &KitHandoff,
) -> Result<()> {
    let time_source = time_source_section(anchors, clock);
    let identity = if identity_verified {
        "confirmed: the device public key was supplied out of band at packaging time \
         and the database's identity and the bundle's signer both sit in its lineage"
    } else {
        "NOT independently confirmed: the device public key was read from the database \
         under review, so every signature check below is self-consistent under the key \
         the database names — a key supplied out of band (`court_export --public-key`) \
         is what turns self-consistency into a confirmed identity"
    };
    let mut anchor_rows = String::new();
    if anchors.is_empty() && ots_anchors.is_empty() {
        anchor_rows.push_str("(none recorded)\n");
    } else {
        for a in anchors {
            let issuer = match (&a.signer_fingerprint, &a.signer_cn) {
                (Some(fp), cn) => format!(
                    "TSA certificate sha256:{}… ({})",
                    &fp[..16.min(fp.len())],
                    cn.as_deref().unwrap_or("no commonName")
                ),
                (None, _) => match a.signer_sid.as_deref() {
                    Some(sid) => format!(
                        "TSA (no certificate embedded; signer id {}…)",
                        &sid[..16.min(sid.len())]
                    ),
                    None => "TSA (identity not readable from the token)".to_string(),
                },
            };
            let declared = match &a.declared_tsa {
                Some(name) => format!("; declared TSA `{name}`"),
                None => String::new(),
            };
            anchor_rows.push_str(&format!(
                "- `anchors/{}` — subject `{}`, issued {} by {}; recorded URL {}{}{}\n",
                a.file_name,
                a.subject,
                a.gen_time,
                issuer,
                a.tsa_url,
                declared,
                match a.covers {
                    Covers::BundleBytes => " — **covers the evidence file's exact bytes**",
                    Covers::ReceiptEntry => {
                        " — **covers this disclosure's export receipt (entry hash above)**"
                    }
                    Covers::ChainHead => "",
                }
            ));
        }
        // OpenTimestamps proofs: "attests", never "confirmed" — the kit
        // records the height only; the reader compares the merkle root with
        // a header from a source they trust.
        for o in ots_anchors {
            anchor_rows.push_str(&ots_custody_row(o));
        }
    }
    let text = format!(
        "# Custody and control record\n\
         \n\
         Rendered from the signed, hash-chained ledgers of the producing device. \
         The receipt described here is embedded, signed, inside the evidence file; \
         this document is a human-readable rendering, not a separate authority.\n\
         \n\
         ## Item\n\
         \n\
         | Field | Value |\n\
         |---|---|\n\
         | Evidence file | `evidence/{bundle}` |\n\
         | SHA-256 (whole file) | `{bundle_hex}` |\n\
         | SHA-256 (event artifact, as committed in the receipt) | `{artifact}` |\n\
         | Event records disclosed | {events} |\n\
         | Disclosure window | {window} |\n\
         \n\
         ## Creation and authorization\n\
         \n\
         | Field | Value |\n\
         |---|---|\n\
         | Export created (10-minute bucket) | {created} |\n\
         | Authorization | {auth} |\n\
         | Ruleset in force (hash) | `{ruleset}` |\n\
         | Device public key (Ed25519) | `{device_key}` |\n\
         | Device identity | {identity} |\n\
         \n\
         {disclosure_context}\
         ## Chain of custody (digital)\n\
         \n\
         | Field | Value |\n\
         |---|---|\n\
         | Export receipt entry hash | `{entry_hash}` |\n\
         | Position in signed export-receipt chain | {pos} of {len} |\n\
         \n\
         The export receipt is hash-linked to every receipt before it and signed by \
         the device key; the chain re-derivation performed at packaging time \
         confirmed the stored bytes reproduce this entry hash. Full-chain \
         verification is available to any party via `log_verify` (see \
         `VERIFICATION.md`).\n\
         \n\
         ## Handoff sidecar\n\
         \n\
         `evidence/{handoff_file}` ({handoff_source}) carries the device-signed rows this \
         disclosure left, verbatim, so a downstream chain-of-custody system can check them \
         apart from this kit. It is a carrier: the sidecar itself is unsigned; every fact it \
         vouches for is in a signed row it embeds, or is labeled declared. Recipient binding: \
         {handoff_binding}.\n\
         \n\
         ## Independent timestamp anchors\n\
         \n\
         {anchors}\n\
         \n\
         ## Time source\n\
         \n\
         {time_source}\
         \n\
         ## Handling\n\
         \n\
         Digital custody transfers by hash, not by possession: any recipient \
         re-computes the SHA-256 of `evidence/{bundle}` and compares it to the \
         value above. A match means the evidence is bit-for-bit the item this \
         record describes, regardless of how many hands the files passed through.\n",
        bundle = bundle_file_name,
        bundle_hex = bundle_hex,
        artifact = artifact_hash_hex,
        events = event_count,
        window = window_text,
        created = created,
        auth = auth_label,
        ruleset = ruleset_hash_hex,
        device_key = device_key_hex,
        identity = identity,
        entry_hash = entry_hash_hex,
        pos = chain_position,
        len = chain_length,
        anchors = anchor_rows,
        time_source = time_source,
        disclosure_context = disclosure_context,
        handoff_file = kit_handoff.file_name,
        handoff_source = kit_handoff.source,
        handoff_binding = handoff::binding_str(kit_handoff.binding),
    );
    std::fs::write(kit.join("CUSTODY_AND_CONTROL.md"), text)?;
    Ok(())
}

/// The custody record's "Time source" section: what the device's clock read
/// against each packaged token, from the device-signed clock-provenance
/// records, and the honest statement of what that does and does not add.
fn time_source_section(anchors: &[KitAnchor], clock: &ClockKit) -> String {
    let mut out = String::new();
    out.push_str(
        "Event times in the evidence are 10-minute buckets stamped by the producing \
         device's own clock. The device measures that clock against every RFC 3161 token \
         it stores — `witnessd` seals one device-signed, hash-chained clock-provenance \
         record per anchor row: the token's hash, the device's bucket at observation, and \
         (when the row appeared between two polls of a running daemon) the whole-second \
         offset `device clock − genTime` with the poll gap that bounds how old the row \
         could have been. The records are a statement about the clock that stamped the \
         evidence, not about any event: an event's bucket under a device offset is the \
         same width shifted — a bias correction adds no precision.\n\n",
    );
    out.push_str(&format!(
        "Clock-provenance ledger: **{}**",
        clock.status.as_str()
    ));
    match clock.status {
        ClockLedgerStatus::Absent => out.push_str(
            " — the producing database holds no clock-provenance record (anchored before \
             the ledger existed, or the daemon was not running to observe the rows).\n",
        ),
        ClockLedgerStatus::Failed => out.push_str(
            " — the ledger's hash chain or device signatures did not verify at packaging \
             time, so no record is packaged and nothing below is asserted.\n",
        ),
        ClockLedgerStatus::SelfConsistent => out.push_str(
            " (hash chain and device signatures check under the device key lineage this \
             kit was assembled under; the identity of that lineage is the \
             \"Device identity\" row above).\n",
        ),
    }
    if clock.withheld > 0 {
        out.push_str(&format!(
            "\n{} clock-provenance record(s) bind a token other than the one packaged here (the \
             stored token was replaced after the device bound the original) and were left out; \
             `log_anchor verify` on the producing database names them.\n",
            clock.withheld
        ));
    }
    if clock.records.is_empty() {
        if clock.status == ClockLedgerStatus::SelfConsistent {
            out.push_str("\nNo packaged token has a clock-provenance record that matches it.\n");
        }
        return out;
    }
    out.push('\n');
    for c in &clock.records {
        let anchor = &anchors[c.anchor_index];
        let reading = match (c.observed_offset_s, c.poll_gap_s) {
            (Some(offset), Some(gap)) => {
                // A delayed import's positive offset is not a clock reading
                // (the same rule `log_anchor verify` applies): no band.
                let delayed = c
                    .lag_s
                    .is_some_and(|lag| lag > clock_provenance::PROMPT_LAG_MAX_S);
                let band = if delayed && offset >= 0 {
                    ""
                } else if i64::from(offset).abs() > clock_provenance::ONE_BUCKET_S {
                    " (beyond one bucket (600 s))"
                } else {
                    " (within one bucket (600 s))"
                };
                let lag = match c.lag_s {
                    Some(lag) if lag > clock_provenance::PROMPT_LAG_MAX_S && offset >= 0 => {
                        format!(
                            "; the row was {} (a delayed import), so a positive offset is not a \
                             clock reading and is not evaluated",
                            clock_provenance::stored_text(lag)
                        )
                    }
                    Some(lag) => format!("; the row was {}", clock_provenance::stored_text(lag)),
                    None => String::new(),
                };
                format!(
                    "device clock {} from the token's time, the row first seen within {gap} s of \
                     its storage{band}{lag}",
                    clock_provenance::format_offset(offset)
                )
            }
            _ => "binding only: the row was already present at the first poll of a daemon \
                  process, or was first seen more than 3600 s after the previous completed \
                  poll, so its age was unbounded and no offset was measured"
                .to_string(),
        };
        out.push_str(&format!(
            "- `clock_provenance/{}` (record #{}) binds `anchors/{}` by SHA-256 \
             `{}`: {}.\n",
            c.file_name, c.record_id, anchor.file_name, anchor.token_sha256, reading
        ));
    }
    out.push_str(
        "\nA positive offset means the device clock read ahead of the TSA's; an offset at \
         ±3600 s is a clamp bound (\"at least this far\"), not a measurement. The tokens \
         fix the ledger states in time; the records say what the device's clock read when \
         it saw each token — nothing more.\n",
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn write_verification(
    kit: &Path,
    bundle_file_name: &str,
    bundle_hex: &str,
    entry_hash_hex: &str,
    receipt_anchored: bool,
    device_key_hex: &str,
    anchors: &[KitAnchor],
    ots_anchors: &[KitOtsAnchor],
    clock: &ClockKit,
    kit_handoff: &KitHandoff,
) -> Result<()> {
    let clock_steps = clock_verification_steps(anchors, clock, device_key_hex);
    let ots_steps = ots_verification_steps(ots_anchors);
    let ots_intro = if ots_anchors.is_empty() {
        ""
    } else {
        " The optional OpenTimestamps check in step 3 also needs the open-source `ots` \
         client (`pip install opentimestamps-client`) and a Bitcoin node or block explorer \
         you trust."
    };
    let mut anchor_steps = String::new();
    let covering: Vec<&KitAnchor> = anchors
        .iter()
        .filter(|a| a.covers == Covers::BundleBytes)
        .collect();
    if covering.is_empty() {
        anchor_steps.push_str(
            "**No timestamp token in this kit covers the evidence file itself.** The \
             chain-head tokens under `anchors/` (if any) fix the producing device's \
             ledger state in time, but verifying them against this evidence requires \
             the SecuraCV tooling path in step 4. Timing for the evidence file \
             otherwise rests on the device's own clock and key.\n",
        );
        if receipt_anchored {
            anchor_steps.push_str(
                "A token over this disclosure's export receipt is present below; it fixes \
                 the signed receipt, not the file bytes.\n",
            );
        }
    } else {
        for a in &covering {
            anchor_steps.push_str(&format!(
                "```sh\n\
                 # Token issued {} by {}\n\
                 openssl ts -verify -digest {} -in anchors/{} -token_in -CAfile <tsa-ca.pem>\n\
                 ```\n\
                 A `Verification: OK` result is the TSA's countersignature that these \
                 exact bytes existed no later than the token's time. Obtain \
                 `<tsa-ca.pem>` from the TSA's published CA certificate, not from this \
                 kit. The files under `anchors/` are bare DER TimeStampTokens (the token \
                 each TSA response carried), which is why `-token_in` is required; a \
                 full TimeStampResp file (`.tsr`, as a TSA returns it) is verified \
                 without that flag.\n\n",
                a.gen_time, a.tsa_url, bundle_hex, a.file_name
            ));
        }
    }
    for a in anchors.iter().filter(|a| a.covers == Covers::ReceiptEntry) {
        anchor_steps.push_str(&format!(
            "```sh\n\
             # Token issued {} over this disclosure's signed export receipt (its entry hash)\n\
             openssl ts -verify -digest {} -in anchors/{} -token_in -CAfile <tsa-ca.pem>\n\
             ```\n\
             The digest is the export receipt's entry hash printed in \
             `CUSTODY_AND_CONTROL.md`: SHA-256 over the receipt's chain link (`prev_hash`) \
             followed by the receipt JSON, both embedded, signed, in `evidence/{}`. \
             `court_export` recomputed it from the evidence file alone when it assembled \
             this kit (`verify_export_bundle`), and anyone can repeat that recomputation \
             from the evidence file with the open-source SecuraCV offline viewer or the \
             `witness_kernel` library — no producing database is involved (the \
             database-side tools in step 4 are a separate, deeper check). This token fixes \
             the receipt (and the artifact hash it commits to) in time; the evidence file's \
             own bytes are covered only by a bundle-bytes token.\n\n",
            a.gen_time, entry_hash_hex, a.file_name, bundle_file_name
        ));
    }
    let text = format!(
        "# Verification instructions\n\
         \n\
         Steps 1-3 need only `sha256sum` and `openssl` (step 3b also `xxd`, `cut` and \
         `date`) — no SecuraCV software.{ots_intro}\n\
         \n\
         ## 1. Confirm the manifest\n\
         \n\
         For every file listed in `MANIFEST.json`, recompute and compare:\n\
         \n\
         ```sh\n\
         sha256sum evidence/{bundle}\n\
         # expect: {bundle_hex}\n\
         sha256sum evidence/{handoff}   # expect: {handoff_sha}\n\
         ```\n\
         \n\
         ## 2. Confirm the evidence digest\n\
         \n\
         The SHA-256 above is the identity of the evidence. If it matches, the file \
         is bit-for-bit the item described in `CUSTODY_AND_CONTROL.md`.\n\
         \n\
         ## 3. Verify the timestamp anchors\n\
         \n\
         {anchor_steps}\
         Each `token_sha256` in the handoff sidecar equals one line printed by \
         `sha256sum anchors/*.der`.\n\
         {ots_steps}\
         \n\
         ## 3b. Verify the clock-provenance records\n\
         \n\
         {clock_steps}\
         \n\
         ## 4. Deeper verification (optional, SecuraCV tooling)\n\
         \n\
         The evidence file carries its signed export receipt and the device \
         public key, so the open-source SecuraCV tools can re-check the receipt \
         signature, the artifact hash, and every ledger end to end. These checks \
         run at the PRODUCING side — they need the producing database, which is \
         not part of this kit: `export_verify` cross-checks the bundle against \
         that database, and `log_verify` re-derives its chains. A bundle-only \
         recheck (receipt signature, entry hash, artifact hash) needs no database \
         at all: the offline viewer's export-bundle mode or the library's \
         verify_export_bundle. A party without \
         database access relies on steps 1-3 (which are the trust-critical \
         checks) or requests supervised verification. Two independent verifier \
         implementations (Rust and JavaScript) exist so no single \
         implementation needs to be trusted.\n\
         \n\
         The handoff sidecar's embedded records check apart from the database:\n\
         \n\
         ```sh\n\
         handoff_sidecar verify --file evidence/{bundle} --sidecar evidence/{handoff} \
         --anchors-dir anchors --public-key-file <device.pub> [--ca <tsa-ca.pem>]\n\
         ```\n\
         \n\
         or the shell recipe in docs/handoff_sidecars.md (sha256sum, openssl >= 3.0, jq).\n",
        bundle = bundle_file_name,
        bundle_hex = bundle_hex,
        anchor_steps = anchor_steps,
        clock_steps = clock_steps,
        handoff = kit_handoff.file_name,
        handoff_sha = kit_handoff.sha256,
        ots_steps = ots_steps,
        ots_intro = ots_intro,
    );
    std::fs::write(kit.join("VERIFICATION.md"), text)?;
    Ok(())
}

/// One custody-record row for a packaged OpenTimestamps proof:
/// "attests", never "confirmed" — the kit records the height only; the
/// reader compares the merkle root with a header from a source they trust.
fn ots_custody_row(o: &KitOtsAnchor) -> String {
    let state = match (o.height(), &o.merkle_root_display) {
        (Some(h), Some(root)) => format!(
            "attests Bitcoin block {h} (merkle root {root} — check it against a header from a \
             source you trust; this kit records the height only)"
        ),
        _ if !o.pending_uris.is_empty() => format!(
            "pending (not yet in a Bitcoin block) at {}",
            o.pending_uris.join(", ")
        ),
        _ => "no Bitcoin or pending attestation".to_string(),
    };
    format!(
        "- `anchors/{}` — subject `{}`, OpenTimestamps proof via {}; {state}{}\n",
        o.file_name,
        o.subject,
        o.calendar_url,
        match o.covers {
            Covers::BundleBytes => " — **covers the evidence file's exact bytes**",
            Covers::ReceiptEntry => {
                " — **covers this disclosure's export receipt (entry hash above)**"
            }
            Covers::ChainHead => "",
        }
    )
}

/// Step 3's optional OpenTimestamps subsection: per proof, the `ots`
/// commands and the block to look up — "attests", never "confirmed".
fn ots_verification_steps(ots_anchors: &[KitOtsAnchor]) -> String {
    if ots_anchors.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n### OpenTimestamps proofs (optional)\n\n");
    for o in ots_anchors {
        let over = match o.covers {
            Covers::BundleBytes => "the evidence file",
            Covers::ReceiptEntry => "this disclosure's export receipt entry",
            Covers::ChainHead => "the producing device's chain head",
        };
        match (o.height(), &o.merkle_root_display) {
            (Some(h), Some(root)) => out.push_str(&format!(
                "```sh\n\
                 # OpenTimestamps proof over {over} — attests Bitcoin block {h}\n\
                 ots info anchors/{file}\n\
                 ots --no-bitcoin verify -d {digest} anchors/{file}\n\
                 #   prints: To verify manually, check that Bitcoin block {h} has merkleroot {root}\n\
                 #   (without a Bitcoin node the run ends in failure: nothing has been checked yet)\n\
                 ```\n\
                 Compare that merkle root with block {h}'s merkle root from a Bitcoin node you \
                 run (`bitcoin-cli getblockheader $(bitcoin-cli getblockhash {h})`, field \
                 `merkleroot`) or a block explorer you trust; it must read `{root}`. With a node \
                 configured, `ots verify -d {digest} anchors/{file}` prints `Success! Bitcoin \
                 block {h} attests existence as of <date>`. A match shows that these exact bytes \
                 existed before block {h} was mined; it says nothing about who made them. Bitcoin \
                 fixes time only to roughly the block interval, and block times are set by miners \
                 within consensus bounds, not read from a reference clock. The calendar that \
                 relayed the commitment is a public service with no identity or accreditation; \
                 once the Bitcoin path exists it needs no trust. Looking a block up on a public \
                 explorer tells that explorer which block you are interested in.\n\n",
                file = o.file_name,
                digest = o.digest_hex,
            )),
            _ => out.push_str(&format!(
                "```sh\n\
                 # OpenTimestamps proof over {over} — pending\n\
                 ots info anchors/{file}\n\
                 ```\n\
                 This proof is pending (not yet in a Bitcoin block): it shows only that the \
                 calendar at `{uri}` received a commitment. `ots upgrade anchors/{file}` fetches \
                 its Bitcoin path once the calendar has committed it (this contacts the \
                 calendar). Until then it is not evidence of time.\n\n",
                file = o.file_name,
                uri = o.pending_uris.first().map(String::as_str).unwrap_or(&o.calendar_url),
            )),
        }
    }
    out
}

/// Step 3b: every stored fact of a packaged clock-provenance record
/// re-derived with `sha256sum`, `xxd`, `cut` and `openssl` (3.x, for
/// `pkeyutl -rawin`), plus `date` to turn the TSA's time into epoch seconds.
/// Every hex value is written into the commands as a literal, so no JSON
/// parser is needed, and the commands run in any POSIX `sh`. The verifying
/// key is the device public key the custody record and the evidence bundle
/// name, never a key read from the file being checked.
fn clock_verification_steps(
    anchors: &[KitAnchor],
    clock: &ClockKit,
    device_key_hex: &str,
) -> String {
    let mut out = String::new();
    match clock.status {
        ClockLedgerStatus::Absent => {
            out.push_str(
                "No clock-provenance record is packaged: the producing database holds none \
                 (`clock_provenance_ledger: \"absent\"` in the manifest).\n",
            );
            return out;
        }
        ClockLedgerStatus::Failed => {
            out.push_str(
                "**The clock-provenance ledger did not verify at packaging time**, so no record \
                 is packaged (`clock_provenance_ledger: \"verification failed\"` in the \
                 manifest). The tokens above stand on their own; nothing is asserted about \
                 the device's clock.\n",
            );
            return out;
        }
        ClockLedgerStatus::SelfConsistent if clock.records.is_empty() => {
            out.push_str(
                "The producing database's clock-provenance ledger is self-consistent, but no \
                 packaged token has a record in it that matches it.\n",
            );
            return out;
        }
        ClockLedgerStatus::SelfConsistent => {}
    }
    let clamp = witness_kernel::CLOCK_PROVENANCE_CLAMP_S as i32;
    out.push_str(&format!(
        "Each `clock_provenance/clock-NNNN.json` describes one device-signed record whose \
         exact signed bytes are `clock-NNNN.payload.json`. The record binds a token by hash \
         and states what the producing device's clock read when it first saw that token \
         (`observed_offset_s`, whole seconds, positive = device ahead of the TSA; `null` = \
         binding only). Every fact is re-derivable here with `sha256sum`, `xxd`, `cut`, \
         `openssl` (3.x) and `date`; every value the commands need is written into them.\n\n\
         The verifying key in the commands is the device public key \
         (`{device_key_hex}`). Compare it with the \"Device public key\" row of \
         `CUSTODY_AND_CONTROL.md` and with `device_public_key` inside the evidence file, \
         whose SHA-256 step 1 checked: that ties each clock record to the key that signed \
         the evidence.\n\n"
    ));
    for c in &clock.records {
        let anchor = &anchors[c.anchor_index];
        let tok = &anchor.file_name;
        let payload = &c.payload_file_name;
        let s0 = c.bucket_start;
        let s1 = c.bucket_start + 600;
        let step2 = match c.observed_offset_s {
            None => "#    2. binding only: the record carries no measurement, so step 2 does not apply;\n\
                     #       steps 1 and 3-5 do\n"
                .to_string(),
            Some(o) if o >= clamp => format!(
                "openssl ts -reply -in anchors/{tok} -token_in -text | grep 'Time stamp'\n\
                 #    2. genTime; G=$(date -u -d '<Time stamp>' +%s). The offset +{clamp} is the\n\
                 #       clamp bound: the device read at least G + {clamp}, so check only that\n\
                 #       {s1} > G + {clamp} (the record's bucket ends after that bound)\n"
            ),
            Some(o) if o <= -clamp => format!(
                "openssl ts -reply -in anchors/{tok} -token_in -text | grep 'Time stamp'\n\
                 #    2. genTime; G=$(date -u -d '<Time stamp>' +%s). The offset -{clamp} is the\n\
                 #       clamp bound: the device read at most G - {clamp}, so check only that\n\
                 #       {s0} <= G - {clamp} (the record's bucket starts at or before that bound)\n"
            ),
            Some(o) => format!(
                "openssl ts -reply -in anchors/{tok} -token_in -text | grep 'Time stamp'\n\
                 #    2. genTime; G=$(date -u -d '<Time stamp>' +%s). G + ({o}) is what the device\n\
                 #       clock read, and must lie in [{s0}, {s1}) (the record's time_bucket)\n"
            ),
        };
        let (key_hex, key_note) = match c.signer_hex.as_deref() {
            Some(k) if k == device_key_hex => (
                device_key_hex.to_string(),
                "#    5. expect: Signature Verified Successfully — Ed25519 under the device public\n\
                 #       key named above\n"
                    .to_string(),
            ),
            Some(k) => (
                k.to_string(),
                format!(
                    "#    5. expect: Signature Verified Successfully. NOTE: this record verifies under\n\
                     #       {k},\n\
                     #       a key in the device's key lineage that is NOT the device public key\n\
                     #       named above (the key was rotated). That the two belong to one device\n\
                     #       is checked only at the producing side (`log_verify` on the producing\n\
                     #       database); steps 1-5 here do not establish it.\n"
                ),
            ),
            None => (
                device_key_hex.to_string(),
                "#    5. expect: Signature Verified Successfully under the device public key\n"
                    .to_string(),
            ),
        };
        out.push_str(&format!(
            "```sh\n\
             # Record #{id}: anchors/{tok} <-> clock_provenance/{payload}\n\
             sha256sum anchors/{tok}\n\
             #    1. equals \"token_sha256\" in clock_provenance/{payload}\n\
             {step2}\
             {{ printf %s {prev} | xxd -r -p; cat clock_provenance/{payload}; }} | sha256sum | cut -d' ' -f1 > entry.hex\n\
             cat entry.hex\n\
             #    3. must print {entry}\n\
             #       (\"entry_hash\": SHA-256 over prev_hash || the payload bytes)\n\
             {{ printf '\\040\\000\\000\\000{domain}'; xxd -r -p entry.hex; }} | sha256sum | cut -d' ' -f1 | xxd -r -p > msg.bin\n\
             #    4. the signed message: SHA-256(u32le(32) || domain || entry_hash)\n\
             {{ printf '\\060\\052\\060\\005\\006\\003\\053\\145\\160\\003\\041\\000'; printf %s {key} | xxd -r -p; }} | openssl pkey -pubin -inform DER -out device.pem\n\
             printf %s {sig} | xxd -r -p > sig.bin\n\
             openssl pkeyutl -verify -pubin -inkey device.pem -rawin -in msg.bin -sigfile sig.bin\n\
             {key_note}\
             ```\n\n",
            id = c.record_id,
            prev = c.prev_hash_hex,
            entry = c.entry_hash_hex,
            domain = DOMAIN_CLOCK_PROVENANCE,
            key = key_hex,
            sig = c.signature_hex,
        ));
    }
    out.push_str(
        "Each record's `prev_hash` is the previous record's `entry_hash` (the first record's \
         is 32 zero bytes), so a kit that packages consecutive records lets you check the \
         chain link too; the ledger's full chain is checked at the producing side by \
         `log_verify` and `log_anchor verify`. Limits: a record says what the device's clock \
         read at the time of an anchoring act the TSA fixed to the second — it says nothing \
         about when any event happened (the evidence's 10-minute buckets stay 10-minute \
         buckets), and the kit packages only the records of the tokens it packages; the \
         `clock_provenance_head` anchors that fix the ledger itself in time stay in the \
         producing database.\n",
    );
    out
}

fn write_certifications(
    kit: &Path,
    bundle_file_name: &str,
    bundle_hex: &str,
    artifact_hash_hex: &str,
) -> Result<()> {
    let c13 = format!(
        "# Draft certification — FRE 902(13)\n\
         ## Certification of a record generated by an electronic process or system\n\
         \n\
         > DRAFT prepared by software for review by the certifier and counsel.\n\
         \n\
         I, [NAME], declare as follows:\n\
         \n\
         1. I am [ROLE — e.g., the owner and operator of the SecuraCV witness \
         system that produced the attached record]. I am familiar with how the \
         system records, stores, and exports event records, and with the process \
         described in the accompanying System Description.\n\
         2. The file `evidence/{bundle}` was generated by that system's electronic \
         process, which produces an accurate result: every record is signed and \
         hash-chained at creation, and every export is recorded in a signed \
         receipt embedded in the exported file itself.\n\
         3. The record was produced in the ordinary operation of the system, by a \
         process described in `SYSTEM_DESCRIPTION.md`, which I reviewed and which \
         accurately describes the system as operated.\n\
         4. I verified the record as described in `VERIFICATION.md` on [DATE], \
         and the checks succeeded.\n\
         \n\
         I declare under penalty of perjury that the foregoing is true and \
         correct. Executed on [DATE].\n\
         \n\
         [SIGNATURE]\n\
         [NAME, PRINTED]\n",
        bundle = bundle_file_name,
    );
    let c14 = format!(
        "# Draft certification — FRE 902(14)\n\
         ## Certification of data copied from an electronic device, storage medium, or file\n\
         \n\
         > DRAFT prepared by software for review by the certifier and counsel.\n\
         \n\
         I, [NAME], declare as follows:\n\
         \n\
         1. I am [ROLE]. I am familiar with the process of digital identification \
         described below and performed the verification personally.\n\
         2. The file `evidence/{bundle}` is a true and accurate copy of the export \
         produced by the SecuraCV witness system, authenticated by a process of \
         digital identification: I computed the SHA-256 hash value of the copy and \
         compared it to the hash value of the original export.\n\
         3. The SHA-256 hash value of the file is:\n\
         \n\
         `{bundle_hex}`\n\
         \n\
         and the SHA-256 hash value of the event artifact committed in the \
         export's signed receipt is:\n\
         \n\
         `{artifact}`\n\
         \n\
         The values matched. SHA-256 is an industry-standard cryptographic hash \
         function; two files with the same SHA-256 value are identical for all \
         practical purposes.\n\
         4. The verification steps and their results are recorded in \
         `VERIFICATION.md`, performed on [DATE].\n\
         \n\
         I declare under penalty of perjury that the foregoing is true and \
         correct. Executed on [DATE].\n\
         \n\
         [SIGNATURE]\n\
         [NAME, PRINTED]\n",
        bundle = bundle_file_name,
        bundle_hex = bundle_hex,
        artifact = artifact_hash_hex,
    );
    std::fs::write(kit.join("CERTIFICATION_FRE_902_13.md"), c13)?;
    std::fs::write(kit.join("CERTIFICATION_FRE_902_14.md"), c14)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_manifest(
    kit: &Path,
    bundle_file_name: &str,
    sidecar_name: Option<&str>,
    bundle_hex: &str,
    artifact_hash_hex: &str,
    entry_hash_hex: &str,
    device_key_hex: &str,
    auth_mode: Option<ExportAuthMode>,
    anchored: bool,
    receipt_anchored: bool,
    identity_verified: bool,
    anchors: &[KitAnchor],
    ots_anchors: &[KitOtsAnchor],
    clock: &ClockKit,
    receipt: &witness_kernel::ExportReceipt,
    kit_handoff: &KitHandoff,
) -> Result<()> {
    // Enumerate every file the kit contains (the manifest itself excluded) and
    // hash the bytes actually on disk — the manifest attests the kit as built.
    let mut files = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    for name in [
        "README.md",
        "SYSTEM_DESCRIPTION.md",
        "CUSTODY_AND_CONTROL.md",
        "VERIFICATION.md",
        "CERTIFICATION_FRE_902_13.md",
        "CERTIFICATION_FRE_902_14.md",
    ] {
        paths.push(kit.join(name));
    }
    paths.push(kit.join("evidence").join(bundle_file_name));
    if let Some(name) = sidecar_name {
        paths.push(kit.join("evidence").join(name));
    }
    paths.push(kit.join("evidence").join(&kit_handoff.file_name));
    for a in anchors {
        paths.push(kit.join("anchors").join(&a.file_name));
    }
    for o in ots_anchors {
        paths.push(kit.join("anchors").join(&o.file_name));
    }
    for c in &clock.records {
        paths.push(kit.join("clock_provenance").join(&c.file_name));
        paths.push(kit.join("clock_provenance").join(&c.payload_file_name));
    }
    for path in paths {
        let bytes = std::fs::read(&path)?;
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let rel = path
            .strip_prefix(kit)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        files.push(serde_json::json!({
            "path": rel,
            "sha256": hex::encode(digest),
            "bytes": bytes.len(),
        }));
    }
    let manifest = serde_json::json!({
        "format": "securacv-court-kit:v1",
        "created_bucket_start": witness_kernel::TimeBucket::now_10min()?.start_epoch_s,
        "tool_version": env!("CARGO_PKG_VERSION"),
        "evidence": {
            "file": format!("evidence/{}", bundle_file_name),
            "sha256": bundle_hex,
            "artifact_hash": artifact_hash_hex,
            "receipt_entry_hash": entry_hash_hex,
            "device_public_key": device_key_hex,
            "auth_mode": auth_mode,
            "context": receipt.context.as_ref().map(|c| serde_json::json!({
                "operator": c.operator.as_ref().map(|op| serde_json::json!({
                    "requester_name": op.requester_name,
                    "reason_code": op.reason_code,
                    "case_ref": op.case_ref,
                    "requester_key": op.requester_key,
                })),
                "recipient_commitment": c.recipient_commitment.map(hex::encode),
            })),
            "authorizing_receipt": receipt.authorizing_receipt.map(hex::encode),
        },
        "handoff": {
            "file": format!("evidence/{}", kit_handoff.file_name),
            "sha256": kit_handoff.sha256,
            "source": kit_handoff.source,
            "pairing": handoff::pairing_name(kit_handoff.pairing),
            "recipient_binding": handoff::binding_str(kit_handoff.binding),
        },
        "identity_verified": identity_verified,
        "anchored": anchored,
        "anchor_count": anchors.len(),
        "receipt_anchored": receipt_anchored,
        "anchors": anchors
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let record = clock.records.iter().find(|c| c.anchor_index == i).map(|c| {
                    serde_json::json!({
                        "file": format!("clock_provenance/{}", c.file_name),
                        "payload_file": format!("clock_provenance/{}", c.payload_file_name),
                        "record_id": c.record_id,
                        "observed_offset_s": c.observed_offset_s,
                        "poll_gap_s": c.poll_gap_s,
                        "binding_only": c.observed_offset_s.is_none(),
                        // false: the record verifies under another key of
                        // the device's lineage (a rotation), which the kit
                        // alone cannot tie to the device key.
                        "signer_is_device_key": c.signer_hex.as_deref().map(|k| k == device_key_hex),
                    })
                });
                serde_json::json!({
                    "file": format!("anchors/{}", a.file_name),
                    "subject": a.subject,
                    "covers": a.covers.as_str(),
                    "tsa": {
                        "declared_name": a.declared_tsa,
                        "signer_cert_sha256": a.signer_fingerprint,
                    },
                    "clock_provenance": record,
                })
            })
            .collect::<Vec<_>>(),
        "clock_provenance_ledger": clock.status.as_str(),
        // OpenTimestamps proofs: additive keys, always present. `anchors[]`,
        // `anchor_count`, `anchored` and `receipt_anchored` stay RFC 3161
        // only. "bitcoin" means the proof attests a Bitcoin block, not that
        // anything was confirmed against a header.
        "ots_anchor_count": ots_anchors.len(),
        "ots_bundle_attestation": ots_strongest(ots_anchors, Covers::BundleBytes),
        "ots_receipt_attestation": ots_strongest(ots_anchors, Covers::ReceiptEntry),
        "ots_anchors": ots_anchors
            .iter()
            .map(|o| {
                serde_json::json!({
                    "file": format!("anchors/{}", o.file_name),
                    "subject": o.subject,
                    "covers": o.covers.as_str(),
                    "calendar_url": o.calendar_url,
                    "attestation": o.attestation(),
                    "bitcoin_height": o.height(),
                    "merkle_root": o.merkle_root_display,
                    "pending_uris": o.pending_uris,
                })
            })
            .collect::<Vec<_>>(),
        "files": files,
    });
    std::fs::write(
        kit.join("MANIFEST.json"),
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kit_ots_from(file: &str, covers: Covers) -> KitOtsAnchor {
        let bytes = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/ots")
                .join(file),
        )
        .unwrap();
        let proof = ots::Proof::parse(&bytes).unwrap();
        let merkle_root_display = proof
            .leaves()
            .into_iter()
            .filter_map(|l| match l.attestation {
                ots::Attestation::Bitcoin { height } => Some((height, l.msg)),
                _ => None,
            })
            .min_by_key(|(h, _)| *h)
            .map(|(_, m)| ots::display_hex(&m));
        KitOtsAnchor {
            file_name: "ots-0007-digest.ots".to_string(),
            subject: "digest".to_string(),
            digest_hex: hex::encode(proof.digest),
            covers,
            calendar_url: "https://alice.btc.calendar.opentimestamps.org".to_string(),
            state: proof.state(),
            merkle_root_display,
            pending_uris: proof.pending_leaves().into_iter().map(|(u, _)| u).collect(),
        }
    }

    #[test]
    fn attests_rendering_text() {
        let o = kit_ots_from("bitcoin.ots", Covers::BundleBytes);
        assert_eq!(o.attestation(), "bitcoin");
        let row = ots_custody_row(&o);
        assert!(
            row.starts_with(
                "- `anchors/ots-0007-digest.ots` — subject `digest`, OpenTimestamps proof via \
                 https://alice.btc.calendar.opentimestamps.org; attests Bitcoin block 449397 \
                 (merkle root 18f21f7933f1fcf0bd7648bcdc9032986988c32f44cd4e60a31dbcd6a0a8177c — \
                 check it against a header from a source you trust; this kit records the height \
                 only) — **covers the evidence file's exact bytes**"
            ),
            "{row}"
        );
        let steps = ots_verification_steps(&[o]);
        assert!(steps.contains("### OpenTimestamps proofs (optional)"));
        assert!(steps.contains(
            "ots --no-bitcoin verify -d 6fd9c1c4f096b77e6d4457bac1c7f51010d318db483f2868d3795843f098d378 anchors/ots-0007-digest.ots"
        ));
        assert!(steps.contains(
            "#   prints: To verify manually, check that Bitcoin block 449397 has merkleroot 18f21f7933f1fcf0bd7648bcdc9032986988c32f44cd4e60a31dbcd6a0a8177c"
        ));
        let pending = kit_ots_from("pending-bob.ots", Covers::ChainHead);
        let prow = ots_custody_row(&pending);
        assert!(prow.contains(
            "; pending (not yet in a Bitcoin block) at https://bob.btc.calendar.opentimestamps.org\n"
        ), "{prow}");
        let psteps = ots_verification_steps(&[pending]);
        assert!(psteps.contains("This proof is pending (not yet in a Bitcoin block)"));
        // Kit text never claims a confirmation or a verification it did not run.
        for text in [&row, &steps, &prow, &psteps] {
            let lower = text.to_lowercase();
            assert!(!lower.contains("confirmed"), "{text}");
            assert!(!lower.contains("verified"), "{text}");
        }
    }
}
