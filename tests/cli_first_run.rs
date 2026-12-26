//! What the kernel's command-line tools say and do in a newcomer's first five
//! minutes, held end to end against the built programs:
//!
//! - **The README's first commands run as printed.** `demo`, then
//!   `log_verify --db demo_witness.db`, then the operator guide's
//!   `export_verify` and its two tamper steps. Until this test the demo's own
//!   verify opened the database without its key and every run ended in
//!   `verify: FAIL`, and nothing ran the demo to notice.
//! - **A stage's closing line says how the stage went.** `✔ <stage> (…)`
//!   only for a stage that did what its name says; `✖ <stage> failed (…)` for
//!   one that did not. The line used to be a check mark whatever happened,
//!   so a failed verification read `✔ Verify sealed log` one line above its
//!   own `Error:`.
//! - **A verifier changes nothing in what it checks.** `log_verify` and
//!   `export_verify` open the database read-only: a copy with a pending
//!   write-ahead log keeps every byte, and a path that names no database
//!   stays a path that names no database.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};
use witness_kernel::{
    CandidateEvent, EventType, InferenceBackend, Kernel, KernelConfig, ModuleDescriptor,
    TimeBucket, ZonePolicy,
};

const SEED: &str = "devkey:cli_first_run:00112233445566778899";

/// One of the built programs, with every variable a developer's shell might
/// carry for a real device taken out: these tests say what the tools do with
/// the flags and files they are given.
fn tool(path: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd);
    for var in [
        "DEVICE_KEY_SEED",
        "DEVICE_KEY_SEED_PERSIST",
        "SECURACV_DB_KEY_SEED",
        "SECURACV_HWM_PATH",
        "SECURACV_VAULT_PASSPHRASE",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

fn demo(cwd: &Path) -> Command {
    tool(env!("CARGO_BIN_EXE_demo"), cwd)
}

fn log_verify(cwd: &Path) -> Command {
    let mut cmd = tool(env!("CARGO_BIN_EXE_log_verify"), cwd);
    cmd.args(["--ui", "plain"]);
    cmd
}

fn export_verify(cwd: &Path) -> Command {
    let mut cmd = tool(env!("CARGO_BIN_EXE_export_verify"), cwd);
    cmd.args(["--ui", "plain"]);
    cmd
}

fn run(cmd: &mut Command) -> Output {
    cmd.output().expect("the program runs")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn both(o: &Output) -> String {
    format!(
        "exit: {:?}\n--- stdout\n{}--- stderr\n{}",
        o.status.code(),
        out(o),
        err(o)
    )
}

/// Whether stderr holds a line that starts with `start` and ends with `)`:
/// a stage's closing line, whose elapsed time is not pinned.
fn closes_with(o: &Output, start: &str) -> bool {
    err(o)
        .lines()
        .any(|line| line.starts_with(start) && line.ends_with(')'))
}

/// Whether every stage the run opened closed as done: as many `✔` lines as
/// `==>` lines, at least one of each, and no `✖` anywhere.
fn every_stage_closed_done(o: &Output) -> bool {
    let stderr = err(o);
    let opened = stderr.lines().filter(|l| l.starts_with("==> ")).count();
    let closed = stderr
        .lines()
        .filter(|l| l.starts_with('\u{2714}') && l.ends_with(')'))
        .count();
    opened > 0 && opened == closed && !stderr.contains('\u{2716}')
}

fn done(stage: &str) -> String {
    format!("\u{2714} {stage} (")
}

fn failed(stage: &str) -> String {
    format!("\u{2716} {stage} failed (")
}

fn sha256(path: &Path) -> [u8; 32] {
    Sha256::digest(std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).into()
}

fn cfg(db: &Path) -> KernelConfig {
    KernelConfig {
        db_path: db.to_string_lossy().to_string(),
        ruleset_id: "ruleset:test".to_string(),
        ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
        kernel_version: "0.0.0-test".to_string(),
        retention: std::time::Duration::from_secs(60 * 60),
        device_key_seed: SEED.to_string(),
        zone_policy: ZonePolicy::default(),
    }
}

fn seal_an_event(kernel: &mut Kernel, cfg: &KernelConfig) {
    let module = ModuleDescriptor {
        id: "test_module",
        allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
        requested_capabilities: &[],
        supported_backends: &[InferenceBackend::Stub],
    };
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

/// A database with two sealed events, closed.
fn a_sealed_log(dir: &Path) -> PathBuf {
    let db = dir.join("witness.db");
    let cfg = cfg(&db);
    let mut kernel = Kernel::open(&cfg).expect("open the kernel");
    seal_an_event(&mut kernel, &cfg);
    seal_an_event(&mut kernel, &cfg);
    db
}

// ---------------------------------------------------------------------------
// The README's first commands
// ---------------------------------------------------------------------------

/// `cargo run --bin demo`, then the commands the README, `docs/demo.md` and
/// the operator guide print after it, in one directory, with no flag and no
/// variable the docs do not give.
#[test]
fn the_readmes_first_commands_run_as_printed() {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path();

    // 1. The demo: it passes its own verify and exits 0.
    let o = run(demo(here).args(["--seconds", "1", "--fps", "4"]));
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("\n  verify: OK\n"), "{}", both(&o));
    assert!(!out(&o).contains("verify: FAIL"), "{}", both(&o));

    // What it leaves behind: the log, and beside it the seed file the two
    // verifiers open the log with, readable by its owner alone.
    let db = here.join("demo_witness.db");
    let seed = here.join("demo_witness.ed25519.seed");
    let bundle = here.join("demo_out").join("export_bundle.json");
    assert!(db.is_file() && seed.is_file() && bundle.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&seed).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the seed file's mode");
    }

    // 2. `log_verify --db demo_witness.db`, as the demo prints it.
    let o = run(log_verify(here).args(["--db", "demo_witness.db"]));
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("OK: all chains verified"), "{}", both(&o));
    assert!(closes_with(&o, &done("Verify sealed log")), "{}", both(&o));
    assert!(every_stage_closed_done(&o), "{}", both(&o));

    // 3. The operator guide's `export_verify`, and its newline tamper.
    let export_args = [
        "--db",
        "demo_witness.db",
        "--bundle",
        "demo_out/export_bundle.json",
    ];
    let o = run(export_verify(here).args(export_args));
    assert!(o.status.success(), "{}", both(&o));
    assert!(
        out(&o).contains("OK: export bundle hash matches the receipt chain"),
        "{}",
        both(&o)
    );
    assert!(closes_with(&o, &done("Match bundle hash")), "{}", both(&o));
    assert!(every_stage_closed_done(&o), "{}", both(&o));

    let original = std::fs::read(&bundle).unwrap();
    let mut with_newline = original.clone();
    with_newline.push(b'\n');
    std::fs::write(&bundle, &with_newline).unwrap();
    let o = run(export_verify(here).args(export_args));
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(
        err(&o).contains("Error: TAMPER: bundle hash not found in export receipts"),
        "{}",
        both(&o)
    );
    // The stage that found it closes as failed, and no other stage does.
    assert!(
        closes_with(&o, &failed("Match bundle hash")),
        "{}",
        both(&o)
    );
    assert!(!closes_with(&o, &done("Match bundle hash")), "{}", both(&o));
    assert_eq!(err(&o).matches('\u{2716}').count(), 1, "{}", both(&o));

    // 4. `docs/demo.md`'s tamper test: the bundle as written verifies in
    //    verify-only mode, and one flipped byte does not.
    std::fs::write(&bundle, &original).unwrap();
    let o = run(demo(here).args(["--seconds", "0", "--fps", "1"]));
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("\n  verify: OK\n"), "{}", both(&o));

    let mut flipped = original.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 0xFF;
    std::fs::write(&bundle, &flipped).unwrap();
    let o = run(demo(here).args(["--seconds", "0", "--fps", "1"]));
    assert!(!o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("\n  verify: FAIL\n"), "{}", both(&o));
}

/// The names of the envelopes the demo's vault holds, in order.
fn demo_envelopes(here: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(here.join("vault").join("envelopes"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".vault"))
        .collect();
    names.sort();
    names
}

/// The demo run again in the directory it ran in, which is how the operator
/// guide's tamper walk-through starts. It adds to the same log and seals its
/// frame under an envelope of its own; under one fixed envelope name every
/// run after the first stopped at "vault envelope already exists".
#[test]
fn the_demo_runs_again_in_the_directory_it_ran_in() {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path();

    let o = run(demo(here).args(["--seconds", "1", "--fps", "2"]));
    assert!(o.status.success(), "{}", both(&o));
    assert_eq!(demo_envelopes(here), ["demo-vault.vault"]);

    let o = run(demo(here).args(["--seconds", "1", "--fps", "2"]));
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("\n  verify: OK\n"), "{}", both(&o));
    assert_eq!(
        demo_envelopes(here),
        ["demo-vault-2.vault", "demo-vault.vault"]
    );

    // The log the two runs share is one chain, and it verifies.
    let o = run(log_verify(here).args(["--db", "demo_witness.db"]));
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("OK: all chains verified"), "{}", both(&o));
}

/// One directory holds one device. A run under another `--seed` is refused
/// before the kernel opens, in words that name the two files, and not as a
/// key that does not fit. The way out those words give then works: with the
/// two files removed the next run starts a new log, over the vault the old
/// one left behind.
#[test]
fn a_demo_database_made_with_another_seed_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path();
    let o = run(demo(here).args(["--seconds", "1", "--fps", "2", "--seed", "7"]));
    assert!(o.status.success(), "{}", both(&o));

    let o = run(demo(here).args(["--seconds", "1", "--fps", "2", "--seed", "8"]));
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    let stderr = err(&o);
    assert!(
        stderr.contains(
            "demo_witness.ed25519.seed holds the seed of an earlier demo run made with another \
             --seed; pass that --seed again, or remove demo_witness.db and \
             demo_witness.ed25519.seed to start over"
        ),
        "{}",
        both(&o)
    );
    assert!(stderr.contains("device key seed mismatch"), "{}", both(&o));
    assert!(!stderr.contains("file is not a database"), "{}", both(&o));
    // Refused before anything was written: no second envelope, no new bundle.
    assert_eq!(demo_envelopes(here), ["demo-vault.vault"]);

    std::fs::remove_file(here.join("demo_witness.db")).unwrap();
    std::fs::remove_file(here.join("demo_witness.ed25519.seed")).unwrap();
    let o = run(demo(here).args(["--seconds", "1", "--fps", "2", "--seed", "8"]));
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("\n  verify: OK\n"), "{}", both(&o));
    assert_eq!(
        demo_envelopes(here),
        ["demo-vault-2.vault", "demo-vault.vault"]
    );
}

// ---------------------------------------------------------------------------
// A stage's closing line
// ---------------------------------------------------------------------------

#[test]
fn a_log_that_verifies_closes_both_stages_as_done() {
    let dir = tempfile::tempdir().unwrap();
    let db = a_sealed_log(dir.path());
    let o = run(log_verify(dir.path())
        .args(["--db", &db.to_string_lossy()])
        .args(["--device-key-seed", SEED]));
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("verified 2 event entries"), "{}", both(&o));
    assert!(closes_with(&o, &done("Open database")), "{}", both(&o));
    assert!(closes_with(&o, &done("Verify sealed log")), "{}", both(&o));
    assert!(!err(&o).contains('\u{2716}'), "{}", both(&o));
}

/// The case the old line got wrong where it matters most: the log was
/// rewritten, the run says so and exits 1, and the stage line above the
/// error used to be a check mark.
#[test]
fn a_log_that_was_rewritten_closes_the_verify_stage_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("witness.db");
    {
        let cfg = cfg(&db);
        let mut kernel = Kernel::open(&cfg).expect("open the kernel");
        seal_an_event(&mut kernel, &cfg);
        seal_an_event(&mut kernel, &cfg);
        kernel
            .conn
            .execute(
                "UPDATE sealed_events SET payload_json = '{\"rewritten\":true}' WHERE id = 1",
                [],
            )
            .expect("rewrite one sealed event");
    }
    let o = run(log_verify(dir.path())
        .args(["--db", &db.to_string_lossy()])
        .args(["--device-key-seed", SEED]));
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(err(&o).contains("verification FAILED"), "{}", both(&o));
    // The database opened; the verification is what failed.
    assert!(closes_with(&o, &done("Open database")), "{}", both(&o));
    assert!(
        closes_with(&o, &failed("Verify sealed log")),
        "{}",
        both(&o)
    );
    assert!(!closes_with(&o, &done("Verify sealed log")), "{}", both(&o));
}

/// A stage that is left by an early return is never told how it went, and it
/// closes as failed: that is the guard's default. Here the receipts are
/// checked against a pinned key that is not this device's, the check stops
/// at the first signature, and the stage it stopped in says so.
#[test]
fn a_stage_left_by_an_early_return_closes_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path();
    let o = run(demo(here).args(["--seconds", "1", "--fps", "2"]));
    assert!(o.status.success(), "{}", both(&o));

    let not_this_device = hex::encode(
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
            .verifying_key()
            .to_bytes(),
    );
    let o = run(export_verify(here)
        .args(["--db", "demo_witness.db"])
        .args(["--bundle", "demo_out/export_bundle.json"])
        .args(["--public-key", &not_this_device]));
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(
        closes_with(&o, &failed("Verify export receipts")),
        "{}",
        both(&o)
    );
    assert!(
        !closes_with(&o, &done("Verify export receipts")),
        "{}",
        both(&o)
    );
    // Nothing after it ran, and the stages before it had closed as done.
    assert!(!err(&o).contains("Match bundle hash"), "{}", both(&o));
    assert!(closes_with(&o, &done("Open database")), "{}", both(&o));
    assert_eq!(err(&o).matches('\u{2716}').count(), 1, "{}", both(&o));
}

/// A guard bound to an underscore name is never ended, and the compiler says
/// nothing about it: every run that worked would close as failed. (A guard
/// bound to a plain name and never ended is the compiler's to catch, as an
/// unused variable; one dropped on the spot, as an unused `must_use` value.)
#[test]
fn no_stage_is_bound_to_a_name_the_compiler_will_not_watch() {
    fn rust_files(dir: &Path, into: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, into);
            } else if path.extension().is_some_and(|e| e == "rs") {
                into.push(path);
            }
        }
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);

    let mut stages = 0usize;
    let mut unwatched = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for (n, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") || !code.contains(".stage(\"") {
                continue;
            }
            stages += 1;
            if code.starts_with("let _") {
                unwatched.push(format!("{}:{}: {}", file.display(), n + 1, code));
            }
        }
    }
    // The scan has to be reading the calls it is about: there were 58 when
    // it was written, and a pattern that matches none would pass for ever.
    assert!(stages >= 50, "only {stages} stage calls found under src/");
    assert!(
        unwatched.is_empty(),
        "a stage bound to an underscore name is never ended (use `let stage = …` and end it, \
         or `ui.stage(…).end(result)`):\n{}",
        unwatched.join("\n")
    );
}

// ---------------------------------------------------------------------------
// A verifier changes nothing in what it checks
// ---------------------------------------------------------------------------

/// A path that names no database: both verifiers say so, the stage that
/// tried closes as failed, nothing later runs, and the path still names
/// nothing afterwards. The default open created an empty database there,
/// and the report was about a table that is not in it.
#[test]
fn a_database_that_is_not_there_is_not_created() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("typo.db");
    let missing_arg = missing.to_string_lossy().to_string();

    let o = run(log_verify(dir.path()).args(["--db", &missing_arg]));
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(
        err(&o).contains(&format!("Error: could not open database {missing_arg}")),
        "{}",
        both(&o)
    );
    assert!(closes_with(&o, &failed("Open database")), "{}", both(&o));
    assert!(!err(&o).contains("Verify sealed log"), "{}", both(&o));
    assert!(!missing.exists(), "log_verify created {missing_arg}");

    let bundle = dir.path().join("bundle.json");
    std::fs::write(&bundle, b"{}").unwrap();
    let o = run(export_verify(dir.path())
        .args(["--db", &missing_arg])
        .args(["--bundle", &bundle.to_string_lossy()]));
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(
        err(&o).contains(&format!("Error: could not open database {missing_arg}")),
        "{}",
        both(&o)
    );
    assert!(closes_with(&o, &failed("Open database")), "{}", both(&o));
    assert!(!missing.exists(), "export_verify created {missing_arg}");

    // Nothing was left beside it either (a journal, a write-ahead log).
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "bundle.json")
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

/// A copy taken from a running device carries a write-ahead log: frames the
/// database file does not hold yet. A read-write connection folds them into
/// the file when it closes and deletes the log, so verifying such a copy
/// changed the bytes of the evidence it was asked about. Read-only, the copy
/// verifies (the log's frames are read) and no byte of either file moves.
#[test]
fn verifying_a_copy_with_a_pending_write_ahead_log_changes_no_byte_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    let copy = dir.path().join("copy");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&copy).unwrap();

    // The copy is taken while the kernel still holds the database open, as a
    // backup of a running device would be: nothing has folded the log yet.
    let live_db = live.join("witness.db");
    let live_cfg = cfg(&live_db);
    let mut kernel = Kernel::open(&live_cfg).expect("open the kernel");
    seal_an_event(&mut kernel, &live_cfg);
    seal_an_event(&mut kernel, &live_cfg);
    for name in ["witness.db", "witness.db-wal", "witness.db-shm"] {
        std::fs::copy(live.join(name), copy.join(name))
            .unwrap_or_else(|e| panic!("copy {name}: {e}"));
    }
    drop(kernel);

    let db = copy.join("witness.db");
    let wal = copy.join("witness.db-wal");
    // Without frames in the log this test would say nothing.
    let wal_len = std::fs::metadata(&wal).unwrap().len();
    assert!(wal_len > 0, "the copied write-ahead log is empty");
    let before = (sha256(&db), sha256(&wal));

    let o = run(log_verify(&copy)
        .args(["--db", &db.to_string_lossy()])
        .args(["--device-key-seed", SEED]));
    assert!(o.status.success(), "{}", both(&o));
    // Both events are in the verdict: the frames in the log were read.
    assert!(out(&o).contains("verified 2 event entries"), "{}", both(&o));

    // Everything that moved, in one message: a read-write open fails this
    // on both files at once.
    let db_changed = sha256(&db) != before.0;
    let wal_now = match std::fs::metadata(&wal) {
        Err(_) => "deleted".to_string(),
        Ok(meta) if meta.len() != wal_len => format!("{} bytes, was {wal_len}", meta.len()),
        Ok(_) if sha256(&wal) != before.1 => "same length, other bytes".to_string(),
        Ok(_) => "unchanged".to_string(),
    };
    assert!(
        !db_changed && wal_now == "unchanged",
        "verifying changed the copy: database file bytes changed: {db_changed}; \
         write-ahead log: {wal_now}"
    );
}
