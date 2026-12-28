//! The C2PA witness-manifest profile v1: the committed fixture and the
//! `c2pa_profile` binary (spec/c2pa_witness_profile_v1.md).
#![cfg(feature = "c2pa-export")]

use std::path::{Path, PathBuf};
use std::process::Command;
use witness_kernel::c2pa_profile::{fixture, RULES};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/fixtures/c2pa_witness_profile_v1")
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_c2pa_profile"))
}

/// The committed fixture is what this build produces: a fresh manifest reads
/// to view.json, and the committed manifest reads to view.json and report.json.
#[test]
fn committed_fixture_is_current() {
    let problems = fixture::check_fixture(&dir()).expect("fixture readable");
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn binary_passes_the_fixture_anchored_and_unanchored() {
    let d = dir();
    // The anchor is re-derived from the fixture's published test seed.
    let temp = tempfile::tempdir().unwrap();
    let anchor = temp.path().join("device_ca.pem");
    std::fs::write(
        &anchor,
        witness_kernel::c2pa_export::ca_anchor_from_seed(fixture::SEED).unwrap(),
    )
    .unwrap();
    let out = bin()
        .args(["check", "--manifest"])
        .arg(d.join("manifest.c2pa"))
        .arg("--bundle")
        .arg(d.join("bundle.json"))
        .arg("--anchor")
        .arg(&anchor)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("Trusted against the supplied anchor"),
        "{stdout}"
    );
    for (n, name, _) in RULES {
        assert!(
            stdout.contains(&format!("{n:>2} {name:<24} pass")),
            "rule {n} {name}: {stdout}"
        );
    }

    let out = bin()
        .args(["check", "--manifest"])
        .arg(d.join("manifest.c2pa"))
        .arg("--bundle")
        .arg(d.join("bundle.json"))
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["anchored"], false);
    assert_eq!(report["rules"][5]["verdict"], "not_anchored");
}

#[test]
fn binary_refuses_a_manifest_over_other_bytes() {
    let d = dir();
    let temp = tempfile::tempdir().unwrap();
    let other = temp.path().join("other.json");
    let mut bytes = std::fs::read(d.join("bundle.json")).unwrap();
    bytes.extend_from_slice(b" ");
    std::fs::write(&other, bytes).unwrap();
    let out = bin()
        .args(["check", "--manifest"])
        .arg(d.join("manifest.c2pa"))
        .arg("--bundle")
        .arg(&other)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("REFUSED"));
}

#[test]
fn binary_refuses_bytes_that_are_not_a_manifest() {
    let d = dir();
    let out = bin()
        .args(["check", "--manifest"])
        .arg(d.join("bundle.json"))
        .arg("--bundle")
        .arg(d.join("bundle.json"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn rules_subcommand_lists_every_rule() {
    let out = bin().arg("rules").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), RULES.len());
}
