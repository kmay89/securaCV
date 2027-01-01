//! log_verify - External verifier for PWK sealed log integrity
//!
//! This tool verifies:
//! - The sealed event log is hash-chained (tamper-evident)
//! - The break-glass receipt log is hash-chained (tamper-evident)
//! - The export receipt log is hash-chained (tamper-evident)
//! - Each entry is signed by the device key (Ed25519)
//! - Checkpoints preserve verifiability across retention pruning
//!
//! This is not a convenience feature.
//! It is a core anti-erosion mechanism: integrity must be verifiable without trusting the runtime.

use anyhow::Result;
use clap::{Parser, ValueEnum};
use rusqlite::Connection;
use std::io::IsTerminal;

use witness_kernel::crypto::signatures::SignatureMode;
use witness_kernel::verify_runner::{run_full_verify_with_high_water_mark, VerifiedItem};
use witness_kernel::{verify, verify_explain, verify_helpers};

#[path = "../ui.rs"]
mod ui;

#[derive(Parser, Debug)]
#[command(
    name = "log_verify",
    about = "Verify PWK sealed log integrity (hash-chain + signatures)"
)]
struct Args {
    /// Path to the witness SQLite DB
    #[arg(long, default_value = "witness.db")]
    db: String,

    /// Device public key (hex-encoded Ed25519 verifying key)
    #[arg(long, value_name = "HEX", conflicts_with = "public_key_file")]
    public_key: Option<String>,

    /// Path to file containing hex-encoded device public key
    #[arg(long, value_name = "PATH", conflicts_with = "public_key")]
    public_key_file: Option<String>,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,
    /// Print the full machine-readable VerifyReport as JSON instead of the
    /// human report (exit 1 on chain failure, 2 on --strict warnings)
    #[arg(long)]
    json: bool,
    /// Treat warnings as failures (exit 2): timeline-audit warnings (stale
    /// tail, missing heartbeats, timestamp regressions) and anchor-row
    /// anomalies (a malformed tsa_anchors row, a stored token that does not
    /// parse or does not cover the hash its row claims)
    #[arg(long)]
    strict: bool,
    /// Inspect the device key lineage instead of running full verification:
    /// every epoch is reported (valid / invalid with reason / unverifiable),
    /// continuing past failures. Exit 1 if the lineage is broken.
    #[arg(long)]
    lineage: bool,
    /// Inspect every retention checkpoint instead of running full
    /// verification: signer resolution against the lineage, signature check,
    /// timestamp/cutoff regressions. Exit 1 if any checkpoint has problems.
    #[arg(long)]
    checkpoints: bool,
    /// UI mode for stderr progress (auto|plain|pretty)
    #[arg(long, default_value = "auto", value_name = "MODE")]
    ui: String,
    /// Signature verification mode. The Ed25519 signature is required in both;
    /// strict also requires the post-quantum one, compat checks it only when
    /// the entry carries one and a PQ public key is given or stored
    #[arg(long, value_enum, default_value = "compat")]
    sig_mode: SignatureModeArg,
    /// PQ public key (hex-encoded)
    #[arg(long, value_name = "HEX", conflicts_with = "pq_public_key_file")]
    pq_public_key: Option<String>,
    /// Path to file containing PQ public key (hex-encoded)
    #[arg(long, value_name = "PATH", conflicts_with = "pq_public_key")]
    pq_public_key_file: Option<String>,
    /// SQLCipher database encryption key (hex-encoded, 32 bytes)
    #[arg(
        long,
        value_name = "HEX",
        env = "SECURACV_DB_KEY",
        hide_env_values = true
    )]
    db_key: Option<String>,

    /// Path to the signed external high-water-mark
    /// (docs/security/ENTERPRISE_CUSTODY.md §2). When given, verification also
    /// fails closed if the live log is behind the mark — tail truncation,
    /// whole-file rollback, or wipe — which the interior hash chain cannot
    /// detect on its own. The kernel writes this mark when SECURACV_HWM_PATH is
    /// set; point --high-water-mark at the same file (ideally on append-only or
    /// external media).
    #[arg(long, value_name = "PATH", env = "SECURACV_HWM_PATH")]
    high_water_mark: Option<String>,

    /// Device key seed (as used by the kernel/bridges). Convenience for
    /// operators: derives the SQLCipher key (when --db-key is not given)
    /// and the verifying key (when no --public-key/--public-key-file is
    /// given), so `DEVICE_KEY_SEED=... log_verify --db witness.db` works
    /// against a bridge-produced encrypted log. The seed anchors identity
    /// only while it derives the genesis key: after `break_glass
    /// rotate-identity` the current seed derives a later epoch's key, and
    /// the run verifies self-anchored instead (it says so and names the
    /// epoch) — pin the genesis key with --public-key for `valid`.
    #[arg(
        long,
        value_name = "SEED",
        env = "DEVICE_KEY_SEED",
        hide_env_values = true
    )]
    device_key_seed: Option<String>,
}

#[derive(ValueEnum, Clone, Debug)]
enum SignatureModeArg {
    Compat,
    Strict,
}

impl From<SignatureModeArg> for SignatureMode {
    fn from(value: SignatureModeArg) -> Self {
        match value {
            SignatureModeArg::Compat => SignatureMode::Compat,
            SignatureModeArg::Strict => SignatureMode::Strict,
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let signature_mode: SignatureMode = args.sig_mode.clone().into();
    let is_tty = std::io::stderr().is_terminal();
    let stdout_is_tty = std::io::stdout().is_terminal();
    let ui = ui::Ui::from_args(Some(&args.ui), is_tty, !stdout_is_tty);

    // SQLCipher key: explicit --db-key wins; otherwise derive it from the
    // device key seed exactly as the kernel/bridges do; with neither flag,
    // the seed file witnessd keeps beside the database is tried. A file
    // beside the database under audit is not an out-of-band identity anchor
    // (and after a rotation it holds the CURRENT key, not genesis), so it
    // only ever supplies the database key — the verifying key still comes
    // from --public-key / --public-key-file or the database itself.
    let seed_for_db_key: Option<String> = match (&args.db_key, &args.device_key_seed) {
        (Some(_), _) => None,
        (None, Some(seed)) => Some(seed.clone()),
        (None, None) => witness_kernel::crypto::find_device_seed(&args.db, None)?.map(|found| {
            eprintln!(
                "log_verify: database key from the {} (it does not anchor identity)",
                found.source
            );
            found.seed.to_string()
        }),
    };
    let db_key: Option<String> = match (&args.db_key, seed_for_db_key.as_deref()) {
        (Some(key), _) => Some(key.clone()),
        (None, Some(seed)) => {
            let signing_key = witness_kernel::signing_key_from_seed(seed)?;
            let seed_env = witness_kernel::db_key_seed_from_env();
            Some(
                witness_kernel::resolve_db_encryption_key(
                    &signing_key,
                    seed_env.as_ref().map(|s| s.as_str()),
                )
                .to_string(),
            )
        }
        (None, None) => None,
    };

    // Read-only, and never created (`open_keyed_read_only` says why): the
    // run used to change the bytes of a copy it verified, and to leave an
    // empty database behind at a mistyped path.
    let conn = ui
        .stage("Open database")
        .end(verify_helpers::open_keyed_read_only(
            &args.db,
            db_key.as_deref(),
        ))?;

    // Verifying key precedence: explicit hex > key file > device key seed >
    // the DB-stored device public key (resolved inside the runner).
    let public_key_hex: Option<String> = match (&args.public_key, &args.public_key_file) {
        (Some(hex), _) => Some(hex.clone()),
        (None, Some(path)) => Some(
            std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("failed to read public key file {}: {}", path, e))?
                .trim()
                .to_string(),
        ),
        (None, None) => args
            .device_key_seed
            .as_deref()
            .map(|seed| {
                witness_kernel::verifying_key_from_seed(seed).map(|key| hex::encode(key.to_bytes()))
            })
            .transpose()?,
    };
    // A seed-derived key is the genesis anchor only for the log that seed
    // created. After a rotation the CURRENT seed derives a later epoch's key;
    // treating it as genesis fails the lineage check with a tamper-looking
    // error on a legitimately rotated log. It cannot stand in for the genesis
    // pin either — a retired key (often the reason for rotating) could have
    // forged history before it — so the run falls back to the database's own
    // genesis, labeled self-anchored, and says why.
    let public_key_hex = match (
        &public_key_hex,
        args.public_key.is_none() && args.public_key_file.is_none(),
    ) {
        (Some(seed_key_hex), true) => match rotated_epoch_of(&conn, seed_key_hex) {
            Some(epoch) => {
                eprintln!(
                    "log_verify: the device key seed derives the lineage epoch {epoch} key, not \
                     the genesis key — this log's identity was rotated, and a seed anchors \
                     identity only for the log it created. Verifying self-anchored (from the \
                     database's genesis key); pin the genesis key with --public-key or \
                     --public-key-file for a `valid` verdict (docs/db_key_rotation.md)."
                );
                None
            }
            None => public_key_hex,
        },
        _ => public_key_hex,
    };
    let pq_public_key_hex: Option<String> = match (&args.pq_public_key, &args.pq_public_key_file) {
        (Some(hex), _) => Some(hex.clone()),
        (None, Some(path)) => Some(
            std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("failed to read pq public key file {}: {}", path, e))?
                .trim()
                .to_string(),
        ),
        (None, None) => None,
    };

    if args.lineage || args.checkpoints {
        return run_inspections(
            &conn,
            &args,
            public_key_hex.as_deref(),
            pq_public_key_hex.as_deref(),
            signature_mode,
        );
    }

    if !args.json {
        println!("log_verify: checking {}", args.db);
        println!();
    }

    // Load the signed external high-water-mark when requested. An explicit
    // request against a missing file is a hard error, not a silent skip: the
    // operator asked to fail closed on truncation, and a missing mark cannot.
    let high_water_mark = match &args.high_water_mark {
        Some(path) => match witness_kernel::high_water_mark::load(std::path::Path::new(path))? {
            Some(mark) => Some(mark),
            None => {
                return Err(anyhow::anyhow!(
                    "high-water-mark file not found: {} — cannot fail closed on truncation \
                     without it (the kernel writes it when SECURACV_HWM_PATH is set)",
                    path
                ));
            }
        },
        None => None,
    };

    let report = {
        let stage = ui.stage("Verify sealed log");
        let report = run_full_verify_with_high_water_mark(
            &conn,
            public_key_hex.as_deref(),
            pq_public_key_hex.as_deref(),
            signature_mode,
            high_water_mark.as_ref(),
            |item| {
                if args.verbose {
                    match item {
                        VerifiedItem::Event { id, entry_hash } => println!(
                            "  event {}: hash={} OK",
                            id,
                            &verify_helpers::hex32(&entry_hash)[..16]
                        ),
                        VerifiedItem::BreakGlassReceipt { id, entry_hash }
                        | VerifiedItem::ExportReceipt { id, entry_hash } => println!(
                            "  receipt {}: hash={} OK",
                            id,
                            &verify_helpers::hex32(&entry_hash)[..16]
                        ),
                        VerifiedItem::ClockProvenance { id, entry_hash } => println!(
                            "  clock-provenance record {}: hash={} OK",
                            id,
                            &verify_helpers::hex32(&entry_hash)[..16]
                        ),
                    }
                }
            },
        )?;
        // The pass ran; whether the log verified is the report's to say.
        stage.finish(report.chain_valid);
        report
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        if !report.chain_valid {
            std::process::exit(1);
        }
        if args.strict && !report.warnings.is_empty() {
            std::process::exit(2);
        }
        return Ok(());
    }

    println!("=== Sealed Events ===");
    match (
        &report.checkpoint_head_hash,
        report.checkpoint_cutoff_event_id,
    ) {
        (Some(head), Some(cutoff_id)) => println!(
            "checkpoint: cutoff_event_id={}, chain_head_hash={}",
            cutoff_id, head
        ),
        _ => println!("checkpoint: none (genesis chain)"),
    }
    if report.alarm_count > 0 {
        println!(
            "WARNING: {} conformance alarms recorded",
            report.alarm_count
        );
        if args.verbose {
            for alarm in verify::load_alarms(&conn)? {
                println!(
                    "  ALARM @{}: {} - {}",
                    alarm.created_at, alarm.code, alarm.message
                );
            }
        }
    }
    println!("verified {} event entries", report.events_verified);
    if report.high_water_mark_checked {
        println!("high-water-mark: OK (live log is at or ahead of the signed mark)");
    } else if args.high_water_mark.is_some() {
        println!("high-water-mark: not checked");
    }
    if let Some(n) = report.anchors_checked {
        println!(
            "anchors: {n} checked (structural; countersignatures: log_anchor --db {} verify --ca \
             <tsa-ca.pem>)",
            args.db
        );
    }
    if let Some(n) = report.ots_anchors_checked {
        println!(
            "ots anchors: {n} checked (structural; Bitcoin attestations: log_anchor --db {} verify \
             --bitcoin-headers <file>)",
            args.db
        );
    }
    println!();

    println!("=== Break-Glass Receipts ===");
    println!(
        "verified {} receipt entries ({} granted, {} denied, {} redeemed{}{})",
        report.break_glass_receipts_verified,
        report.break_glass_granted,
        report.break_glass_denied,
        report.break_glass_redeemed,
        report
            .break_glass_unsealed
            .map(|u| format!(", {} unsealed", u))
            .unwrap_or_default(),
        report
            .break_glass_vetoed
            .map(|v| format!(", {} vetoed", v))
            .unwrap_or_default()
    );
    println!();

    println!("=== Export Receipts ===");
    println!(
        "verified {} export receipt entries{}",
        report.export_receipts_verified,
        report
            .export_receipts_authorized
            .map(|a| format!(", {} name their authorizing grant", a))
            .unwrap_or_default()
    );
    println!();

    println!("=== Clock Provenance ===");
    match report.clock_provenance_verified {
        Some(n) => println!(
            "verified {n} clock-provenance record(s) (device clock vs TSA genTime, one per \
             anchor; assessment: log_anchor --db {} verify)",
            args.db
        ),
        // A failed report carries no count: the ledger is what failed, or
        // the verdict failed elsewhere (before the walk or after it), and
        // neither means it is empty.
        None if !report.chain_valid => match &report.failure {
            Some(f) if f.ledger == verify::FailedLedger::ClockProvenance => {
                println!("clock-provenance ledger FAILED (see Diagnosis)")
            }
            _ => println!("not reported: verification failed (see Diagnosis)"),
        },
        None => println!("no clock-provenance records"),
    }

    if !report.chain_valid {
        if let Some(failure) = &report.failure {
            println!();
            println!("=== Diagnosis ===");
            println!("{}", verify_explain::format_failure_diagnosis(failure));
        }
        return Err(anyhow::anyhow!(
            "verification FAILED: {}",
            report
                .error
                .unwrap_or_else(|| "unknown verification error".to_string())
        ));
    }

    // Anchor-row anomalies are a different finding from timeline anomalies
    // (a damaged auxiliary row, not a gap in the record), so they print under
    // their own heading — the clock-provenance cross-check findings with them,
    // since both are about the anchors table.
    let (anchor_warnings, timeline_warnings): (Vec<&String>, Vec<&String>) =
        report.warnings.iter().partition(|w| {
            matches!(
                verify::classify_warning(w),
                verify::WarningKind::AnchorAnomaly | verify::WarningKind::ClockProvenance
            )
        });
    if !timeline_warnings.is_empty() {
        println!();
        println!("=== Timeline Audit ===");
        println!("The hash chain itself is valid; these flag anomalies the chain cannot see:");
        print_warnings(&timeline_warnings);
    }
    if !anchor_warnings.is_empty() {
        let (clock_warnings, row_warnings): (Vec<&String>, Vec<&String>) = anchor_warnings
            .iter()
            .partition(|w| verify::classify_warning(w) == verify::WarningKind::ClockProvenance);
        println!();
        println!("=== Anchor Audit ===");
        if !row_warnings.is_empty() {
            println!(
                "The ledgers verified and no anchored head is missing; these anchor rows cannot \
                 vouch for anything:"
            );
            print_warnings(&row_warnings);
        }
        if !clock_warnings.is_empty() {
            println!(
                "The clock-provenance ledger verified; these records contradict the anchors \
                 table or read the device clock far from the TSA's time:"
            );
            print_warnings(&clock_warnings);
        }
    }
    if args.strict && !report.warnings.is_empty() {
        // Exit 2, the same code the --json path uses for --strict warnings, so
        // a caller can tell "warnings promoted" from "chain failed" (exit 1).
        eprintln!(
            "Error: verification passed but --strict treats {} warning(s) as failure ({} \
             timeline, {} anchor)",
            report.warnings.len(),
            timeline_warnings.len(),
            anchor_warnings.len()
        );
        std::process::exit(2);
    }

    // B3 honesty: state what the verdict actually rests on. A self-anchored
    // run proves the log is internally consistent but not *whose* log it is;
    // only an out-of-band key upgrades that to an identity-bound "valid".
    if report.identity_verified {
        println!("OK: all chains verified — VALID (identity anchored out-of-band).");
    } else {
        println!(
            "OK: all chains verified — SELF-CONSISTENT, IDENTITY UNVERIFIED. The verifying key \
             was taken from the database under audit, so this proves internal consistency, not \
             identity. Supply --public-key / --public-key-file / --device-key-seed from an \
             out-of-band source for an evidentiary verdict."
        );
    }
    Ok(())
}

fn print_warnings(warnings: &[&String]) {
    for warning in warnings {
        println!("WARNING: {warning}");
        if let Some(hint) = verify_explain::warning_hint(verify::classify_warning(warning)) {
            println!("         hint: {hint}");
        }
    }
}

/// `--lineage` / `--checkpoints` inspection mode: per-item reports that keep
/// going past failures (the full verifier fails closed at the first problem;
/// these answer "where exactly, and what is still trustworthy?").
/// The rotation epoch (>= 1) at which `seed_key_hex` appears in the lineage
/// reconstructed from the database's genesis key, or `None` when the key IS
/// the genesis key, is not in that lineage, or the lineage cannot be read (the
/// full run then reports the real cause).
fn rotated_epoch_of(conn: &Connection, seed_key_hex: &str) -> Option<i64> {
    let seed_key: [u8; 32] = hex::decode(seed_key_hex.trim()).ok()?.try_into().ok()?;
    if witness_kernel::genesis_device_public_key(conn).ok()? == seed_key {
        return None;
    }
    witness_kernel::reconstruct_device_key_lineage(conn)
        .ok()?
        .into_iter()
        .find(|epoch| epoch.epoch > 0 && epoch.public_key == seed_key)
        .map(|epoch| epoch.epoch)
}

fn run_inspections(
    conn: &Connection,
    args: &Args,
    public_key_hex: Option<&str>,
    pq_public_key_hex: Option<&str>,
    mode: SignatureMode,
) -> Result<()> {
    use witness_kernel::verify::FailureKind;
    use witness_kernel::{inspect, DeviceKeyEpoch};

    // The lineage anchor: an explicit key override is trusted as genesis,
    // otherwise the genesis key recorded in device_metadata.
    let genesis: [u8; 32] = match public_key_hex {
        Some(hex_key) => hex::decode(hex_key.trim())?
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("public key must be 32 bytes"))?,
        None => witness_kernel::genesis_device_public_key(conn)?,
    };

    // Checkpoints are judged against the genesis-anchored portion of the
    // lineage, so the lineage inspection always runs (it is cheap).
    let lineage = inspect::inspect_key_lineage(conn, &genesis)?;
    let trusted_epochs: Vec<DeviceKeyEpoch> = lineage
        .epochs
        .iter()
        .filter(|e| matches!(e.status, inspect::EpochStatus::Valid))
        .filter_map(|e| {
            let bytes = hex::decode(&e.public_key).ok()?;
            Some(DeviceKeyEpoch {
                epoch: e.epoch,
                public_key: bytes.as_slice().try_into().ok()?,
                activated_at_event_id: e.activated_at_event_id,
            })
        })
        .collect();

    let checkpoint_reports = if args.checkpoints {
        let pq_key = verify_helpers::load_pq_verifying_key(conn, pq_public_key_hex, None)?;
        Some(inspect::inspect_checkpoints(
            conn,
            &trusted_epochs,
            mode,
            pq_key.as_ref(),
        )?)
    } else {
        None
    };

    let checkpoints_healthy = checkpoint_reports
        .as_ref()
        .map(|reports| {
            reports
                .iter()
                .all(|c| c.signature_valid && c.problems.is_empty())
        })
        .unwrap_or(true);
    let healthy = (lineage.lineage_valid || !args.lineage) && checkpoints_healthy;

    if args.json {
        let mut out = serde_json::Map::new();
        if args.lineage {
            out.insert("lineage".into(), serde_json::to_value(&lineage)?);
        }
        if let Some(reports) = &checkpoint_reports {
            out.insert("checkpoints".into(), serde_json::to_value(reports)?);
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
        if !healthy {
            std::process::exit(1);
        }
        return Ok(());
    }

    if args.lineage {
        println!("=== Device Key Lineage ===");
        println!("genesis: {}", lineage.genesis_public_key);
        for epoch in &lineage.epochs {
            let status = match &epoch.status {
                inspect::EpochStatus::Valid => "OK".to_string(),
                inspect::EpochStatus::Invalid { reason } => format!("INVALID: {}", reason),
                inspect::EpochStatus::Unverifiable { depends_on_epoch } => {
                    format!("unverifiable (depends on epoch {})", depends_on_epoch)
                }
            };
            println!(
                "  epoch {}: {}…  active from event {}  {}",
                epoch.epoch,
                verify_helpers::key_prefix(&epoch.public_key),
                epoch.activated_at_event_id,
                status
            );
        }
        if lineage.lineage_valid {
            println!(
                "lineage: OK ({} epoch(s)); trusted key {}…",
                lineage.epochs.len(),
                verify_helpers::key_prefix(&lineage.anchored_public_key)
            );
        } else {
            println!(
                "lineage: BROKEN — entries signed after the first invalid epoch cannot be \
                 attributed to this device. Last trusted key: {}…",
                verify_helpers::key_prefix(&lineage.anchored_public_key)
            );
            let explanation = verify_explain::explain_failure(FailureKind::KeyRotationInvalid);
            println!("  What this means: {}", explanation.what);
            println!("  Next steps:      {}", explanation.next_steps);
        }
        println!();
    }

    if let Some(reports) = &checkpoint_reports {
        println!("=== Checkpoints ===");
        if reports.is_empty() {
            println!("no checkpoints recorded (genesis chain; nothing has been pruned)");
        }
        for checkpoint in reports {
            let signer = match (checkpoint.signer_epoch, &checkpoint.recorded_signer) {
                (Some(epoch), _) => format!("lineage epoch {}", epoch),
                (None, Some(recorded)) => {
                    format!("UNTRUSTED key {}…", verify_helpers::key_prefix(recorded))
                }
                (None, None) => "unresolvable".to_string(),
            };
            println!(
                "  checkpoint {}: cutoff_event_id={}, created_at={}, signer={}, signature {}",
                checkpoint.id,
                checkpoint.cutoff_event_id,
                checkpoint.created_at,
                signer,
                if checkpoint.signature_valid {
                    "OK"
                } else {
                    "INVALID"
                }
            );
            for problem in &checkpoint.problems {
                println!("    problem: {}", problem);
            }
        }
        if !checkpoints_healthy {
            let explanation = verify_explain::explain_failure(FailureKind::CheckpointInvalid);
            println!("  What this means: {}", explanation.what);
            println!("  Next steps:      {}", explanation.next_steps);
        }
        println!();
    }

    if healthy {
        println!("OK: inspection found no problems.");
        Ok(())
    } else {
        // Reports are already printed; exit non-zero without an anyhow backtrace.
        eprintln!("inspection found problems (see report above)");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_helpers::load_verifying_key;
    use ed25519_dalek::SigningKey;
    use std::path::{Path, PathBuf};
    use witness_kernel::crypto::signatures::SignatureMode;
    use witness_kernel::{
        derive_db_encryption_key, signing_key_from_seed, Approval, BreakGlass, CandidateEvent,
        EventType, InferenceBackend, Kernel, KernelConfig, ModuleDescriptor, QuorumPolicy,
        TimeBucket, TrusteeEntry, TrusteeId, UnlockRequest, ZonePolicy,
    };

    const TEST_SEED: &str = "devkey:test:a1b2c3d4e5f6a7b8c9d0";

    fn open_encrypted_test_db(path: &Path) -> Connection {
        let signing_key = signing_key_from_seed(TEST_SEED).unwrap();
        let db_key = derive_db_encryption_key(&signing_key);
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "key", format!("x'{}'", *db_key))
            .unwrap();
        conn
    }

    struct TempDb {
        path: PathBuf,
    }

    impl TempDb {
        fn new() -> Self {
            let mut path = std::env::temp_dir();
            let suffix: u64 = rand::random();
            path.push(format!("log_verify_test_{}.db", suffix));
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn write_test_event(kernel: &mut Kernel) -> Result<()> {
        let module = ModuleDescriptor {
            id: "test-module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket::now(600)?,
            zone_id: "zone:test".to_string(),
            confidence: 0.9,
            correlation_token: None,
            attestation: None,
        };
        kernel.append_event_checked(
            &module,
            cand,
            env!("CARGO_PKG_VERSION"),
            "ruleset:test",
            KernelConfig::ruleset_hash_from_id("ruleset:test"),
        )?;
        Ok(())
    }

    #[test]
    fn log_verify_succeeds_with_public_key() -> Result<()> {
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;
        write_test_event(&mut kernel)?;
        let public_key_hex = hex::encode(kernel.device_key_for_verify_only());
        drop(kernel);

        let conn = open_encrypted_test_db(db.path());
        let verifying_key = load_verifying_key(&conn, Some(&public_key_hex), None)?;
        let checkpoint = verify::latest_checkpoint(&conn)?;
        verify::verify_events_with(
            &conn,
            &verifying_key,
            checkpoint.chain_head_hash,
            SignatureMode::Compat,
            None,
            |_, _| {},
        )?;
        let policy = verify::load_break_glass_policy(&conn)?;
        verify::verify_break_glass_receipts_with(
            &conn,
            std::slice::from_ref(&verifying_key),
            policy.as_ref(),
            SignatureMode::Compat,
            None,
            |_, _| {},
        )?;
        verify::verify_export_receipts_with(
            &conn,
            std::slice::from_ref(&verifying_key),
            SignatureMode::Compat,
            None,
            |_, _| {},
        )?;

        Ok(())
    }

    #[test]
    fn log_verify_fails_without_public_key() -> Result<()> {
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;
        write_test_event(&mut kernel)?;
        kernel
            .conn
            .execute("DELETE FROM device_metadata WHERE id = 1", [])?;
        drop(kernel);

        let conn = open_encrypted_test_db(db.path());
        let result = load_verifying_key(&conn, None, None);
        assert!(result.is_err());

        Ok(())
    }

    #[test]
    fn log_verify_fails_with_mismatched_public_key() -> Result<()> {
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;
        write_test_event(&mut kernel)?;
        drop(kernel);

        let wrong_signing_key = SigningKey::from_bytes(&[42u8; 32]);
        let public_key_hex = hex::encode(wrong_signing_key.verifying_key().to_bytes());

        let conn = open_encrypted_test_db(db.path());
        let verifying_key = load_verifying_key(&conn, Some(&public_key_hex), None)?;
        let checkpoint = verify::latest_checkpoint(&conn)?;
        let result = verify::verify_events_with(
            &conn,
            &verifying_key,
            checkpoint.chain_head_hash,
            SignatureMode::Compat,
            None,
            |_, _| {},
        );
        assert!(result.is_err());

        Ok(())
    }

    #[test]
    fn log_verify_rejects_tampered_event_payload() -> Result<()> {
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;
        write_test_event(&mut kernel)?;
        kernel.conn.execute(
            "UPDATE sealed_events SET payload_json = '{\"tampered\":true}' WHERE id = 1",
            [],
        )?;
        let public_key_hex = hex::encode(kernel.device_key_for_verify_only());
        drop(kernel);

        let conn = open_encrypted_test_db(db.path());
        let verifying_key = load_verifying_key(&conn, Some(&public_key_hex), None)?;
        let checkpoint = verify::latest_checkpoint(&conn)?;
        let result = verify::verify_events_with(
            &conn,
            &verifying_key,
            checkpoint.chain_head_hash,
            SignatureMode::Compat,
            None,
            |_, _| {},
        );
        assert!(result.is_err());

        Ok(())
    }

    #[test]
    fn log_verify_rejects_tampered_break_glass_approvals() -> Result<()> {
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;

        let bucket = TimeBucket::now(600)?;
        let request = UnlockRequest::new("vault:1", [9u8; 32], "audit", bucket)?;
        let signing_key = SigningKey::from_bytes(&[3u8; 32]);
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
        )?;
        let (_, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        let _entry_hash =
            kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;

        kernel
            .conn
            .execute("UPDATE break_glass_receipts SET approvals_json = '[]'", [])?;

        let public_key_hex = hex::encode(kernel.device_key_for_verify_only());
        drop(kernel);

        let conn = open_encrypted_test_db(db.path());
        let verifying_key = load_verifying_key(&conn, Some(&public_key_hex), None)?;
        let policy = verify::load_break_glass_policy(&conn)?;
        let result = verify::verify_break_glass_receipts_with(
            &conn,
            std::slice::from_ref(&verifying_key),
            policy.as_ref(),
            SignatureMode::Compat,
            None,
            |_, _| {},
        );
        assert!(result.is_err());

        Ok(())
    }

    #[test]
    fn log_verify_skips_unknown_trustee_approvals_and_rejects_a_grant_on_them() -> Result<()> {
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;

        let alice_key = SigningKey::from_bytes(&[11u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice_key.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;

        let bucket = TimeBucket::now(600)?;
        let request = UnlockRequest::new("vault:1", [9u8; 32], "audit", bucket)?;
        let bob_key = SigningKey::from_bytes(&[12u8; 32]);
        let approval = Approval::signed(TrusteeId::new("bob"), request.request_hash(), &bob_key);
        let (_, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        assert!(matches!(
            receipt.outcome,
            witness_kernel::BreakGlassOutcome::Denied { .. }
        ));
        let _entry_hash =
            kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;

        let public_key_hex = hex::encode(kernel.device_key_for_verify_only());
        let walk = |db: &Path| -> Result<()> {
            let conn = open_encrypted_test_db(db);
            let verifying_key = load_verifying_key(&conn, Some(&public_key_hex), None)?;
            let policy = verify::load_break_glass_policy(&conn)?;
            verify::verify_break_glass_receipts_with(
                &conn,
                std::slice::from_ref(&verifying_key),
                policy.as_ref(),
                SignatureMode::Compat,
                None,
                |_, _| {},
            )
            .map(|_| ())
        };
        // The honest denial verifies: an approval from a trustee outside the
        // roster never counted, and the reader skips it (reader hardening).
        walk(db.path())?;

        // A device-signed row relabeled Granted on that approval still fails:
        // a skipped approval is never counted.
        let forged = witness_kernel::BreakGlassReceipt {
            outcome: witness_kernel::BreakGlassOutcome::Granted,
            trustees_used: vec![TrusteeId::new("bob")],
            ..receipt
        };
        kernel.append_break_glass_receipt(&forged, &[approval])?;
        drop(kernel);
        let err = walk(db.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "break-glass receipt claims Granted but only 0 of the required 1 distinct \
                 trustee approvals are valid"
            ),
            "{err:#}"
        );

        Ok(())
    }

    #[test]
    fn log_verify_accepts_domain_separated_receipt() -> Result<()> {
        // A normal authorize flow (registered trustee, domain-separated
        // approval) must AUDIT as valid — this is the roundtrip the
        // bare-hash receipt verifier would have failed. The other receipt
        // tests here are negative (unknown/forged trustee), so without this
        // the audit path's approval-signature check went uncovered.
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;

        let alice_key = SigningKey::from_bytes(&[11u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice_key.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;

        let bucket = TimeBucket::now(600)?;
        let request = UnlockRequest::new("vault:1", [9u8; 32], "audit", bucket)?;
        let approval =
            Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice_key);
        let (_, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        let _entry_hash = kernel.append_break_glass_receipt(&receipt, &[approval])?;

        let public_key_hex = hex::encode(kernel.device_key_for_verify_only());
        drop(kernel);

        let conn = open_encrypted_test_db(db.path());
        let verifying_key = load_verifying_key(&conn, Some(&public_key_hex), None)?;
        let policy = verify::load_break_glass_policy(&conn)?;
        let result = verify::verify_break_glass_receipts_with(
            &conn,
            std::slice::from_ref(&verifying_key),
            policy.as_ref(),
            SignatureMode::Compat,
            None,
            |_, _| {},
        );
        assert!(
            result.is_ok(),
            "domain-separated approval receipt must audit as valid: {result:?}"
        );

        Ok(())
    }

    #[test]
    fn log_verify_skips_an_invalid_trustee_signature_and_rejects_a_grant_on_it() -> Result<()> {
        let db = TempDb::new();
        let mut kernel = Kernel::open(&KernelConfig {
            db_path: db.path().to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            retention: std::time::Duration::from_secs(60),
            device_key_seed: TEST_SEED.to_string(),
            zone_policy: ZonePolicy::default(),
        })?;

        let alice_key = SigningKey::from_bytes(&[21u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice_key.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;

        let bucket = TimeBucket::now(600)?;
        let request = UnlockRequest::new("vault:1", [9u8; 32], "audit", bucket)?;
        let wrong_key = SigningKey::from_bytes(&[22u8; 32]);
        // Correct domain, wrong signer — must be rejected on verify.
        let approval =
            Approval::signed(TrusteeId::new("alice"), request.request_hash(), &wrong_key);
        let (_, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        assert!(matches!(
            receipt.outcome,
            witness_kernel::BreakGlassOutcome::Denied { .. }
        ));
        let _entry_hash =
            kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;

        let public_key_hex = hex::encode(kernel.device_key_for_verify_only());
        let walk = |db: &Path| -> Result<()> {
            let conn = open_encrypted_test_db(db);
            let verifying_key = load_verifying_key(&conn, Some(&public_key_hex), None)?;
            let policy = verify::load_break_glass_policy(&conn)?;
            verify::verify_break_glass_receipts_with(
                &conn,
                std::slice::from_ref(&verifying_key),
                policy.as_ref(),
                SignatureMode::Compat,
                None,
                |_, _| {},
            )
            .map(|_| ())
        };
        // The honest denial verifies: a signature that does not verify never
        // counted, and the reader skips it (reader hardening).
        walk(db.path())?;

        // A device-signed row relabeled Granted on that signature still
        // fails: a skipped approval is never counted.
        let forged = witness_kernel::BreakGlassReceipt {
            outcome: witness_kernel::BreakGlassOutcome::Granted,
            trustees_used: vec![TrusteeId::new("alice")],
            ..receipt
        };
        kernel.append_break_glass_receipt(&forged, &[approval])?;
        drop(kernel);
        let err = walk(db.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "break-glass receipt claims Granted but only 0 of the required 1 distinct \
                 trustee approvals are valid"
            ),
            "{err:#}"
        );

        Ok(())
    }
}
