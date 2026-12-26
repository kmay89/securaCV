//! `c2pa_profile` — check a C2PA sidecar against the witness-manifest
//! profile v1 (`spec/c2pa_witness_profile_v1.md`), and keep its fixture.
//!
//! ```sh
//! c2pa_profile check --manifest export.json.c2pa --bundle export.json \
//!     [--anchor device_ca.pem] [--json]
//! c2pa_profile rules
//! c2pa_profile fixture [--dir spec/fixtures/c2pa_witness_profile_v1] [--check]
//! ```
//!
//! `check` prints every rule's verdict and exits 0 only when no rule failed.
//! It refuses — exit 1 — any manifest outside the profile, and any manifest
//! the C2PA reader cannot read at all. Without `--anchor`, rule 6 reads
//! "not anchored": the manifest is checked, not trusted. Exit 2 is a usage
//! or file error.

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use witness_kernel::c2pa_profile::{self, fixture, Verdict, RULES};

#[derive(Parser)]
#[command(
    name = "c2pa_profile",
    about = "Check a C2PA sidecar against the witness-manifest profile v1"
)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check a sidecar manifest against every profile rule.
    Check {
        /// The sidecar manifest (`<bundle>.c2pa`).
        #[arg(long)]
        manifest: PathBuf,
        /// The bundle the manifest signs.
        #[arg(long)]
        bundle: PathBuf,
        /// The device CA (PEM) to judge trust against (rule 6).
        #[arg(long)]
        anchor: Option<PathBuf>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the profile rules: number, failure name, statement.
    Rules,
    /// Write, or with --check compare, the committed fixture.
    Fixture {
        /// The fixture directory.
        #[arg(long, default_value = "spec/fixtures/c2pa_witness_profile_v1")]
        dir: PathBuf,
        /// Compare instead of writing; exit 1 on any difference.
        #[arg(long)]
        check: bool,
    },
}

fn run(args: Args) -> Result<ExitCode> {
    match args.cmd {
        Cmd::Rules => {
            for (n, name, text) in RULES {
                println!("{n:>2}  {name:<24} {text}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Check {
            manifest,
            bundle,
            anchor,
            json,
        } => {
            let manifest_bytes = std::fs::read(&manifest)?;
            let bundle_bytes = std::fs::read(&bundle)?;
            let anchor_pem = anchor.map(std::fs::read_to_string).transpose()?;
            let report = match c2pa_profile::check_manifest(
                &manifest_bytes,
                &bundle_bytes,
                anchor_pem.as_deref(),
            ) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("REFUSED: {e}");
                    return Ok(ExitCode::from(1));
                }
            };
            if let Some(newer) = &report.newer_profile {
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
                eprintln!(
                    "REFUSED: the manifest names {newer}, newer than this build; it is not \
                     checked here"
                );
                return Ok(ExitCode::from(1));
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for r in &report.rules {
                    let v = match r.verdict {
                        Verdict::Pass => "pass",
                        Verdict::Fail => "FAIL",
                        Verdict::NotAnchored => "not anchored",
                        _ => "unknown",
                    };
                    println!("{:>2} {:<24} {:<12} {}", r.number, r.name, v, r.detail);
                }
            }
            if report.conforms {
                // With --json, stdout is the report alone.
                let say = |line: String| {
                    if json {
                        eprintln!("{line}")
                    } else {
                        println!("{line}")
                    }
                };
                say(format!(
                    "verdict: conforms to securacv-c2pa-witness-profile:v1{}",
                    if report.anchored {
                        ", Trusted against the supplied anchor"
                    } else {
                        " (not anchored: checked, not trusted)"
                    }
                ));
                Ok(ExitCode::SUCCESS)
            } else {
                eprintln!(
                    "REFUSED: verdict: does not conform to securacv-c2pa-witness-profile:v1 — failed: {}",
                    report.failed_names().join(", ")
                );
                Ok(ExitCode::from(1))
            }
        }
        Cmd::Fixture { dir, check } => {
            if check {
                let problems = fixture::check_fixture(&dir)?;
                if problems.is_empty() {
                    println!("c2pa_profile fixture: current ({})", dir.display());
                    Ok(ExitCode::SUCCESS)
                } else {
                    for p in &problems {
                        eprintln!("c2pa_profile fixture: {p}");
                    }
                    eprintln!(
                        "regenerate: python3 -I spec/fixtures/gen_c2pa_witness_profile_v1.py && \
                         cargo run --features c2pa-export --bin c2pa_profile -- fixture"
                    );
                    Ok(ExitCode::from(1))
                }
            } else {
                fixture::write_fixture(&dir)?;
                println!("c2pa_profile fixture: written ({})", dir.display());
                Ok(ExitCode::SUCCESS)
            }
        }
    }
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}
