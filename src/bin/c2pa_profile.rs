//! `c2pa_profile` — check a C2PA sidecar against the witness-manifest
//! profile v1 (`spec/c2pa_witness_profile_v1.md`), and keep its fixture.
//!
//! ```sh
//! c2pa_profile check --manifest export.json.c2pa --bundle export.json \
//!     [--anchor device_ca.pem] [--public-key <hex>] \
//!     [--tsa-anchor tsa_ca.pem] [--time-stamp export.json.c2pa.tsr] [--json]
//! c2pa_profile check --png --manifest <envelope>.png \
//!     [--anchor device_ca.pem] [--public-key <hex>] [--tsa-anchor tsa_ca.pem] [--json]
//! c2pa_profile time-stamp-query --manifest export.json.c2pa [--out export.json.c2pa.tsq]
//! c2pa_profile rules
//! c2pa_profile fixture [--dir spec/fixtures/c2pa_witness_profile_v1] [--check]
//! ```
//!
//! A disclosed frame (profile v1 revision 2, spec §13; `break_glass unseal
//! --c2pa-png`) carries its manifest inside the PNG, so `check` takes the
//! PNG as `--manifest` and no `--bundle`: with `--png`, or when the file
//! starts with the PNG signature and no bundle is given. The frame checker
//! is in builds with the `c2pa-media` feature.
//!
//! `check` prints every rule's verdict and exits 0 only when no rule failed.
//! It refuses — exit 1 — any manifest the C2PA reader cannot read at all, and
//! any manifest that fails a rule as that reader reports it (bytes the claim
//! signature does not cover are not read: spec, "What is not verified").
//! Exit 2 is a usage or file error.
//!
//! Exit 0 says no rule failed, not that the manifest is the device's. Two
//! rules need something from outside the manifest, and each says so when it
//! was not given: without `--anchor`, rule 6 reads "not anchored" (checked,
//! not trusted); without `--public-key`, rule 5 reads "not pinned" (the
//! device-CA binding verifies under the key the manifest names for itself,
//! which anyone's manifest does). `export_verify --c2pa-manifest` always has
//! both: it requires an anchor, and it takes the device key from the receipt
//! chain it has just checked (the key this bundle's receipt verified under).
//!
//! A time stamp (profile v1 revision 1, rules 15 and 24) is either an RFC
//! 3161 token on the claim signature or a detached token over the sidecar
//! bytes (`--time-stamp`). Without `--tsa-anchor`, rule 24 reads "not
//! anchored": the token covers what it must and its signature checks under
//! the certificate it carries, which nothing pinned. The run ends with the
//! time-stamp line, which says which. `time-stamp-query` writes the RFC 3161
//! request for a detached token (the offline flow; no network here).

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use witness_kernel::c2pa_profile::{self, fixture, Verdict, RULES};
use witness_kernel::c2pa_time_stamp;
use witness_kernel::png_chunks::PNG_SIGNATURE;

#[derive(Parser)]
#[command(
    name = "c2pa_profile",
    about = "Check a C2PA sidecar, or a disclosed frame's PNG, against the witness-manifest profile v1"
)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check a sidecar manifest, or a disclosed frame's PNG, against every
    /// profile rule.
    Check {
        /// The sidecar manifest (`<bundle>.c2pa`), or with --png a disclosed
        /// frame (`<envelope>.png`).
        #[arg(long)]
        manifest: PathBuf,
        /// The bundle the manifest signs (a sidecar only).
        #[arg(long, conflicts_with = "png")]
        bundle: Option<PathBuf>,
        /// The manifest is embedded in the PNG given as --manifest (a
        /// disclosed frame, spec §13). Implied when the file starts with the
        /// PNG signature and no --bundle is given.
        #[arg(long)]
        png: bool,
        /// The device CA (PEM) to judge trust against (rule 6).
        #[arg(long)]
        anchor: Option<PathBuf>,
        /// The device's Ed25519 verifying key (hex), as `log_verify
        /// --public-key` takes it, to hold the device-CA binding to (rule 5).
        #[arg(long, value_name = "HEX")]
        public_key: Option<String>,
        /// The TSA anchor (PEM: the TSA's CA, or its certificate) a time
        /// stamp's TSA must chain to (rule 24).
        #[arg(long, value_name = "PEM")]
        tsa_anchor: Option<PathBuf>,
        /// A detached time stamp over the sidecar bytes: a DER
        /// `TimeStampResp` (`.tsr`) or a bare token.
        #[arg(long, value_name = "FILE")]
        time_stamp: Option<PathBuf>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write the RFC 3161 request for a detached time stamp over the
    /// sidecar's bytes (no nonce, certificate requested). Submit it to a TSA
    /// from any machine and keep the reply beside the sidecar.
    TimeStampQuery {
        /// The sidecar manifest (`<bundle>.c2pa`).
        #[arg(long)]
        manifest: PathBuf,
        /// Where to write the request (default `<manifest>.tsq`).
        #[arg(long)]
        out: Option<PathBuf>,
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
        /// The disclosed-frame fixture (spec §13), written and checked in
        /// builds with the `c2pa-media` feature.
        #[arg(long, default_value = "spec/fixtures/c2pa_witness_profile_v1_frame")]
        frame_dir: PathBuf,
        /// With --check: also check the time-stamped fixture (spec §12),
        /// which reads the base fixture's bundle and manifest. It is written
        /// only by the ignored test in `tests/c2pa_time_stamp.rs` (a local
        /// TSA under openssl), never by this command.
        #[arg(
            long,
            default_value = "spec/fixtures/c2pa_witness_profile_v1_time_stamp"
        )]
        time_stamp_dir: PathBuf,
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
        Cmd::TimeStampQuery { manifest, out } => {
            let manifest_bytes = std::fs::read(&manifest)?;
            let (digest, query) = c2pa_time_stamp::detached_request(&manifest_bytes);
            let out = out.unwrap_or_else(|| {
                let mut name = manifest.file_name().unwrap_or_default().to_os_string();
                name.push(".tsq");
                manifest.with_file_name(name)
            });
            std::fs::write(&out, &query)?;
            let reply = {
                let mut name = manifest.file_name().unwrap_or_default().to_os_string();
                name.push(".tsr");
                manifest.with_file_name(name)
            };
            println!(
                "time-stamp query for sha256:{} (the sidecar's bytes) written to {}",
                hex::encode(digest),
                out.display()
            );
            println!(
                "submit it from any machine, e.g.:\n  curl -s -H 'Content-Type: \
                 application/timestamp-query' --data-binary @{} <TSA URL> > {}\nthen check it: \
                 c2pa_profile check --manifest {} --bundle <bundle> --time-stamp {} \
                 --tsa-anchor <TSA CA PEM>",
                out.display(),
                reply.display(),
                manifest.display(),
                reply.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Check {
            manifest,
            bundle,
            png,
            anchor,
            public_key,
            tsa_anchor,
            time_stamp,
            json,
        } => {
            let manifest_bytes = std::fs::read(&manifest)?;
            let is_png = png || (bundle.is_none() && manifest_bytes.starts_with(&PNG_SIGNATURE));
            let bundle_bytes = match (&bundle, is_png) {
                (Some(path), false) => Some(std::fs::read(path)?),
                (None, false) => {
                    return Err(anyhow!(
                        "--bundle is required for a sidecar manifest (a disclosed frame's PNG \
                         takes --png)"
                    ))
                }
                (_, true) => None,
            };
            let anchor_pem = anchor.map(std::fs::read_to_string).transpose()?;
            let tsa_anchor_pem = tsa_anchor.map(std::fs::read_to_string).transpose()?;
            let detached = time_stamp.map(std::fs::read).transpose()?;
            let device_key: Option<[u8; 32]> = public_key
                .map(|text| {
                    hex::decode(text.trim())
                        .ok()
                        .and_then(|bytes| bytes.try_into().ok())
                        .ok_or_else(|| {
                            anyhow!(
                                "--public-key must be an Ed25519 verifying key as 64 hex \
                                 characters"
                            )
                        })
                })
                .transpose()?;
            let inputs = c2pa_profile::CheckInputs {
                anchor_pem: anchor_pem.as_deref(),
                device_key: device_key.as_ref(),
                tsa_anchor_pem: tsa_anchor_pem.as_deref(),
                detached_time_stamp: detached.as_deref(),
            };
            let checked = match &bundle_bytes {
                Some(bundle_bytes) => {
                    c2pa_profile::check_manifest_with(&manifest_bytes, bundle_bytes, &inputs)
                }
                None => check_png(&manifest_bytes, &inputs),
            };
            let report = match checked {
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
                        Verdict::NotPinned => "not pinned",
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
                let trust = if report.anchored {
                    "Trusted against the supplied anchor"
                } else {
                    "not anchored: checked, not trusted"
                };
                let pin = if device_key.is_some() {
                    "device-CA binding held to the supplied device key"
                } else {
                    "no device key supplied: device-CA binding checked only under the key the \
                     manifest names"
                };
                say(format!(
                    "verdict: conforms to securacv-c2pa-witness-profile:v1 ({trust}; {pin})"
                ));
                say(report.time_stamp_line());
                Ok(ExitCode::SUCCESS)
            } else {
                eprintln!(
                    "REFUSED: verdict: does not conform to securacv-c2pa-witness-profile:v1 — failed: {}",
                    report.failed_names().join(", ")
                );
                Ok(ExitCode::from(1))
            }
        }
        Cmd::Fixture {
            dir,
            check,
            time_stamp_dir,
            frame_dir,
        } => {
            if check {
                let mut problems = fixture::check_fixture(&dir)?;
                let time_stamped = time_stamp_dir.exists();
                if time_stamped {
                    problems.extend(
                        fixture::check_time_stamped_fixture(&time_stamp_dir, &dir)?
                            .into_iter()
                            .map(|p| format!("{}: {p}", time_stamp_dir.display())),
                    );
                }
                #[cfg(feature = "c2pa-media")]
                let frame_note = {
                    problems.extend(
                        fixture::check_frame_fixture(&frame_dir)?
                            .into_iter()
                            .map(|p| format!("{}: {p}", frame_dir.display())),
                    );
                    format!(", {}", frame_dir.display())
                };
                #[cfg(not(feature = "c2pa-media"))]
                let frame_note = format!(
                    "; {} not checked: this build has no c2pa-media feature",
                    frame_dir.display()
                );
                if problems.is_empty() {
                    // Name only what was read: a directory that is not there
                    // was not checked, and the line says so.
                    if time_stamped {
                        println!(
                            "c2pa_profile fixture: current ({}, {}{frame_note})",
                            dir.display(),
                            time_stamp_dir.display()
                        );
                    } else {
                        println!(
                            "c2pa_profile fixture: current ({}{frame_note}); the time-stamped \
                             fixture was not checked, {} does not exist",
                            dir.display(),
                            time_stamp_dir.display()
                        );
                    }
                    Ok(ExitCode::SUCCESS)
                } else {
                    for p in &problems {
                        eprintln!("c2pa_profile fixture: {p}");
                    }
                    eprintln!(
                        "regenerate: python3 -I spec/fixtures/gen_c2pa_witness_profile_v1.py && \
                         cargo run --features c2pa-export --bin c2pa_profile -- fixture; then \
                         the time-stamped one (it covers the base manifest): \
                         SECURACV_WRITE_TIME_STAMP_FIXTURE=1 cargo test --features c2pa-export \
                         --test c2pa_time_stamp -- --ignored write_time_stamped_fixture; the \
                         frame fixture: cargo run --features c2pa-media --bin c2pa_profile -- \
                         fixture"
                    );
                    Ok(ExitCode::from(1))
                }
            } else {
                fixture::write_fixture(&dir)?;
                println!("c2pa_profile fixture: written ({})", dir.display());
                #[cfg(feature = "c2pa-media")]
                {
                    fixture::write_frame_fixture(&frame_dir)?;
                    println!("c2pa_profile fixture: written ({})", frame_dir.display());
                }
                #[cfg(not(feature = "c2pa-media"))]
                let _ = frame_dir;
                Ok(ExitCode::SUCCESS)
            }
        }
    }
}

/// Check a disclosed frame's PNG (the frame kind needs `c2pa-media`).
#[cfg(feature = "c2pa-media")]
fn check_png(
    png_bytes: &[u8],
    inputs: &c2pa_profile::CheckInputs<'_>,
) -> Result<c2pa_profile::ProfileReport> {
    c2pa_profile::check_png(png_bytes, inputs)
}

#[cfg(not(feature = "c2pa-media"))]
fn check_png(
    _png_bytes: &[u8],
    _inputs: &c2pa_profile::CheckInputs<'_>,
) -> Result<c2pa_profile::ProfileReport> {
    Err(anyhow!(
        "a disclosed frame's PNG needs the frame checker: rebuild with --features c2pa-media"
    ))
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
