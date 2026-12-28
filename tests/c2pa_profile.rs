//! The C2PA witness-manifest profile v1: the committed fixture and the
//! `c2pa_profile` binary (spec/c2pa_witness_profile_v1.md).
#![cfg(feature = "c2pa-export")]

use std::path::{Path, PathBuf};
use std::process::Command;
use witness_kernel::c2pa_profile::{self, fixture, RULES};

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

/// The device verifying key (hex) a seed derives: what a verifier holds apart
/// from the manifest.
fn device_key_hex(seed: &str) -> String {
    hex::encode(
        witness_kernel::verifying_key_from_seed(seed)
            .unwrap()
            .to_bytes(),
    )
}

#[test]
fn binary_passes_the_fixture_anchored_and_unanchored() {
    let d = dir();
    // The anchor and the device key are re-derived from the fixture's
    // published test seed.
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
        .args(["--public-key", &device_key_hex(fixture::SEED)])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("Trusted against the supplied anchor")
            && stdout.contains("device-CA binding held to the supplied device key"),
        "{stdout}"
    );
    // An export is checked by rules 1 to 24; 25 to 29 are the frame kind's.
    for (n, name, _) in RULES.iter().take(c2pa_profile::EXPORT_RULE_COUNT) {
        assert!(
            stdout.contains(&format!("{n:>2} {name:<24} pass")),
            "rule {n} {name}: {stdout}"
        );
    }

    // With neither, no rule fails, and the two rules that needed something
    // from outside the manifest each say it was not given.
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
    assert_eq!(report["rules"][4]["verdict"], "not_pinned");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not anchored: checked, not trusted")
            && stderr.contains("no device key supplied"),
        "{stderr}"
    );
}

/// The fixture's manifest agrees with itself, so only a device key from
/// outside it can say it is not some other device's: held to another key,
/// rule 5 fails and the binary refuses.
#[test]
fn binary_refuses_the_fixture_under_another_devices_key() {
    let d = dir();
    let out = bin()
        .args(["check", "--manifest"])
        .arg(d.join("manifest.c2pa"))
        .arg("--bundle")
        .arg(d.join("bundle.json"))
        .args([
            "--public-key",
            &device_key_hex("devkey:test:some-other-device-0123456789abcdef"),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(" 5 device_ca_binding        FAIL")
            && stdout.contains("not the device key this check was given"),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("REFUSED") && stderr.contains("device_ca_binding"),
        "{stderr}"
    );

    // A key that is not a key is a usage error, not a verdict.
    let out = bin()
        .args(["check", "--manifest"])
        .arg(d.join("manifest.c2pa"))
        .arg("--bundle")
        .arg(d.join("bundle.json"))
        .args(["--public-key", "not-hex"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// `export_events --c2pa` holds its flags to the profile before it opens
/// anything. A ruleset id the profile does not admit is refused while the
/// database does not exist yet: no receipt was appended and no token spent
/// for a sidecar that could never be written.
#[test]
fn export_events_checks_its_flags_against_the_profile_before_it_opens_anything() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("witness.db");
    let bundle = temp.path().join("witness_export.json");
    // One byte past the profile's 128.
    let ruleset_id = format!("ruleset:{}", "x".repeat(121));
    assert_eq!(ruleset_id.len(), 129);
    let out = Command::new(env!("CARGO_BIN_EXE_export_events"))
        .arg("--db-path")
        .arg(&db)
        .arg("--output")
        .arg(&bundle)
        .args(["--device-key-seed", fixture::SEED])
        .args(["--self-export", "--c2pa", "--ui", "plain"])
        .args(["--ruleset-id", &ruleset_id])
        .env_remove("DEVICE_KEY_SEED")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("refusing to export")
            && stderr.contains("22 witness_binding_v2")
            && stderr.contains("nothing was exported"),
        "{stderr}"
    );
    assert!(!db.exists(), "the database was opened before the refusal");
    assert!(!bundle.exists(), "a bundle was written");
    assert!(
        !temp.path().join("witness_export.json.c2pa").exists(),
        "a sidecar was written"
    );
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
