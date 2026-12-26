//! audit_projection — the SIEM projection of the device-signed receipt
//! ledgers (`docs/compliance/SIEM_PROJECTION.md`, `spec/audit_projection_v1.md`).
//!
//! `project` opens the database read-only, runs the full verify pass, and
//! writes FHIR R4-shaped AuditEvent NDJSON plus `<file>.header.json`. When
//! the ledgers do not verify it writes the one-line alarm instead and exits
//! 1. `check` re-derives a written file byte for byte from the database.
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

use witness_kernel::audit_projection::{self, parse_header, CheckOutcome, NamesMode, VerifyInputs};

#[derive(Parser, Debug)]
#[command(
    name = "audit_projection",
    about = "Project the verified receipt ledgers as FHIR R4-shaped AuditEvent NDJSON (read-only)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Verify the ledgers, then write FILE and FILE.header.json.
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
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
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
            write_new(&out, &projection.ndjson)?;
            write_new(&header_out, &projection.header)?;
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
                CheckOutcome::Match => {
                    println!(
                        "audit_projection check: {} re-derives byte for byte from the \
                         database's verified receipts",
                        input.display()
                    );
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
