//! audit_projection — the SIEM projection of the device-signed receipt
//! ledgers (`docs/compliance/SIEM_PROJECTION.md`, `spec/audit_projection_v1.md`).
//!
//! `project` opens the database read-only, runs the full verify pass, and
//! writes FHIR R4-shaped AuditEvent NDJSON plus `<file>.header.json`. When
//! the ledgers do not verify it writes the one-line alarm instead and exits
//! 1. `check` re-derives a written file byte for byte from the database.
//!
//! What a run says of the receipts is the verify pass's own verdict and no
//! more: `valid` when the device key was pinned with `--public-key`,
//! `self-consistent; identity unverified` when it was not. Nothing here
//! calls receipts "verified" on the second.
//!
//! No network code and no listener: the operator's own forwarder ships the
//! files. Built only with the `audit-projection` feature.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{anyhow, Context, Result};
use clap::{ArgGroup, Args, Parser, Subcommand};
use rusqlite::{Connection, OpenFlags};

use witness_kernel::audit_projection::{
    self, parse_header, CheckOutcome, NamesMode, VerifyInputs, VerifySummary,
};

#[derive(Parser, Debug)]
#[command(
    name = "audit_projection",
    about = "Project the device-signed receipt ledgers as FHIR R4-shaped AuditEvent NDJSON, after the verify pass (read-only)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the verify pass, then write FILE and FILE.header.json.
    #[command(group(ArgGroup::new("names").required(true).args(["include_names", "omit_names"])))]
    Project {
        #[command(flatten)]
        source: Source,
        /// Project the names the signed receipts carry (requester, trustee
        /// ids, case reference). One of this or --omit-names is required.
        #[arg(long)]
        include_names: bool,
        /// Leave names out; trustees are numbered per file.
        #[arg(long)]
        omit_names: bool,
        /// A previous run's header: project only the rows after its heads.
        #[arg(long, value_name = "HEADER.json")]
        after: Option<PathBuf>,
        /// The NDJSON file to write (refused if it or its header exists).
        #[arg(long, value_name = "FILE.ndjson")]
        out: PathBuf,
    },
    /// Re-derive FILE byte for byte from the database and compare.
    Check {
        #[command(flatten)]
        source: Source,
        /// The NDJSON file to check; its header is FILE.header.json.
        #[arg(long = "in", value_name = "FILE.ndjson")]
        input: PathBuf,
    },
}

#[derive(Args, Debug)]
struct Source {
    /// Path to the witness SQLite DB (opened read-only)
    #[arg(long, default_value = "witness.db")]
    db: String,
    /// Device public key (hex), the out-of-band identity anchor. Without it
    /// the run anchors on the database's own key and the header says so.
    #[arg(long, value_name = "HEX", conflicts_with = "public_key_file")]
    public_key: Option<String>,
    /// File holding the hex device public key
    #[arg(long, value_name = "PATH", conflicts_with = "public_key")]
    public_key_file: Option<String>,
    /// SQLCipher database key (hex)
    #[arg(
        long,
        value_name = "HEX",
        env = "SECURACV_DB_KEY",
        hide_env_values = true
    )]
    db_key: Option<String>,
    /// Device key seed: derives the database key only (never the identity
    /// anchor; pin that with --public-key)
    #[arg(
        long,
        value_name = "SEED",
        env = "DEVICE_KEY_SEED",
        hide_env_values = true
    )]
    device_key_seed: Option<String>,
    /// Signed external high-water-mark to fail closed against
    #[arg(long, value_name = "PATH", env = "SECURACV_HWM_PATH")]
    high_water_mark: Option<String>,
}

/// What a matching `check` prints: the pass's own verdict, and what that
/// verdict rests on. A run with no pinned key anchored on the key the
/// database itself holds, so its match says the file agrees with a database
/// that agrees with itself, and this line says so.
fn match_line(file: &Path, verify: &VerifySummary) -> String {
    let rests_on = if verify.identity_verified {
        "signatures checked against the pinned device key"
    } else {
        "no device key was pinned, so the pass anchored on the database's own key: this \
         shows the database agrees with itself, not whose it is; pin the key with \
         --public-key"
    };
    format!(
        "audit_projection check: {} re-derives byte for byte from the database's receipts; \
         verify pass: {} ({rests_on})",
        file.display(),
        verify.verdict
    )
}

fn header_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".header.json");
    PathBuf::from(name)
}

fn open_read_only(source: &Source) -> Result<Connection> {
    let db_key: Option<String> = match (&source.db_key, &source.device_key_seed) {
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
        (None, None) => witness_kernel::crypto::find_device_seed(&source.db, None)?
            .map(|found| -> Result<String> {
                eprintln!(
                    "audit_projection: database key from the {} (it does not anchor identity)",
                    found.source
                );
                let signing_key = witness_kernel::signing_key_from_seed(&found.seed)?;
                let seed_env = witness_kernel::db_key_seed_from_env();
                Ok(witness_kernel::resolve_db_encryption_key(
                    &signing_key,
                    seed_env.as_ref().map(|s| s.as_str()),
                )
                .to_string())
            })
            .transpose()?,
    };
    let conn = Connection::open_with_flags(
        &source.db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening {} read-only", source.db))?;
    if let Some(key) = db_key {
        conn.pragma_update(None, "key", format!("x'{key}'"))?;
    }
    Ok(conn)
}

fn public_key_hex(source: &Source) -> Result<Option<String>> {
    match (&source.public_key, &source.public_key_file) {
        (Some(hex), _) => Ok(Some(hex.trim().to_string())),
        (None, Some(path)) => Ok(Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("reading public key file {path}"))?
                .trim()
                .to_string(),
        )),
        (None, None) => Ok(None),
    }
}

fn load_mark(source: &Source) -> Result<Option<witness_kernel::HighWaterMark>> {
    match &source.high_water_mark {
        None => Ok(None),
        Some(path) => witness_kernel::high_water_mark::load(Path::new(path))?
            .map(Some)
            .ok_or_else(|| anyhow!("high-water-mark file not found: {path}")),
    }
}

/// Write `bytes` to a new file at `path`. A file that was already there is
/// never touched. A file this call made and could not finish is removed
/// again, so a write that fails leaves nothing under the name.
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| {
            format!(
                "creating {} (an existing file is never overwritten)",
                path.display()
            )
        })?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written {
        take_back(path, "is incomplete");
        return Err(anyhow::Error::new(err).context(format!("writing {}", path.display())));
    }
    Ok(())
}

/// Remove a file this run made a moment ago and cannot stand behind, and
/// say so if even that fails: the file is then the operator's to delete.
fn take_back(path: &Path, why: &str) {
    if let Err(err) = std::fs::remove_file(path) {
        eprintln!(
            "audit_projection: {} {why} and could not be removed ({err}): delete it",
            path.display()
        );
    }
}

fn run(cli: Cli) -> Result<u8> {
    match cli.command {
        Command::Project {
            source,
            include_names,
            omit_names,
            after,
            out,
        } => {
            let names = match (include_names, omit_names) {
                (true, false) => NamesMode::Include,
                (false, true) => NamesMode::Omit,
                (true, true) | (false, false) => {
                    return Err(anyhow!(
                        "choose exactly one of --include-names and --omit-names"
                    ))
                }
            };
            let header_out = header_path(&out);
            for path in [&out, &header_out] {
                if path.exists() {
                    return Err(anyhow!(
                        "{} exists; an existing file is never overwritten",
                        path.display()
                    ));
                }
            }
            let cursor = match &after {
                None => None,
                Some(path) => Some(
                    parse_header(&std::fs::read(path).with_context(|| {
                        format!("reading the --after header {}", path.display())
                    })?)?
                    .heads,
                ),
            };
            let conn = open_read_only(&source)?;
            let key = public_key_hex(&source)?;
            let mark = load_mark(&source)?;
            let inputs = VerifyInputs {
                public_key_hex: key.as_deref(),
                high_water_mark: mark.as_ref(),
            };
            let projection = audit_projection::run(&conn, &inputs, names, cursor.as_ref())?;
            // The header goes last, so a file that has one is whole. A file
            // whose header could not be written is half a run: this run made
            // it, and takes it back.
            write_new(&out, &projection.ndjson)?;
            if let Err(err) = write_new(&header_out, &projection.header) {
                take_back(&out, "has no header");
                return Err(err);
            }
            if projection.alarm {
                eprintln!(
                    "audit_projection: the ledgers did not verify; wrote the \
                     source-verification-failed alarm to {} and projected nothing \
                     (the header's heads do not advance)",
                    out.display()
                );
                return Ok(1);
            }
            eprintln!(
                "audit_projection: wrote {} line(s) to {} and its header to {}",
                projection.lines,
                out.display(),
                header_out.display()
            );
            Ok(0)
        }
        Command::Check { source, input } => {
            let ndjson =
                std::fs::read(&input).with_context(|| format!("reading {}", input.display()))?;
            let header_in = header_path(&input);
            let header = std::fs::read(&header_in)
                .with_context(|| format!("reading {}", header_in.display()))?;
            let conn = open_read_only(&source)?;
            let key = public_key_hex(&source)?;
            let mark = load_mark(&source)?;
            let inputs = VerifyInputs {
                public_key_hex: key.as_deref(),
                high_water_mark: mark.as_ref(),
            };
            match audit_projection::check(&conn, &inputs, &ndjson, &header)? {
                CheckOutcome::Match(verify) => {
                    println!("{}", match_line(&input, &verify));
                    Ok(0)
                }
                CheckOutcome::Mismatch(reason) => {
                    println!("audit_projection check: MISMATCH: {reason}");
                    Ok(1)
                }
            }
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("audit_projection: {err:#}");
            ExitCode::from(2)
        }
    }
}
