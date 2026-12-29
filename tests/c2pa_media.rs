//! Disclosed frames (profile v1 revision 2, spec/c2pa_witness_profile_v1.md
//! §13; docs/design/c2pa_export.md §2.9): the committed frame fixture,
//! `c2pa_profile check --png`, and `break_glass unseal --c2pa-png` end to
//! end behind a real 1-of-1 break-glass approval. Synthetic frames only (a
//! gradient test pattern); every key is derived at run time from a label.
#![cfg(feature = "c2pa-media")]

use anyhow::Result;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use witness_kernel::break_glass::{
    Approval, BreakGlass, BreakGlassToken, BreakGlassTokenFile, QuorumPolicy, TrusteeEntry,
    TrusteeId, UnlockRequest,
};
use witness_kernel::c2pa_media::{self, test_pattern};
use witness_kernel::c2pa_profile::{self, fixture, CheckInputs, Verdict, RULES};
use witness_kernel::{Kernel, KernelConfig, TimeBucket, Vault, VaultConfig, ZonePolicy};

const SEED: &str = "devkey:test:c2pa-media-e2e-0123456789abcdef";
const RULESET: &str = "ruleset:test";
const ENVELOPE: &str = "vault-frame-1";
const W: u32 = 40;
const H: u32 = 30;

fn cfg(db: &Path) -> KernelConfig {
    KernelConfig {
        db_path: db.to_string_lossy().to_string(),
        ruleset_id: RULESET.to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id(RULESET),
        kernel_version: "0.0.0-test".to_string(),
        retention: std::time::Duration::from_secs(3600),
        device_key_seed: SEED.to_string(),
        zone_policy: ZonePolicy::default(),
    }
}

/// The one trustee's key, derived from a label at run time.
fn trustee() -> SigningKey {
    SigningKey::from_bytes(&Sha256::digest(b"c2pa_media test trustee").into())
}

fn policy() -> Result<QuorumPolicy> {
    QuorumPolicy::new(
        1,
        vec![TrusteeEntry {
            id: TrusteeId::new("trustee"),
            public_key: trustee().verifying_key().to_bytes(),
        }],
    )
}

fn grant(kernel: &mut Kernel, c: &KernelConfig) -> Result<BreakGlassToken> {
    let bucket = TimeBucket::now(600)?;
    let request = UnlockRequest::new(ENVELOPE, c.ruleset_hash, "incident", bucket)?;
    let approval = Approval::signed(
        TrusteeId::new("trustee"),
        request.request_hash(),
        &trustee(),
    );
    let (result, receipt) = BreakGlass::authorize(
        &policy()?,
        &request,
        std::slice::from_ref(&approval),
        bucket,
    );
    let mut token = result?;
    let granted = kernel.log_break_glass_receipt(&receipt, &[approval])?;
    kernel.sign_break_glass_token(&mut token, granted)?;
    Ok(token)
}

struct Site {
    dir: tempfile::TempDir,
    db: PathBuf,
    vault: PathBuf,
    token: PathBuf,
}

/// A database with a 1-of-1 policy, a sealed RGB24 test pattern of W x H as
/// envelope `ENVELOPE`, and an unseal token file for it.
fn site() -> Result<Site> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("witness.db");
    let vault = dir.path().join("vault");
    let c = cfg(&db);
    let mut kernel = Kernel::open(&c)?;
    let policy = policy()?;
    kernel.set_break_glass_policy(&policy)?;
    let mut seal_token = grant(&mut kernel, &c)?;
    let vk = kernel.device_verifying_key();
    let v = Vault::new(VaultConfig {
        local_path: vault.clone(),
        crypto_mode: policy.vault.crypto_mode,
        key_material: witness_kernel::VaultKeyMaterial::from_env(),
    })?;
    let mut raw = test_pattern(W, H);
    v.seal(
        ENVELOPE,
        &mut seal_token,
        c.ruleset_hash,
        &mut raw,
        &vk,
        |h| kernel.break_glass_receipt_outcome(ENVELOPE, c.ruleset_hash, h),
    )?;
    let token = grant(&mut kernel, &c)?;
    let token_path = dir.path().join("unseal.token.json");
    std::fs::write(
        &token_path,
        serde_json::to_string(&BreakGlassTokenFile::from_token(&token)?)?,
    )?;
    drop(kernel);
    Ok(Site {
        dir,
        db,
        vault,
        token: token_path,
    })
}

fn s(p: &Path) -> String {
    p.to_string_lossy().to_string()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_string()
}

fn unseal(site: &Site, out: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_break_glass"))
        .env_remove("DEVICE_KEY_SEED")
        .env_remove("SECURACV_DB_KEY")
        .args([
            "unseal",
            "--envelope",
            ENVELOPE,
            "--token",
            &s(&site.token),
            "--db",
            &s(&site.db),
            "--ruleset-id",
            RULESET,
            "--vault-path",
            &s(&site.vault),
            "--output-dir",
            &s(out),
            "--device-key-seed",
            SEED,
        ])
        .args(extra)
        .output()
        .expect("break_glass runs")
}

fn profile_check(png: &Path, anchor: &Path, public_key: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_c2pa_profile"))
        .args([
            "check",
            "--manifest",
            &s(png),
            "--anchor",
            &s(anchor),
            "--public-key",
            public_key,
        ])
        .output()
        .expect("c2pa_profile runs")
}

fn device_key_hex() -> String {
    hex::encode(
        witness_kernel::verifying_key_from_seed(SEED)
            .unwrap()
            .to_bytes(),
    )
}

/// The committed frame fixture is what this build produces.
#[test]
fn committed_frame_fixture_is_current() {
    let dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/fixtures/c2pa_witness_profile_v1_frame");
    let problems = fixture::check_frame_fixture(&dir).expect("frame fixture readable");
    assert!(problems.is_empty(), "{problems:#?}");
}

/// `break_glass unseal --c2pa-png`, behind a real approval: the frame PNG
/// conforms (every rule of the frame kind passes, anchored on the device CA
/// and held to the device key), decodes to the sealed pixels, binds the
/// release's own unseal record and handoff sidecar, and `c2pa_profile check`
/// reads it as a PNG by its magic bytes.
#[test]
fn unseal_writes_a_conforming_frame_png() -> Result<()> {
    let site = site()?;
    let out_dir = site.dir.path().join("out");
    let w = W.to_string();
    let h = H.to_string();
    let out = unseal(
        &site,
        &out_dir,
        &["--c2pa-png", "--frame-width", &w, "--frame-height", &h],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with("Unsealed envelope written to "),
        "{stdout}"
    );
    assert!(stdout.contains("  c2pa frame:       "), "{stdout}");
    // Two stages, each closed as done: the release, then the PNG.
    let stderr = text(&out.stderr);
    let released = stderr.find("\u{2714} Unseal envelope (");
    let written = stderr.find("\u{2714} Write frame PNG (");
    assert!(
        released.is_some() && written.is_some() && released < written,
        "{stderr}"
    );

    let raw = std::fs::read(out_dir.join(format!("{ENVELOPE}.raw")))?;
    assert_eq!(raw, test_pattern(W, H));
    let png_path = out_dir.join(format!("{ENVELOPE}.png"));
    let png = std::fs::read(&png_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&png_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let (dw, dh, pixels) = c2pa_media::decode_png_rgb24(&png)?;
    assert_eq!((dw, dh), (W, H));
    assert_eq!(&pixels[..], &raw[..]);

    let creds = witness_kernel::c2pa_export::credentials_from_seed(SEED)?;
    let report = c2pa_profile::check_png(
        &png,
        &CheckInputs {
            anchor_pem: Some(&creds.ca_cert_pem),
            device_key: Some(&creds.device_public_key),
            tsa_anchor_pem: None,
            detached_time_stamp: None,
        },
    )?;
    assert!(report.conforms, "{:#?}", report.failures());
    assert_eq!(report.rules.len(), RULES.len());
    assert_eq!(
        report.kind.as_deref(),
        Some(c2pa_profile::KIND_DISCLOSED_FRAME)
    );
    assert!(report.rules.iter().all(|r| r.verdict == Verdict::Pass));

    // The binding names this release: the unseal record the handoff sidecar
    // lists, and the sidecar's file SHA-256 is the declared frame hash.
    let view = c2pa_profile::inspect_png(&png, Some(&creds.ca_cert_pem), None)?;
    let binding = &view.assertion_store["org.securacv.witness_v2"];
    let frame = &view.assertion_store["org.securacv.disclosed_frame_v1"];
    let sidecar: serde_json::Value = serde_json::from_slice(&std::fs::read(
        out_dir.join(format!("{ENVELOPE}.raw.securacv-handoff.json")),
    )?)?;
    assert_eq!(frame["frame_sha256"], sidecar["file"]["sha256"]);
    assert_eq!(binding["auth_mode"], "break_glass");
    let unsealed_hash = binding["receipt_entry_hash"].as_str().unwrap();
    assert!(
        sidecar.to_string().contains(unsealed_hash),
        "the sidecar names the unseal record the frame binds"
    );
    assert_eq!(
        binding["ruleset_hash"],
        hex::encode(KernelConfig::ruleset_hash_from_id(RULESET))
    );

    // The CLI checker: a PNG by its magic bytes, no --bundle.
    let anchor = site.dir.path().join("device_ca.pem");
    std::fs::write(&anchor, &creds.ca_cert_pem)?;
    let checked = profile_check(&png_path, &anchor, &device_key_hex());
    assert!(checked.status.success(), "{}", text(&checked.stderr));
    let lines = text(&checked.stdout);
    assert_eq!(
        lines.lines().filter(|l| l.contains(" pass ")).count(),
        RULES.len(),
        "{lines}"
    );
    assert!(lines.contains("verdict: conforms"), "{lines}");

    // Tampered pixels (one byte of the compressed data, chunk CRC mended):
    // the hard binding fails, and so does the checker.
    let mut tampered = png.clone();
    let walk = witness_kernel::png_chunks::walk(&tampered);
    let idat = walk
        .chunks
        .iter()
        .find(|c| c.kind == *b"IDAT")
        .unwrap()
        .clone();
    let r = idat.data_range();
    tampered[r.start + r.len() / 2] ^= 0x01;
    let crc = witness_kernel::png_chunks::crc32(&tampered[idat.offset + 4..r.end]);
    tampered[r.end..r.end + 4].copy_from_slice(&crc.to_be_bytes());
    let tampered_path = site.dir.path().join("tampered.png");
    std::fs::write(&tampered_path, &tampered)?;
    let checked = profile_check(&tampered_path, &anchor, &device_key_hex());
    assert_eq!(checked.status.code(), Some(1), "{}", text(&checked.stdout));
    assert!(text(&checked.stderr).contains("whole_file_binding"));
    Ok(())
}

/// A frame size the envelope does not hold (a mistyped width) is refused
/// while the token is unspent: the message gives both byte counts, nothing
/// is released, a PNG an earlier unseal left stays, and the same token then
/// unseals with the right size. The earlier PNG names the earlier
/// disclosure, so that release replaces it.
#[test]
fn a_frame_size_the_envelope_does_not_hold_is_refused_before_the_burn() -> Result<()> {
    let site = site()?;
    let out_dir = site.dir.path().join("out");
    std::fs::create_dir_all(&out_dir)?;
    let png = out_dir.join(format!("{ENVELOPE}.png"));
    std::fs::write(&png, b"an earlier frame")?;
    let out = unseal(
        &site,
        &out_dir,
        &["--c2pa-png", "--frame-width", "41", "--frame-height", "30"],
    );
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains(
            "--c2pa-png: the envelope holds 3600 bytes, not the 3690 of a 41x30 RGB24 frame; \
             nothing was recorded and the token is not spent"
        ),
        "{err}"
    );
    assert!(!err.contains("The unseal itself stands"), "{err}");
    assert!(err.contains("\u{2716} Unseal envelope failed ("), "{err}");
    assert!(!err.contains("Write frame PNG"), "{err}");
    assert!(!out_dir.join(format!("{ENVELOPE}.raw")).exists());
    assert_eq!(std::fs::read(&png)?, b"an earlier frame");

    let w = W.to_string();
    let h = H.to_string();
    let again = unseal(
        &site,
        &out_dir,
        &["--c2pa-png", "--frame-width", &w, "--frame-height", &h],
    );
    assert!(again.status.success(), "{}", text(&again.stderr));
    assert_eq!(
        std::fs::read(out_dir.join(format!("{ENVELOPE}.raw")))?,
        test_pattern(W, H)
    );
    let (dw, dh, _) = c2pa_media::decode_png_rgb24(&std::fs::read(&png)?)?;
    assert_eq!((dw, dh), (W, H));
    Ok(())
}

/// A frame size the renderer refuses spends nothing: the token still works.
/// An earlier unseal's PNG stays while nothing is released, and goes once a
/// release without `--c2pa-png` replaces that disclosure.
#[test]
fn an_impossible_frame_size_is_refused_before_the_burn() -> Result<()> {
    let site = site()?;
    let out_dir = site.dir.path().join("out");
    std::fs::create_dir_all(&out_dir)?;
    let earlier = out_dir.join(format!("{ENVELOPE}.png"));
    std::fs::write(&earlier, b"an earlier frame")?;
    let out = unseal(
        &site,
        &out_dir,
        &["--c2pa-png", "--frame-width", "0", "--frame-height", "30"],
    );
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("the token is not spent"));
    assert!(!out_dir.join(format!("{ENVELOPE}.raw")).exists());
    assert_eq!(std::fs::read(&earlier)?, b"an earlier frame");
    let again = unseal(&site, &out_dir, &[]);
    assert!(again.status.success(), "{}", text(&again.stderr));
    assert!(!earlier.exists(), "the earlier PNG outlived its disclosure");
    Ok(())
}

/// --frame-width without --c2pa-png is a usage error.
#[test]
fn frame_size_needs_the_flag() -> Result<()> {
    let site = site()?;
    let out = unseal(&site, &site.dir.path().join("out"), &["--frame-width", "4"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    Ok(())
}
