//! The RFC 3161 time stamp on C2PA witness manifests (profile v1 revision 1,
//! `spec/c2pa_witness_profile_v1.md` §12; item 6's CC3).
//!
//! No network: a token is minted by a throwaway local TSA under `openssl`
//! (`tests/common`, the anchoring tests' recipe), and every test that needs
//! one is skipped when `openssl` is not on PATH. The committed time-stamped
//! fixture is checked without `openssl`.
#![cfg(feature = "c2pa-export")]

mod common;

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use witness_kernel::c2pa_export::{
    credentials_from_seed, sign_export_sidecar, sign_export_sidecar_time_stamped, AuthMode,
    C2paCredentials, ClaimTimeStamp, ProfileInputs, TimeStampRequester,
};
use witness_kernel::c2pa_profile::{
    self, check_manifest_with, fixture, CheckContext, CheckInputs, ProfileReport, Verdict,
};
use witness_kernel::c2pa_time_stamp;

const SEED: &str = "devkey:test:c2pa-0123456789abcdef0123456789abcdef";
const BUNDLE: &[u8] = br#"{"artifact":{"batches":[]},"note":"time-stamp test bundle"}"#;

/// Hashes derived at runtime (never a literal that reads as key material).
fn h(tag: &str) -> [u8; 32] {
    Sha256::digest(tag.as_bytes()).into()
}

fn inputs() -> ProfileInputs {
    ProfileInputs {
        receipt_entry_hash: h("receipt"),
        artifact_hash: h("artifact"),
        auth_mode: AuthMode::SelfExport,
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: h("ruleset"),
        kernel_version: "0.0.0-test".to_string(),
        redactions: Vec::new(),
    }
}

fn creds() -> C2paCredentials {
    credentials_from_seed(SEED).expect("credentials")
}

/// A local TSA: a root CA and a timestamping leaf under it. `None` without
/// openssl.
struct LocalTsa {
    _dir: tempfile::TempDir,
    tsa: Arc<Mutex<common::ThrowawayTsa>>,
    anchor_pem: String,
    fingerprint: String,
}

impl LocalTsa {
    fn new(cn: &str) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let root = common::SharedRoot::new(&dir.path().join("root"))?;
        let tsa = common::ThrowawayTsa::new_under_shared_root(&dir.path().join("tsa"), cn, &root)?;
        let anchor_pem = std::fs::read_to_string(root.ca_path()).unwrap();
        let fingerprint = tsa.fingerprint_hex();
        Some(Self {
            _dir: dir,
            tsa: Arc::new(Mutex::new(tsa)),
            anchor_pem,
            fingerprint,
        })
    }

    /// A requester that stamps exactly the digest it is asked for.
    fn requester(&self) -> TimeStampRequester {
        let tsa = self.tsa.clone();
        Arc::new(move |d: &[u8; 32]| Ok(tsa.lock().unwrap().mint_response(d).0))
    }

    /// A requester that stamps some other digest (a reply for other bytes).
    fn wrong_requester(&self) -> TimeStampRequester {
        let tsa = self.tsa.clone();
        Arc::new(move |_: &[u8; 32]| Ok(tsa.lock().unwrap().mint_response(&h("other bytes")).0))
    }

    fn reply_over(&self, bytes: &[u8]) -> Vec<u8> {
        self.tsa
            .lock()
            .unwrap()
            .mint_response(&Sha256::digest(bytes).into())
            .0
    }

    fn time_stamp(&self) -> ClaimTimeStamp {
        ClaimTimeStamp {
            request: self.requester(),
            tsa_anchor_pem: self.anchor_pem.clone(),
        }
    }
}

macro_rules! local_tsa {
    ($cn:expr) => {
        match LocalTsa::new($cn) {
            Some(t) => t,
            None => {
                eprintln!("skipping: openssl not available");
                return;
            }
        }
    };
}

fn check(
    manifest: &[u8],
    c: &C2paCredentials,
    tsa_anchor: Option<&str>,
    detached: Option<&[u8]>,
) -> ProfileReport {
    check_manifest_with(
        manifest,
        BUNDLE,
        &CheckInputs {
            anchor_pem: Some(&c.ca_cert_pem),
            device_key: Some(&c.device_public_key),
            tsa_anchor_pem: tsa_anchor,
            detached_time_stamp: detached,
        },
    )
    .expect("readable")
}

#[track_caller]
fn assert_only(report: &ProfileReport, name: &str) {
    assert_eq!(
        report.failed_names(),
        vec![name],
        "{:#?}",
        report.failures()
    );
}

// ── No token ───────────────────────────────────────────────────────────────

/// An export with no TSA gets no token and stays inside the profile; the
/// line says there is none. Old manifests read the same way.
#[test]
fn no_token_conforms_and_the_line_says_none() {
    let c = creds();
    let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
    for tsa_anchor in [
        None,
        Some("-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n"),
    ] {
        let report = check(&manifest, &c, tsa_anchor, None);
        assert!(report.conforms, "{:#?}", report.failures());
        assert_eq!(report.time_stamp_verdict(), Some(Verdict::Pass));
        assert!(report.time_stamps.is_empty());
        assert!(
            report.time_stamp_line().starts_with("time stamp: none"),
            "{}",
            report.time_stamp_line()
        );
    }
}

// ── On the claim signature ─────────────────────────────────────────────────

#[test]
fn an_anchored_token_on_the_claim_signature_passes() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let c = creds();
    let manifest = sign_export_sidecar_time_stamped(BUNDLE, &c, &inputs(), &tsa.time_stamp())
        .expect("time-stamped");

    let anchored = check(&manifest, &c, Some(&tsa.anchor_pem), None);
    assert!(anchored.conforms, "{:#?}", anchored.failures());
    assert_eq!(anchored.time_stamp_verdict(), Some(Verdict::Pass));
    let ts = &anchored.time_stamps[0];
    assert_eq!(ts.placement, c2pa_time_stamp::PLACEMENT_CLAIM_SIGNATURE);
    assert_eq!(ts.header.as_deref(), Some(c2pa_time_stamp::HEADER_V2));
    assert!(ts.covers());
    assert_eq!(ts.signature, "validated");
    assert_eq!(ts.tsa_trust.as_deref(), Some("trusted"));
    let token = ts.token.as_ref().unwrap();
    assert_eq!(
        token.tsa_signer_sha256.as_deref(),
        Some(tsa.fingerprint.as_str())
    );
    let line = anchored.time_stamp_line();
    assert!(
        line.contains("on the claim signature")
            && line.contains("SecuraCV Test TSA")
            && line.ends_with("checked against the pinned TSA certificate"),
        "{line}"
    );
    assert!(!line.contains("verified"), "{line}");
    // Rule 15 admits the one token; the reader still reads Trusted.
    assert_eq!(anchored.rules[14].verdict, Verdict::Pass);

    // Without the TSA anchor: present, checked, not anchored, not a failure.
    let unanchored = check(&manifest, &c, None, None);
    assert!(unanchored.conforms, "{:#?}", unanchored.failures());
    assert_eq!(unanchored.time_stamp_verdict(), Some(Verdict::NotAnchored));
    assert!(
        unanchored.rules[23]
            .detail
            .contains("time stamp present, TSA not anchored"),
        "{}",
        unanchored.rules[23].detail
    );
    assert!(unanchored.time_stamp_line().contains("TSA not anchored"));

    // The pre-profile verifier reads it as before: the token sits outside
    // the claim signature's signed bytes.
    let report =
        witness_kernel::c2pa_export::verify_export_sidecar(&manifest, BUNDLE, &c.ca_cert_pem)
            .unwrap();
    assert_eq!(
        report.state,
        witness_kernel::c2pa_export::C2paValidationState::Trusted
    );
}

#[test]
fn a_token_under_another_tsa_anchor_fails_rule_24() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let other = local_tsa!("Some Other TSA");
    let c = creds();
    let manifest =
        sign_export_sidecar_time_stamped(BUNDLE, &c, &inputs(), &tsa.time_stamp()).unwrap();
    let report = check(&manifest, &c, Some(&other.anchor_pem), None);
    assert_only(&report, "time_stamp_checked");
    assert!(
        report.rules[23]
            .detail
            .contains("does not chain to the supplied TSA anchor"),
        "{}",
        report.rules[23].detail
    );
    // And the writer refuses to write a token its configured TSA anchor does
    // not hold.
    let err = sign_export_sidecar_time_stamped(
        BUNDLE,
        &c,
        &inputs(),
        &ClaimTimeStamp {
            request: tsa.requester(),
            tsa_anchor_pem: other.anchor_pem.clone(),
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("time_stamp_checked"), "{err}");
}

/// A reply over other bytes: the writer never lets it into a manifest.
#[test]
fn a_token_over_other_bytes_is_refused_by_the_writer() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let c = creds();
    let err = sign_export_sidecar_time_stamped(
        BUNDLE,
        &c,
        &inputs(),
        &ClaimTimeStamp {
            request: tsa.wrong_requester(),
            tsa_anchor_pem: tsa.anchor_pem.clone(),
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("covers other bytes, not the claim signature"),
        "{err}"
    );
}

/// The writer's reply check: the kernel client holds a reply to the digest
/// and to the anchor policy entry's `cert_sha256` pins.
#[test]
fn the_reply_check_holds_digest_and_pins() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let digest = h("a countersignature");
    let reply = tsa.reply_over(b"a countersignature");
    c2pa_time_stamp::check_reply(&reply, &digest, None, &[]).unwrap();
    c2pa_time_stamp::check_reply(
        &reply,
        &digest,
        None,
        std::slice::from_ref(&tsa.fingerprint),
    )
    .unwrap();
    let err = c2pa_time_stamp::check_reply(&reply, &digest, None, &[hex::encode(h("pin"))])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not one of the entry's cert_sha256 pins"),
        "{err}"
    );
    let err = c2pa_time_stamp::check_reply(&reply, &h("else"), None, &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("imprint mismatch"), "{err}");
}

/// A genTime outside the stated bound: later than the checker's clock by
/// more than one bucket (here, a checker whose clock reads 2026-01-01).
#[test]
fn a_gen_time_out_of_bound_fails_rule_24() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let c = creds();
    let manifest =
        sign_export_sidecar_time_stamped(BUNDLE, &c, &inputs(), &tsa.time_stamp()).unwrap();
    let view = c2pa_profile::inspect_with(
        &manifest,
        BUNDLE,
        Some(&c.ca_cert_pem),
        Some(&tsa.anchor_pem),
        None,
    )
    .unwrap();
    let ctx = |now_unix| CheckContext {
        bundle_sha256: Sha256::digest(BUNDLE).into(),
        anchored: true,
        device_key: Some(c.device_public_key),
        tsa_anchored: true,
        now_unix,
    };
    assert!(c2pa_profile::check_view(&view, &ctx(c2pa_profile::now_unix())).conforms);
    let report = c2pa_profile::check_view(&view, &ctx(c2pa_time_stamp::EARLIEST_GEN_TIME_UNIX));
    assert_only(&report, "time_stamp_checked");
    assert!(
        report.rules[23]
            .detail
            .contains("past this checker's clock"),
        "{}",
        report.rules[23].detail
    );
}

// ── Detached ───────────────────────────────────────────────────────────────

/// The offline flow: an export with no network, a request for its sidecar
/// bytes, a reply from elsewhere, checked beside the unchanged sidecar.
#[test]
fn the_detached_flow_time_stamps_an_offline_sidecar() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let c = creds();
    let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
    let (digest, query) = c2pa_time_stamp::detached_request(&manifest);
    assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(&manifest)));

    // The request is byte for byte what openssl writes for the file.
    let temp = tempfile::tempdir().unwrap();
    let sidecar = temp.path().join("export.json.c2pa");
    std::fs::write(&sidecar, &manifest).unwrap();
    let out = Command::new("openssl")
        .args(["ts", "-query", "-data"])
        .arg(&sidecar)
        .args(["-sha256", "-cert", "-no_nonce"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, query);

    let reply = tsa.reply_over(&manifest);
    let report = check(&manifest, &c, Some(&tsa.anchor_pem), Some(&reply));
    assert!(report.conforms, "{:#?}", report.failures());
    assert_eq!(report.time_stamp_verdict(), Some(Verdict::Pass));
    assert_eq!(report.rules[14].detail, "one time stamp, detached");
    let line = report.time_stamp_line();
    assert!(
        line.contains("detached, over the sidecar bytes")
            && line.ends_with("checked against the pinned TSA certificate"),
        "{line}"
    );
    // A bare token reads the same as the reply it came in.
    let token = witness_kernel::tsa::parse_response(&reply)
        .unwrap()
        .token_der;
    assert!(check(&manifest, &c, Some(&tsa.anchor_pem), Some(&token)).conforms);

    // Over other bytes (the bundle, not the sidecar): refused.
    let wrong = tsa.reply_over(BUNDLE);
    let report = check(&manifest, &c, Some(&tsa.anchor_pem), Some(&wrong));
    assert_only(&report, "time_stamp_checked");
    assert!(report.rules[23]
        .detail
        .contains("covers other bytes, not the sidecar bytes"));
    // Any change to the sidecar bytes, signed or not, breaks the cover.
    let mut altered = manifest.clone();
    let last = altered.len() - 1;
    altered[last] ^= 1;
    let altered_check = c2pa_profile::check_manifest_with(
        &altered,
        BUNDLE,
        &CheckInputs {
            anchor_pem: Some(&c.ca_cert_pem),
            device_key: Some(&c.device_public_key),
            tsa_anchor_pem: Some(&tsa.anchor_pem),
            detached_time_stamp: Some(&reply),
        },
    );
    if let Ok(r) = altered_check {
        assert!(r.failed_names().contains(&"time_stamp_checked"));
    }
}

/// At most one time stamp: a detached token beside a manifest that already
/// carries one on its claim signature is a second, and rule 15 refuses it.
#[test]
fn two_time_stamps_are_refused_by_rule_15() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let c = creds();
    let manifest =
        sign_export_sidecar_time_stamped(BUNDLE, &c, &inputs(), &tsa.time_stamp()).unwrap();
    let reply = tsa.reply_over(&manifest);
    let report = check(&manifest, &c, Some(&tsa.anchor_pem), Some(&reply));
    assert_only(&report, "countersignature_absent");
    assert!(report.time_stamp_line().contains("and 1 more: rule 15"));
}

// ── The binary ─────────────────────────────────────────────────────────────

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_c2pa_profile"))
}

#[test]
fn the_binary_prints_the_time_stamp_line_and_writes_the_query() {
    let tsa = local_tsa!("SecuraCV Test TSA");
    let c = creds();
    let temp = tempfile::tempdir().unwrap();
    let p = |n: &str| temp.path().join(n);
    let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
    std::fs::write(p("b.json"), BUNDLE).unwrap();
    std::fs::write(p("b.json.c2pa"), &manifest).unwrap();
    std::fs::write(p("tsa.pem"), &tsa.anchor_pem).unwrap();

    let out = bin()
        .args(["time-stamp-query", "--manifest"])
        .arg(p("b.json.c2pa"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let query = std::fs::read(p("b.json.c2pa.tsq")).unwrap();
    assert_eq!(query, c2pa_time_stamp::detached_request(&manifest).1);
    std::fs::write(p("b.json.c2pa.tsr"), tsa.reply_over(&manifest)).unwrap();

    let run = |extra: &[&Path]| {
        let mut cmd = bin();
        cmd.args(["check", "--manifest"])
            .arg(p("b.json.c2pa"))
            .arg("--bundle")
            .arg(p("b.json"));
        for (flag, path) in ["--time-stamp", "--tsa-anchor"].iter().zip(extra) {
            cmd.arg(flag).arg(path);
        }
        cmd.output().unwrap()
    };
    let tsr = p("b.json.c2pa.tsr");
    let pem = p("tsa.pem");
    let anchored = run(&[&tsr, &pem]);
    let text = String::from_utf8_lossy(&anchored.stdout);
    assert!(anchored.status.success(), "{text}");
    assert!(text.contains("24 time_stamp_checked"), "{text}");
    assert!(
        text.lines().any(|l| l.starts_with("time stamp: genTime")
            && l.ends_with("checked against the pinned TSA certificate")),
        "{text}"
    );
    let unanchored = run(&[&tsr]);
    let text = String::from_utf8_lossy(&unanchored.stdout);
    assert!(unanchored.status.success(), "{text}");
    assert!(text.contains("not anchored"), "{text}");
    let none = run(&[]);
    let text = String::from_utf8_lossy(&none.stdout);
    assert!(text.contains("time stamp: none"), "{text}");
}

// ── The committed time-stamped fixture ─────────────────────────────────────

fn fixture_dirs() -> (PathBuf, PathBuf) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/fixtures");
    (
        root.join("c2pa_witness_profile_v1_time_stamp"),
        root.join("c2pa_witness_profile_v1"),
    )
}

/// The committed files still read and check to the committed JSON (no
/// openssl needed: the token and the TSA anchor are committed).
#[test]
fn committed_time_stamped_fixture_is_current() {
    let (dir, base) = fixture_dirs();
    let problems = fixture::check_time_stamped_fixture(&dir, &base).expect("fixture readable");
    assert!(problems.is_empty(), "{problems:#?}");
    let report: ProfileReport =
        serde_json::from_slice(&std::fs::read(dir.join("report.json")).unwrap()).unwrap();
    assert_eq!(report.time_stamp_verdict(), Some(Verdict::Pass));
    assert_eq!(report.time_stamps.len(), 1);
}

/// A time stamp stays checkable after its TSA's certificates expire: rule 24
/// reads them at the token's `genTime`, not at the time of checking. The
/// committed token is a detached reply over the base fixture's sidecar, from
/// a throwaway TSA whose root and leaf were issued for two minutes
/// (`tests/fixtures/c2pa_time_stamp_expired_tsa/`). No openssl needed.
#[test]
fn a_token_outlives_its_tsa_certificates() {
    let (_, base) = fixture_dirs();
    let dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c2pa_time_stamp_expired_tsa");
    let manifest = std::fs::read(base.join("manifest.c2pa")).unwrap();
    let bundle = std::fs::read(base.join("bundle.json")).unwrap();
    let token = std::fs::read(dir.join("detached.tsr")).unwrap();
    let anchor = std::fs::read_to_string(dir.join("tsa_anchor.crt")).unwrap();

    // The case under test, not an accident: the TSA's root has expired.
    let (_, pem) = x509_parser::pem::parse_x509_pem(anchor.as_bytes()).expect("anchor PEM");
    let root = pem.parse_x509().expect("anchor certificate");
    let not_before = root.validity().not_before.timestamp();
    let not_after = root.validity().not_after.timestamp();
    assert!(
        not_after < c2pa_profile::now_unix(),
        "this fixture's TSA root must have expired (see its README)"
    );

    let c = credentials_from_seed(fixture::SEED).expect("credentials");
    let report = check_manifest_with(
        &manifest,
        &bundle,
        &CheckInputs {
            anchor_pem: Some(&c.ca_cert_pem),
            device_key: Some(&c.device_public_key),
            tsa_anchor_pem: Some(&anchor),
            detached_time_stamp: Some(&token),
        },
    )
    .expect("readable");
    let [ts] = report.time_stamps.as_slice() else {
        panic!("one time stamp expected, read {}", report.time_stamps.len());
    };
    assert!(
        ts.covers(),
        "the token no longer covers the base fixture's manifest.c2pa: mint a new one \
         (tests/fixtures/c2pa_time_stamp_expired_tsa/README.md)"
    );
    // The token was made while the certificates were valid.
    let gen_time = ts
        .token
        .as_ref()
        .and_then(|t| t.gen_time_unix)
        .expect("genTime");
    assert!((not_before..=not_after).contains(&gen_time));

    assert!(report.conforms, "{:#?}", report.failures());
    assert_eq!(report.time_stamp_verdict(), Some(Verdict::Pass));
    assert_eq!(ts.signature, "validated");
    assert_eq!(ts.tsa_trust.as_deref(), Some("trusted"));
    assert!(
        report
            .time_stamp_line()
            .contains("checked against the pinned TSA certificate"),
        "{}",
        report.time_stamp_line()
    );
}

/// `fixture --check` names what it read: with the time-stamped directory
/// absent it says that fixture was not checked, and does not list it as
/// current.
#[test]
fn the_fixture_check_names_only_the_directories_it_read() {
    let (dir, base) = fixture_dirs();
    let run = |time_stamp_dir: &Path| {
        let out = bin()
            .args(["fixture", "--check", "--dir"])
            .arg(&base)
            .arg("--time-stamp-dir")
            .arg(time_stamp_dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    };
    let both = run(&dir);
    assert!(
        both.contains(&format!("current ({}, {}", base.display(), dir.display())),
        "{both}"
    );
    // A build without c2pa-media says the frame fixture was not checked;
    // what matters here is the time-stamped one.
    assert!(
        !both.contains("time-stamped fixture was not checked"),
        "{both}"
    );

    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("not-there");
    let one = run(&missing);
    assert!(
        one.contains(&format!("current ({}", base.display()))
            && !one.contains(&dir.display().to_string()),
        "{one}"
    );
    assert!(
        one.contains("the time-stamped fixture was not checked"),
        "{one}"
    );
    assert!(
        one.contains(&format!("{} does not exist", missing.display())),
        "{one}"
    );
}

/// Writes the time-stamped fixture with a fresh local TSA. Run by hand:
/// `SECURACV_WRITE_TIME_STAMP_FIXTURE=1 cargo test --features c2pa-export
/// --test c2pa_time_stamp -- --ignored write_time_stamped_fixture`.
#[test]
#[ignore = "writes the committed fixture; run by hand"]
fn write_time_stamped_fixture() {
    if std::env::var_os("SECURACV_WRITE_TIME_STAMP_FIXTURE").is_none() {
        eprintln!("set SECURACV_WRITE_TIME_STAMP_FIXTURE=1 to write the fixture");
        return;
    }
    let tsa = local_tsa!("SecuraCV Fixture TSA (test only)");
    let (dir, base) = fixture_dirs();
    fixture::write_time_stamped_fixture(&dir, &base, &tsa.time_stamp()).unwrap();
}

// ── export_events --c2pa-tsa ───────────────────────────────────────────────

fn write_policy(dir: &Path, url: &str, ca_pem: &str) -> PathBuf {
    std::fs::write(dir.join("tsa_ca.pem"), ca_pem).unwrap();
    let policy = serde_json::json!({
        "format": "securacv-anchor-policy:v1",
        "tsas": [{
            "name": "local",
            "role": "independent",
            "url": url,
            "ca": "tsa_ca.pem",
            "allow_http": true,
        }],
        "require_roles": ["independent"],
        "min_distinct_tsas": 1,
    });
    let path = dir.join("anchor-policy.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&policy).unwrap()).unwrap();
    path
}

fn export_events(temp: &Path, policy: &Path, name: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_export_events"))
        .arg("--db-path")
        .arg(temp.join("witness.db"))
        .arg("--output")
        .arg(temp.join("export.json"))
        .args(["--device-key-seed", fixture::SEED])
        .args(["--self-export", "--c2pa", "--ui", "plain"])
        .args(["--c2pa-tsa", name])
        .arg("--c2pa-tsa-policy")
        .arg(policy)
        .env_remove("DEVICE_KEY_SEED")
        // A loopback TSA is asked directly, whatever proxy the environment
        // names.
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .output()
        .unwrap()
}

/// A TSA name the policy does not declare is refused before the database is
/// opened: nothing exported, no receipt spent.
#[test]
fn export_events_refuses_an_unknown_tsa_before_it_opens_anything() {
    let temp = tempfile::tempdir().unwrap();
    let policy = write_policy(temp.path(), "https://tsa.invalid/tsr", "not read");
    let out = export_events(temp.path(), &policy, "elsewhere");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no such TSA"), "{stderr}");
    assert!(!temp.path().join("witness.db").exists());
}

/// A build without the `tsa` feature has no client to ask with: the flag is
/// refused where an unknown name is, before the database is opened, and the
/// message names the offline path.
#[cfg(not(feature = "tsa"))]
#[test]
fn export_events_without_a_tsa_client_refuses_the_flag_before_it_opens_anything() {
    let temp = tempfile::tempdir().unwrap();
    let policy = write_policy(temp.path(), "https://tsa.invalid/tsr", &creds().ca_cert_pem);
    let out = export_events(temp.path(), &policy, "local");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("this build has no TSA client"), "{stderr}");
    assert!(stderr.contains("nothing was exported"), "{stderr}");
    assert!(stderr.contains("c2pa_profile time-stamp-query"), "{stderr}");
    assert!(!temp.path().join("witness.db").exists());
    assert!(!temp.path().join("export.json").exists());
    assert!(!temp.path().join("export.json.c2pa").exists());
}

/// A TSA that does not answer costs the token, never the sidecar: the export
/// succeeds, the sidecar is written without a time stamp and stays inside
/// the profile, and the run says so and names the detached flow.
#[cfg(feature = "tsa")]
#[test]
fn export_events_writes_the_sidecar_without_a_token_when_the_tsa_fails() {
    let temp = tempfile::tempdir().unwrap();
    // A loopback port nothing listens on: bound to learn a free one, then
    // closed again.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    // The entry's CA has to be a readable file. No token comes back, so
    // nothing is ever chained to it: the device CA stands in.
    let c = credentials_from_seed(fixture::SEED).expect("credentials");
    let policy = write_policy(
        temp.path(),
        &format!("http://127.0.0.1:{port}/tsr"),
        &c.ca_cert_pem,
    );
    let out = export_events(temp.path(), &policy, "local");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let note = stdout
        .lines()
        .find(|l| l.contains("c2pa: time stamp:"))
        .unwrap_or_else(|| panic!("no time-stamp line in:\n{stdout}"));
    assert!(note.contains("time stamp: none"), "{note}");
    assert!(
        note.contains("TSA entry \"local\" gave no token that checks"),
        "{note}"
    );
    assert!(
        note.contains("the sidecar was written without one"),
        "{note}"
    );
    assert!(note.contains("c2pa_profile time-stamp-query"), "{note}");
    assert!(!note.contains("genTime"), "{note}");

    let bundle = std::fs::read(temp.path().join("export.json")).unwrap();
    let manifest = std::fs::read(temp.path().join("export.json.c2pa")).unwrap();
    assert!(c2pa_time_stamp::embedded_tokens(&manifest)
        .unwrap()
        .is_empty());
    let report = check_manifest_with(
        &manifest,
        &bundle,
        &CheckInputs {
            anchor_pem: Some(&c.ca_cert_pem),
            device_key: Some(&c.device_public_key),
            tsa_anchor_pem: None,
            detached_time_stamp: None,
        },
    )
    .expect("readable");
    assert!(report.conforms, "{:#?}", report.failures());
    assert!(report.time_stamps.is_empty());
    assert!(
        report.time_stamp_line().starts_with("time stamp: none"),
        "{}",
        report.time_stamp_line()
    );
}

/// The whole online path, through the kernel's own client, against a TSA
/// on the loopback interface: the sidecar carries the token and the run
/// prints the time-stamp line.
#[cfg(feature = "tsa")]
#[test]
fn export_events_time_stamps_the_claim_through_the_kernel_client() {
    use std::io::{BufRead, BufReader, Read, Write};
    let tsa = local_tsa!("SecuraCV Test TSA");
    let temp = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = tsa.tsa.clone();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
        }
        let mut query = vec![0u8; len];
        reader.read_exact(&mut query).unwrap();
        // The query the kernel sent: a nonce, a certificate request, and
        // the digest it asks for (read back by the reply's own check).
        let dir = shared.lock().unwrap().dir.clone();
        std::fs::write(dir.join("served.tsq"), &query).unwrap();
        let out = Command::new("openssl")
            .current_dir(&dir)
            .env("OPENSSL_CONF", "tsa.cnf")
            .args([
                "ts",
                "-reply",
                "-queryfile",
                "served.tsq",
                "-section",
                "tsa_config1",
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let mut stream = stream;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/timestamp-reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            out.stdout.len()
        )
        .unwrap();
        stream.write_all(&out.stdout).unwrap();
    });
    let policy = write_policy(
        temp.path(),
        &format!("http://127.0.0.1:{port}/tsr"),
        &tsa.anchor_pem,
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_export_events"));
    let out = cmd
        .arg("--db-path")
        .arg(temp.path().join("witness.db"))
        .arg("--output")
        .arg(temp.path().join("export.json"))
        .args(["--device-key-seed", fixture::SEED])
        .args(["--self-export", "--c2pa", "--ui", "plain"])
        .args(["--c2pa-tsa", "local", "--c2pa-tsa-policy"])
        .arg(&policy)
        .env_remove("DEVICE_KEY_SEED")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .output()
        .unwrap();
    server.join().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("c2pa: time stamp: genTime")
                && l.contains("checked against the pinned TSA certificate (TSA entry \"local\")")),
        "{stdout}"
    );
    let manifest = std::fs::read(temp.path().join("export.json.c2pa")).unwrap();
    let stamps = c2pa_time_stamp::embedded_tokens(&manifest).unwrap();
    assert_eq!(stamps.len(), 1);
    assert_eq!(stamps[0].header, c2pa_time_stamp::HEADER_V2);
    // The kernel's request carried a nonce, and the token echoes it.
    let token = witness_kernel::tsa::parse_token(&stamps[0].tokens[0]).unwrap();
    assert!(token.nonce.is_some());
}

// ── On a disclosed frame (profile v1 revision 2, spec §13) ─────────────────

/// A disclosed frame's claim signature takes the same one token as an
/// export's (rules 15 and 24), read from the manifest chunk inside the PNG.
#[cfg(feature = "c2pa-media")]
#[test]
fn a_time_stamped_frame_conforms_and_its_token_is_anchored() {
    use witness_kernel::c2pa_media;
    let tsa = local_tsa!("SecuraCV Test TSA");
    let c = creds();
    let px = c2pa_media::test_pattern(16, 12);
    let inputs = c2pa_media::FrameInputs {
        unsealed_entry_hash: h("frame time stamp unsealed entry"),
        plaintext_commitment: h("frame time stamp commitment"),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: h("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
    };
    let png = c2pa_media::render_disclosed_frame_time_stamped(
        &px,
        16,
        12,
        &c,
        &inputs,
        &tsa.time_stamp(),
    )
    .expect("time-stamped frame");
    let check_png = |tsa_anchor: Option<&str>| {
        c2pa_profile::check_png(
            &png,
            &CheckInputs {
                anchor_pem: Some(&c.ca_cert_pem),
                device_key: Some(&c.device_public_key),
                tsa_anchor_pem: tsa_anchor,
                detached_time_stamp: None,
            },
        )
        .expect("readable")
    };
    let anchored = check_png(Some(&tsa.anchor_pem));
    assert!(anchored.conforms, "{:#?}", anchored.failures());
    assert_eq!(anchored.time_stamp_verdict(), Some(Verdict::Pass));
    assert_eq!(
        anchored.time_stamps[0].placement,
        c2pa_time_stamp::PLACEMENT_CLAIM_SIGNATURE
    );
    let unanchored = check_png(None);
    assert!(unanchored.conforms, "{:#?}", unanchored.failures());
    assert_eq!(unanchored.time_stamp_verdict(), Some(Verdict::NotAnchored));
    // A detached token is not admitted on a frame.
    assert!(c2pa_profile::check_png(
        &png,
        &CheckInputs {
            anchor_pem: Some(&c.ca_cert_pem),
            device_key: None,
            tsa_anchor_pem: None,
            detached_time_stamp: Some(b"not admitted"),
        },
    )
    .is_err());
}
