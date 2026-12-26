//! The daemon's boot lines say how each boot stage went.
//!
//! `witnessd` prints `==> <stage>` as each boot stage opens and a closing
//! line when it ends. The closing line used to be a check mark whatever had
//! happened, so a daemon that found its sealed log rewritten printed
//! `✔ Verify sealed-log tail` and, one line later, that it was entering safe
//! mode. These tests boot the real binary (stub camera) over a log that
//! verifies and over one that was rewritten, and read the lines.

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use witness_kernel::{
    CandidateEvent, EventType, InferenceBackend, Kernel, KernelConfig, ModuleDescriptor,
    TimeBucket, ZonePolicy,
};

const SEED: &str = "devkey:witnessd_boot_lines:0123456789abcdef";
const RULESET: &str = "ruleset:test";

/// The stage that closes last when the daemon boots to witness: its closing
/// line is where the first test stops reading.
const LAST_BOOT_STAGE: &str = "Initialize detection module";

/// The stage that closes last when it boots into safe mode. It serves from
/// there and opens no later stage: no vault, no camera, no detector.
const LAST_SAFE_MODE_STAGE: &str = "Start event API";

/// The daemon under test, stopped when the test ends however it ends: a
/// failed assertion must not leave one running.
struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A database with two sealed events, closed. With `rewrite_newest`, the
/// newer one's payload is then changed under its signature.
fn a_sealed_log(db: &Path, rewrite_newest: bool) {
    let cfg = KernelConfig {
        db_path: db.to_string_lossy().to_string(),
        ruleset_id: RULESET.to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id(RULESET),
        kernel_version: "0.0.0-test".to_string(),
        retention: Duration::from_secs(60 * 60),
        device_key_seed: SEED.to_string(),
        zone_policy: ZonePolicy::default(),
    };
    let module = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
    let mut kernel = Kernel::open(&cfg).expect("open the kernel");
    for _ in 0..2 {
        let candidate = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
            zone_id: "zone:test".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };
        kernel
            .append_event_checked(
                &module,
                candidate,
                &cfg.kernel_version,
                &cfg.ruleset_id,
                cfg.ruleset_hash,
            )
            .expect("seal an event");
    }
    if rewrite_newest {
        let changed = kernel
            .conn
            .execute(
                "UPDATE sealed_events SET payload_json = '{\"rewritten\":true}' \
                 WHERE id = (SELECT MAX(id) FROM sealed_events)",
                [],
            )
            .expect("rewrite the newest sealed event");
        assert_eq!(changed, 1);
    }
}

fn closes_done(line: &str, stage: &str) -> bool {
    line.starts_with(&format!("\u{2714} {stage} (")) && line.ends_with(')')
}

fn closes_failed(line: &str, stage: &str) -> bool {
    line.starts_with(&format!("\u{2716} {stage} failed (")) && line.ends_with(')')
}

/// Boots `witnessd` over `db` with the stub camera, reads its stderr up to
/// the closing line of `last_stage`, stops it, and returns the lines.
fn boot_lines(dir: &Path, db: &Path, last_stage: &str) -> Vec<String> {
    // A free loopback port, released before witnessd binds it.
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let config_path = dir.join("witness_config.json");
    std::fs::write(
        &config_path,
        serde_json::json!({
            "db_path": db,
            "ruleset_id": RULESET,
            "api": {
                "addr": format!("127.0.0.1:{port}"),
                "token_path": dir.join("api_token"),
            },
            "rtsp": { "url": "stub://test", "target_fps": 2, "width": 64, "height": 64 },
            "storage_health": { "enabled": false }
        })
        .to_string(),
    )
    .expect("write config");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_witnessd"));
    cmd.args(["--ui", "plain"])
        // The vault's default path is relative: keep it out of the checkout.
        .current_dir(dir)
        .env("WITNESS_CONFIG", &config_path)
        .env("DEVICE_KEY_SEED", SEED)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for var in [
        "BREAK_GLASS_SEAL_TOKEN",
        "DEVICE_KEY_SEED_PERSIST",
        "SECURACV_DB_KEY_SEED",
        "SECURACV_HWM_PATH",
        "SECURACV_VAULT_PASSPHRASE",
        "WITNESS_API_ADDR",
        "WITNESS_API_ALLOW_INSECURE",
        "WITNESS_API_FLEET_ROLLCALL",
        "WITNESS_API_PAIRED_TOKEN_PATH",
        "WITNESS_API_PAIRING_CODE_PATH",
        "WITNESS_API_TOKEN_PATH",
    ] {
        cmd.env_remove(var);
    }
    let mut daemon = Daemon(cmd.spawn().expect("spawn witnessd"));

    // Drain stderr on a thread so the daemon never blocks on a full pipe.
    let stderr = daemon.0.stderr.take().expect("stderr piped");
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let lines = Arc::clone(&lines);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                lines.lock().unwrap().push(line);
            }
        });
    }
    let seen = || lines.lock().unwrap().clone();

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if seen()
            .iter()
            .any(|l| closes_done(l, last_stage) || closes_failed(l, last_stage))
        {
            break;
        }
        if let Ok(Some(status)) = daemon.0.try_wait() {
            panic!(
                "witnessd exited during boot ({status})\n--- stderr ---\n{}",
                seen().join("\n")
            );
        }
        assert!(
            Instant::now() < deadline,
            "witnessd did not close the stage {last_stage:?}\n--- stderr ---\n{}",
            seen().join("\n")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(daemon);
    seen()
}

#[test]
fn a_boot_over_a_log_that_verifies_closes_every_stage_as_done() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("witness.db");
    a_sealed_log(&db, false);

    let lines = boot_lines(dir.path(), &db, LAST_BOOT_STAGE);
    let log = lines.join("\n");
    for stage in [
        "Load configuration",
        "Open kernel",
        "Verify sealed-log tail",
        "Seal lifecycle start",
        "Start event API",
        "Initialize vault",
        "Configure ingest source",
        "Connect ingest source",
        LAST_BOOT_STAGE,
    ] {
        assert!(
            lines.iter().any(|l| closes_done(l, stage)),
            "{stage} did not close as done\n{log}"
        );
    }
    assert!(
        !lines.iter().any(|l| l.starts_with('\u{2716}')),
        "a stage closed as failed\n{log}"
    );
    assert!(!log.contains("SAFE MODE"), "{log}");
}

/// The daemon goes on into safe mode over a log that does not verify: it
/// serves, and seals nothing. The stage that found the damage is the one
/// line of its boot that must not read as a success.
#[test]
fn a_boot_over_a_rewritten_log_closes_the_tail_check_as_failed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("witness.db");
    a_sealed_log(&db, true);

    let lines = boot_lines(dir.path(), &db, LAST_SAFE_MODE_STAGE);
    let log = lines.join("\n");
    let tail = "Verify sealed-log tail";
    assert!(lines.iter().any(|l| closes_failed(l, tail)), "{log}");
    assert!(!lines.iter().any(|l| closes_done(l, tail)), "{log}");
    assert!(log.contains("SAFE MODE"), "{log}");
    // An untrusted tail is not extended: the stage that seals this run's
    // start record never opens.
    assert!(!log.contains("Seal lifecycle start"), "{log}");
    // It is the only stage that failed, and the daemon went on to serve.
    assert_eq!(
        lines.iter().filter(|l| l.starts_with('\u{2716}')).count(),
        1,
        "{log}"
    );
    assert!(
        lines.iter().any(|l| closes_done(l, LAST_SAFE_MODE_STAGE)),
        "{log}"
    );
}
