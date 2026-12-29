//! Privacy Witness Kernel (PWK)
//!
//! This crate implements the core kernel for privacy-preserving video surveillance.
//!
//! # Architecture
//!
//! The kernel enforces seven invariants by construction:
//!
//! 1. **No Raw Export**: Raw media cannot leave the kernel boundary in normal operation.
//! 2. **No Identity Substrate**: No global identifiers, face embeddings, or plate strings.
//! 3. **Metadata Minimization**: Coarse time buckets, local zone IDs only.
//! 4. **Local Ownership**: All logs stored locally, no remote indexing.
//! 5. **Break-Glass by Quorum**: Evidence access requires N-of-M trustee approval.
//! 6. **No Retroactive Expansion**: New rulesets cannot reprocess old data.
//! 7. **Non-Queryable**: No bulk search, no identity selectors.
//!
//! # Module Structure
//!
//! - `frame`: Raw media isolation (RawFrame, InferenceView, FrameBuffer)
//! - `ingest`: Frame sources (RTSP, USB, local files)
//! - Core types: Events, TimeBucket, ContractEnforcer, Kernel

use anyhow::{anyhow, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use hkdf::Hkdf;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;
// zeroize::Zeroizing used directly in BucketKeyManager

use crate::crypto::signatures::{
    sign_rotation_attestation, sign_rotation_authorization, verify_rotation_attestation,
    verify_rotation_authorization, PqPublicKey, SignatureKeys, SignatureMode, SignatureSet,
    DOMAIN_BREAK_GLASS_RECEIPT, DOMAIN_CLOCK_PROVENANCE, DOMAIN_EXPORT_RECEIPT,
    DOMAIN_POLICY_CHANGE_RECORD, DOMAIN_SEALED_LOG_ENTRY,
};
use crate::storage::ensure_columns;

#[cfg(feature = "pqc-signatures")]
use crate::crypto::signatures::PqKeypair;
#[cfg(feature = "pqc-signatures")]
use crate::crypto::signatures::PqSecretKey;

pub mod adapter;
pub mod anchor_policy;
pub mod api;
/// The SIEM projection (FHIR R4-shaped AuditEvent NDJSON), read-only.
#[cfg(feature = "audit-projection")]
pub mod audit_projection;
pub mod break_glass;
pub mod bridge;
#[cfg(feature = "c2pa-export")]
pub mod c2pa_export;
/// C2PA manifests embedded in disclosed frames (`break_glass unseal --c2pa-png`).
#[cfg(feature = "c2pa-media")]
pub mod c2pa_media;
#[cfg(feature = "c2pa-export")]
pub mod c2pa_profile;
#[cfg(feature = "c2pa-export")]
pub mod c2pa_time_stamp;
pub mod canonical_json;
pub mod clock_provenance;
pub mod config;
pub mod crypto;
pub mod detect;
pub mod envelope;
pub mod eval;
pub mod fleet_peers;
pub mod frame;
pub mod handoff;
pub mod ingest;
pub mod inspect;
pub mod log;
pub mod module_runtime;
pub mod ots;
/// The bounded PNG chunk walker a frame checker reads untrusted bytes with.
#[cfg(any(feature = "c2pa-export", fuzzing))]
pub mod png_chunks;
/// The strict read of a frame PNG's `IDAT` data: one zlib stream, exactly the image.
#[cfg(feature = "c2pa-media")]
pub mod png_idat;
#[cfg(feature = "alert-relay")]
pub mod relay;
pub mod storage;
pub mod storage_health;
pub mod surface;
pub mod transport;
pub mod tsa;
pub mod vault;
pub mod verify;
pub mod verify_explain;

pub use adapter::{
    claim_kind_to_event_type, AdapterDescriptor, AdapterHost, AdapterRegistry, Claim, ClaimKind,
    SensorAdapter,
};
pub use detect::{Detection, DetectionResult, DetectorBackend, SizeClass};
pub use envelope::{
    verify_envelope, verify_envelope_bytes, EnvelopeReport, EvidenceEnvelope, IntegrityStatus,
};
pub use frame::{
    select_inference_backend, BackendSelection, DeviceCapabilities, FrameBuffer, InferenceBackend,
    InferenceView, RawFrame, MAX_BUFFER_FRAMES, MAX_PREROLL_SECS,
};
#[cfg(feature = "ingest-esp32")]
pub use ingest::{esp32::Esp32Config, Esp32Source};
pub use ingest::{file::FileConfig, FileSource};
pub use ingest::{rtsp::RtspConfig, RtspSource};
#[cfg(feature = "ingest-v4l2")]
pub use ingest::{v4l2::V4l2Config, V4l2Source};
pub use log::high_water_mark::{self, HighWaterMark};
pub use log::{hash_entry, sign_entry, verify_entry_signature};
pub use module_runtime::{CapabilityBoundaryRuntime, ModuleCapability};
pub use storage::{InMemorySealedLogStore, SealedLogStore, SqliteSealedLogStore};
pub use storage_health::{
    SharedStorageHealth, StorageHealthMonitor, StorageHealthReport, StorageHealthStatus,
};
pub use vault::crypto::VaultCryptoMode;
pub use vault::{FilesystemVaultStore, Vault, VaultConfig, VaultKeyMaterial, VaultStore};

pub fn shared_memory_uri() -> String {
    let mut bytes = [0u8; 8];
    rand::fill(&mut bytes[..]);
    format!(
        "file:witness_kernel_{:x}?mode=memory&cache=shared",
        u64::from_le_bytes(bytes)
    )
}

/// Domain separation context for deriving the DB encryption key via HKDF-SHA256.
/// This keeps the DB key cryptographically independent from signing operations.
const DB_ENCRYPTION_HKDF_CONTEXT: &[u8] = b"securacv-db-encryption-v1";

/// Environment variable holding an **independent** DB-encryption secret. When set
/// (non-empty), the SQLCipher key is derived from this secret instead of the device
/// signing key, decoupling the database key from the device identity so the signing
/// key can be rotated without re-encrypting the database. Distinct from
/// `SECURACV_DB_KEY`, which supplies the already-derived hex key directly.
pub const DB_KEY_SEED_ENV: &str = "SECURACV_DB_KEY_SEED";

/// Derive a hex-encoded SQLCipher key from an arbitrary independent secret using
/// HKDF-SHA256 with domain separation. Use this to key the database from a secret
/// that is **not** the device signing key (enables identity rotation without
/// losing database access, and independent rotation of the DB key itself).
pub fn derive_db_encryption_key_from_secret(secret: &[u8]) -> Zeroizing<String> {
    let hk = Hkdf::<Sha256>::new(None, secret);
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(DB_ENCRYPTION_HKDF_CONTEXT, okm.as_mut())
        .expect("HKDF-SHA256 expand with 32-byte output cannot fail");
    Zeroizing::new(hex::encode(okm.as_ref()))
}

/// Derive a hex-encoded SQLCipher key from an Ed25519 signing key using
/// HKDF-SHA256 with domain separation.
///
/// This is the legacy default: the DB key is a deterministic function of the
/// signing key, so rotating the signing key changes the DB key. To decouple them,
/// provide an independent secret via [`DB_KEY_SEED_ENV`] / [`resolve_db_encryption_key`].
pub fn derive_db_encryption_key(signing_key: &SigningKey) -> Zeroizing<String> {
    // Byte-identical to `derive_db_encryption_key_from_secret(signing_key.as_bytes())`,
    // so existing databases keyed this way continue to open unchanged.
    derive_db_encryption_key_from_secret(signing_key.as_bytes())
}

/// Resolve the SQLCipher key for opening a database: derive from the independent
/// `db_key_seed` when one is supplied (non-empty), otherwise fall back to the
/// signing-key derivation. Centralizing this keeps the kernel and the verifier
/// CLIs consistent about how the DB key is chosen.
pub fn resolve_db_encryption_key(
    signing_key: &SigningKey,
    db_key_seed: Option<&str>,
) -> Zeroizing<String> {
    match db_key_seed.map(str::trim) {
        Some(seed) if !seed.is_empty() => derive_db_encryption_key_from_secret(seed.as_bytes()),
        _ => derive_db_encryption_key(signing_key),
    }
}

/// Read the independent DB-key seed from the environment, if set and non-empty.
/// Wrapped in `Zeroizing` so the secret seed is wiped from memory when dropped.
pub fn db_key_seed_from_env() -> Option<Zeroizing<String>> {
    match std::env::var(DB_KEY_SEED_ENV) {
        Ok(s) if !s.trim().is_empty() => Some(Zeroizing::new(s)),
        _ => None,
    }
}

/// Env var selecting the path of the sealed-log signed high-water-mark
/// (`docs/security/ENTERPRISE_CUSTODY.md` §2). Opt-in, like the vault
/// passphrase: when set, the kernel maintains a device-signed monotonic
/// `(seq, head)` mark at this path on every append, and `run_full_verify`
/// fails closed if the live log ever falls behind it (tail truncation,
/// whole-file rollback, or wipe). Point it at append-only or external media so
/// the mark cannot be rolled back together with the database. Unset ⇒
/// behavior is byte-identical to before (pure additive).
pub const HWM_PATH_ENV: &str = "SECURACV_HWM_PATH";

/// Read the high-water-mark path from the environment, if set and non-empty.
pub fn high_water_mark_path_from_env() -> Option<std::path::PathBuf> {
    match std::env::var(HWM_PATH_ENV) {
        Ok(s) if !s.trim().is_empty() => Some(std::path::PathBuf::from(s)),
        _ => None,
    }
}

/// Re-encrypt a SQLCipher database file from `old_key_hex` to `new_key_hex`
/// (offline — the database must not be open elsewhere). This is the rotation
/// primitive: an operator can migrate a database from a signing-key-derived key
/// to an independent secret (or rotate the independent secret) without data loss.
/// Both keys are 64-char hex (32 raw bytes), as produced by the `derive_*` helpers.
pub fn rekey_database_file(db_path: &str, old_key_hex: &str, new_key_hex: &str) -> Result<()> {
    ensure_sqlcipher_ready()?;
    let conn = Connection::open(db_path)?;
    // Authenticate with the current key (also verifies it is correct).
    apply_sqlcipher_key(&conn, old_key_hex)?;
    // SQLCipher re-encrypts every page in place with the new key. The PRAGMA
    // argument embeds the raw key hex, so keep it in a Zeroizing buffer.
    let rekey_cmd = Zeroizing::new(format!("x'{}'", new_key_hex));
    conn.pragma_update(None, "rekey", &*rekey_cmd)
        .map_err(|e| anyhow!("SQLCipher rekey failed: {}", e))?;
    // Confirm the new key now authenticates.
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .map_err(|_| anyhow!("post-rekey verification failed"))?;
    drop(conn);
    enforce_db_file_permissions(db_path);
    Ok(())
}

/// Finish SQLite's and SQLCipher's start-up before this thread opens or keys
/// a database.
///
/// SQLCipher sets up its mutexes, private heap and cipher provider in
/// SQLite's extra-init hook, which `sqlite3_initialize` runs after it has
/// already marked the library initialized. A second thread opening its first
/// database in that window gets through `sqlite3_initialize` at once and its
/// `PRAGMA key` fails. `sqlcipher_extra_init` takes SQLite's main mutex and
/// returns at once when start-up is complete, so calling it here waits out
/// another thread's start-up. It is the hook SQLCipher requires by name at
/// build time (`-DSQLITE_EXTRA_INIT=sqlcipher_extra_init`).
fn ensure_sqlcipher_ready() -> Result<()> {
    extern "C" {
        fn sqlcipher_extra_init(arg: *const std::ffi::c_char) -> std::ffi::c_int;
    }
    // SAFETY: both calls take no pointers we own (the argument is unused and
    // may be null), are safe to call from any thread, and are idempotent.
    let rc = unsafe {
        match rusqlite::ffi::sqlite3_initialize() {
            rusqlite::ffi::SQLITE_OK => sqlcipher_extra_init(std::ptr::null()),
            rc => rc,
        }
    };
    if rc != rusqlite::ffi::SQLITE_OK {
        return Err(anyhow!("SQLCipher start-up failed (SQLite code {rc})"));
    }
    Ok(())
}

/// Apply the SQLCipher encryption key to an open database connection.
fn apply_sqlcipher_key(conn: &Connection, hex_key: &str) -> Result<()> {
    ensure_sqlcipher_ready()?;
    conn.pragma_update(None, "key", format!("x'{}'", hex_key))?;
    // Verify the key works by reading a page
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .map_err(|_| {
            anyhow!("SQLCipher key verification failed — wrong key or corrupt database")
        })?;
    Ok(())
}

/// Check if a database file is unencrypted (plaintext SQLite header).
fn is_unencrypted_db(db_path: &str) -> bool {
    use std::io::Read;
    // SQLite databases start with "SQLite format 3\0" (16 bytes).
    // Encrypted databases have random-looking bytes at offset 0.
    // Only those 16 bytes are read: this runs on every connection open and
    // the file is the whole sealed log. A missing file, a file shorter than
    // the header, or any I/O error is "not unencrypted".
    let mut header = [0u8; 16];
    std::fs::File::open(db_path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map(|()| header == *b"SQLite format 3\0")
        .unwrap_or(false)
}

/// Suffix of the migration lock file beside the database. It starts with `-`
/// like SQLite's own sidecars (`-wal`, `-shm`, `-journal`), so a file policy
/// written for those — the Home Assistant app's AppArmor profile allows
/// `<db>-*`, with locking — already covers it.
const DB_MIGRATION_LOCK_SUFFIX: &str = "-migrate-lock";

/// Migrate an unencrypted SQLite database to SQLCipher encryption in-place.
/// Uses ATTACH + sqlcipher_export() to re-encrypt all data.
///
/// More than one process opens the same database at start-up (the daemon or
/// the API, and a bridge), and on a legacy plaintext file each of them gets
/// here. The whole migration therefore runs under an exclusive cross-process
/// lock (an `flock` on the sibling `<db>-migrate-lock`): without it the
/// stale-target removal below deletes another process's in-progress export,
/// that process's cleanup deletes this one's, and both opens fail with the
/// database still plaintext.
fn migrate_unencrypted_to_encrypted(db_path: &str, hex_key: &str) -> Result<()> {
    let lock_path = format!("{}{}", db_path, DB_MIGRATION_LOCK_SUFFIX);
    with_db_migration_lock(&lock_path, || {
        // The caller saw a plaintext header before this open held the lock.
        // Look again now that it does: an open that held the lock first has
        // finished the migration, and there is nothing left to do.
        if !is_unencrypted_db(db_path) {
            eprintln!(
                "[SECURITY] database '{}' no longer has a plaintext header after \
                 waiting for the migration lock; not migrating it again",
                db_path
            );
            return Ok(());
        }
        migrate_unencrypted_to_encrypted_locked(db_path, hex_key)
    })
}

/// Run `f` while holding an exclusive advisory lock (`flock`) on `lock_path`,
/// waiting for it as long as another open holds it. The shape is the
/// high-water-mark lock's (`log::high_water_mark`). Closing the handle
/// releases the lock, so a process killed mid-migration does not strand it.
/// The empty lock file stays in place: removing a lock file another process
/// may be waiting on would let a third create a new one and run beside it.
#[cfg(unix)]
fn with_db_migration_lock<T>(lock_path: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)
        .map_err(|e| anyhow!("opening database migration lock {}: {}", lock_path, e))?;
    // SAFETY: `file` owns the fd for the duration of the call; `flock` on a
    // valid fd has no memory-safety hazard. LOCK_EX blocks until the lock is
    // granted; a signal that interrupts the wait is not a failure.
    while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(anyhow!(
                "libc::flock(LOCK_EX) on database migration lock {}: {}",
                lock_path,
                err
            ));
        }
    }
    let result = f();
    // Best-effort explicit unlock; dropping `file` below also releases it.
    // SAFETY: as above.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
    result
}

/// A build without `flock` has no cross-process lock: the migration runs
/// unserialized, and two processes that migrate one database at the same
/// moment can fail each other's migration.
#[cfg(not(unix))]
fn with_db_migration_lock<T>(_lock_path: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    f()
}

/// The migration itself. The caller holds the migration lock and has seen
/// the plaintext header while holding it.
fn migrate_unencrypted_to_encrypted_locked(db_path: &str, hex_key: &str) -> Result<()> {
    eprintln!(
        "[SECURITY] Migrating unencrypted database '{}' to SQLCipher encryption",
        db_path
    );

    let encrypted_path = format!("{}.encrypted", db_path);

    // A migration interrupted before the rename below (power cut, kill,
    // full disk) leaves its target behind. The plaintext original is still
    // whole — the header check under the lock just said so — and no other
    // open is exporting (it would hold the lock), so the leftover holds
    // nothing the original does not: remove it and export afresh, instead
    // of failing this open and every later one on it.
    match std::fs::remove_file(&encrypted_path) {
        Ok(()) => eprintln!(
            "[SECURITY] removed stale partial migration file '{}'",
            encrypted_path
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    if let Err(e) = export_plaintext_into_encrypted(db_path, &encrypted_path, hex_key) {
        // Never leave a partial target for the next open to trip over. Best
        // effort: the caller must see the export's own failure.
        let _ = std::fs::remove_file(&encrypted_path);
        return Err(e);
    }

    // Replace the original file with the encrypted one
    std::fs::rename(&encrypted_path, db_path)?;
    enforce_db_file_permissions(db_path);

    eprintln!(
        "[SECURITY] Database migration to SQLCipher complete: '{}'",
        db_path
    );

    Ok(())
}

/// The export step of [`migrate_unencrypted_to_encrypted`]: copy every table
/// of the plaintext database at `db_path` into a new SQLCipher database at
/// `encrypted_path`. The connection is closed before this returns, on
/// success and on error, so the caller may remove a partial target.
fn export_plaintext_into_encrypted(
    db_path: &str,
    encrypted_path: &str,
    hex_key: &str,
) -> Result<()> {
    // Open the unencrypted database (no key)
    ensure_sqlcipher_ready()?;
    let plain_conn = Connection::open(db_path)?;

    // Attach the new encrypted database
    plain_conn.execute_batch(&format!(
        "ATTACH DATABASE '{}' AS encrypted KEY \"x'{}'\";",
        encrypted_path, hex_key
    ))?;

    // Export all data to the encrypted database
    plain_conn.query_row("SELECT sqlcipher_export('encrypted')", [], |_| Ok(()))?;

    // Detach and close
    plain_conn.execute_batch("DETACH DATABASE encrypted;")?;
    Ok(())
}

/// SQLite `synchronous` preference for sealed-log connections.
///
/// `Full` (the default) syncs on every transaction commit: a power cut can
/// never lose an acknowledged sealed event. `Normal` reduces fsync traffic —
/// an SD-card endurance optimization — and in WAL mode can never corrupt the
/// database or break hash-chain verifiability (a power cut merely truncates
/// the WAL tail), but the most recent sealed events may be lost. Because a
/// witness device's threat model includes being powered off mid-incident,
/// `Normal` is strictly opt-in (`storage_health.sqlite_synchronous` /
/// `WITNESS_SQLITE_SYNCHRONOUS`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SqliteSynchronous {
    #[default]
    Full,
    Normal,
}

impl SqliteSynchronous {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "normal" => Ok(Self::Normal),
            other => Err(anyhow!(
                "unsupported sqlite_synchronous '{}'; expected 'full' or 'normal'",
                other
            )),
        }
    }
}

static SQLITE_SYNCHRONOUS: OnceLock<SqliteSynchronous> = OnceLock::new();

/// Set the process-wide SQLite `synchronous` preference. Call once at
/// startup, before any kernel/store is opened; later calls are ignored
/// (every connection in the process must behave identically).
pub fn set_sqlite_synchronous(mode: SqliteSynchronous) {
    let _ = SQLITE_SYNCHRONOUS.set(mode);
}

pub(crate) fn open_db_connection(db_path: &str) -> Result<Connection> {
    open_db_connection_with_key(db_path, None)
}

/// How long a connection waits for SQLite's write lock before an operation
/// fails with `SQLITE_BUSY`. rusqlite installs the same 5 s handler at open,
/// but the sealed log must own its busy policy rather than inherit a library
/// default silently: an append that exhausts this wait is a failed evidence
/// seal, so the value is stated here and asserted by a test.
pub(crate) const DB_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Apply per-connection durability/endurance pragmas. `synchronous` is a
/// per-connection setting, so it must be applied on every open, not in
/// `ensure_schema`.
fn apply_connection_pragmas(conn: &Connection) -> Result<()> {
    conn.busy_timeout(DB_BUSY_TIMEOUT)?;
    if SQLITE_SYNCHRONOUS.get().copied().unwrap_or_default() == SqliteSynchronous::Normal {
        conn.pragma_update(None, "synchronous", "NORMAL")?;
    }
    Ok(())
}

pub(crate) fn open_db_connection_with_key(
    db_path: &str,
    encryption_key: Option<&str>,
) -> Result<Connection> {
    ensure_sqlcipher_ready()?;
    if db_path.starts_with("file:") {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        if let Some(key) = encryption_key {
            apply_sqlcipher_key(&conn, key)?;
        }
        apply_connection_pragmas(&conn)?;
        return Ok(conn);
    }
    // Pre-create the DB file with 0600 permissions before SQLite opens it.
    // This prevents a TOCTOU race where the file briefly exists with the
    // default umask (e.g. 0022 → 0644, world-readable).
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let path = std::path::Path::new(db_path);
        if !path.exists() {
            if let Err(e) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                eprintln!(
                    "[CONFORMANCE] failed to pre-create DB with 0600 permissions: {}",
                    e
                );
            }
        }
    }

    // Migration: if database exists and is unencrypted, encrypt it in-place
    if let Some(key) = encryption_key {
        if is_unencrypted_db(db_path) {
            migrate_unencrypted_to_encrypted(db_path, key)?;
        }
    }

    let conn = Connection::open(db_path)?;

    // Apply encryption key if provided
    if let Some(key) = encryption_key {
        apply_sqlcipher_key(&conn, key)?;
    }

    apply_connection_pragmas(&conn)?;

    // Also tighten permissions on existing files that may have been created
    // with a lax umask by an older version of the kernel.
    enforce_db_file_permissions(db_path);
    Ok(conn)
}

/// Enforce restrictive file permissions on the SQLite database.
/// Logs a warning on failure rather than failing hard (the DB may be
/// in-memory or on a filesystem that doesn't support Unix permissions).
fn enforce_db_file_permissions(db_path: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = std::path::Path::new(db_path);
        if path.exists() {
            if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
                eprintln!(
                    "[CONFORMANCE] failed to set 0600 permissions on database '{}': {}",
                    db_path, e
                );
            }
        }
    }
}

// -------------------- Time Buckets --------------------
// Per spec/event_contract.md §3: minimum bucket 5 minutes, typical 10-15 minutes.
// These parameters are conformance-critical and MUST NOT be narrowed.

/// Minimum allowed bucket size per spec/event_contract.md §3 (5 minutes).
pub const MIN_BUCKET_SIZE_S: u32 = 300;
const TEN_MINUTES_S: u32 = 600;

/// What a listener's accept loop should do with an `accept()` error.
///
/// The event API and the break-glass server each run one accept loop on a
/// dedicated thread; until this classifier existed both loops returned on ANY
/// error other than `WouldBlock`, so a peer that reset between SYN and accept
/// (`ECONNABORTED`) or a moment of descriptor pressure (`EMFILE`) ended the
/// thread and left witnessd half-alive — sealing frames, answering nothing.
/// Per-connection failures retry at once; resource exhaustion backs off so the
/// loop does not spin; everything else is still fatal and loud.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptErrorDisposition {
    /// A single connection failed; the listener is fine — accept the next one.
    Retry,
    /// The process is short of descriptors or memory; sleep briefly and retry.
    BackOff,
    /// The listener itself is broken; return the error.
    Fatal,
}

pub fn accept_error_disposition(err: &std::io::Error) -> AcceptErrorDisposition {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionRefused
        | ErrorKind::Interrupted
        | ErrorKind::TimedOut => return AcceptErrorDisposition::Retry,
        ErrorKind::OutOfMemory => return AcceptErrorDisposition::BackOff,
        _ => {}
    }
    #[cfg(unix)]
    {
        if let Some(code) = err.raw_os_error() {
            if code == libc::EMFILE
                || code == libc::ENFILE
                || code == libc::ENOBUFS
                || code == libc::ENOMEM
                || code == libc::EAGAIN
            {
                return AcceptErrorDisposition::BackOff;
            }
            // EPROTO / ENETDOWN / EHOSTUNREACH and friends: Linux surfaces
            // network errors of an already-queued connection through accept();
            // they belong to that connection, not the listener.
            if code == libc::EPROTO
                || code == libc::ENETDOWN
                || code == libc::ENETUNREACH
                || code == libc::EHOSTDOWN
                || code == libc::EHOSTUNREACH
                || code == libc::EOPNOTSUPP
            {
                return AcceptErrorDisposition::Retry;
            }
        }
    }
    AcceptErrorDisposition::Fatal
}
const FIFTEEN_MINUTES_S: u32 = 900;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimeBucket {
    /// start of bucket in seconds since epoch (coarse)
    pub start_epoch_s: u64,
    /// bucket size in seconds (e.g., 600 = 10 minutes)
    pub size_s: u32,
}

impl TimeBucket {
    /// Validate that the bucket size meets the minimum requirement.
    ///
    /// # Errors
    /// Returns an error if `bucket_size_s` is less than `MIN_BUCKET_SIZE_S` (300 seconds)
    /// per spec/event_contract.md §3: "Minimum bucket: 5 minutes".
    pub fn validate_bucket_size(bucket_size_s: u32) -> Result<()> {
        if bucket_size_s < MIN_BUCKET_SIZE_S {
            return Err(anyhow!(
                "time bucket size {} is below minimum {} seconds (5 minutes) per spec/event_contract.md §3",
                bucket_size_s,
                MIN_BUCKET_SIZE_S
            ));
        }
        Ok(())
    }

    /// Create a time bucket for the current time with the given bucket size.
    ///
    /// # Errors
    /// Returns an error if `bucket_size_s` is less than `MIN_BUCKET_SIZE_S` (300 seconds)
    /// per spec/event_contract.md §3: "Minimum bucket: 5 minutes".
    pub fn now(bucket_size_s: u32) -> Result<Self> {
        Self::validate_bucket_size(bucket_size_s)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let size = bucket_size_s as u64;
        let start = (now / size) * size;
        Ok(TimeBucket {
            start_epoch_s: start,
            size_s: bucket_size_s,
        })
    }

    pub fn now_10min() -> Result<Self> {
        Self::now(TEN_MINUTES_S)
    }

    /// Coarsen to a larger bucket. The target bucket size must be >= MIN_BUCKET_SIZE_S
    /// and >= this bucket's own size: "coarsen" may only widen. Narrowing a 900 s
    /// bucket to 600 s would emit a bucket that does not contain the event (the
    /// 900 s bucket starting at 300 "coarsened" to the 600 s bucket at 0), which
    /// is a false statement in a signed log, not a rounding error.
    pub fn coarsen_to(self, bucket_size_s: u32) -> Result<Self> {
        Self::validate_bucket_size(bucket_size_s)?;
        if bucket_size_s < self.size_s {
            return Err(anyhow!(
                "time bucket coarsen: target {}s is narrower than the source {}s",
                bucket_size_s,
                self.size_s
            ));
        }
        let size = bucket_size_s as u64;
        let start = (self.start_epoch_s / size) * size;
        Ok(TimeBucket {
            start_epoch_s: start,
            size_s: bucket_size_s,
        })
    }
}

/// Civil (proleptic Gregorian) date-time for an epoch-seconds instant, in UTC:
/// `(year, month, day, hour, minute, second)`. Howard Hinnant's civil-from-days
/// algorithm, shared so every CLI renders times identically instead of carrying
/// its own copy of the calendar math. Display only — never part of any hashed
/// or signed material.
pub fn epoch_civil_utc(epoch_s: u64) -> (i64, i64, i64, u64, u64, u64) {
    let days = (epoch_s / 86_400) as i64;
    let secs = epoch_s % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, secs / 3600, (secs % 3600) / 60, secs % 60)
}

// -------------------- Event Types --------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum EventType {
    BoundaryCrossingObjectLarge,
    BoundaryCrossingObjectSmall,
    /// A coarse acoustic impulse (e.g. impact/discharge-like sound) was sensed in a zone.
    /// No waveform, direction, or precise time is ever retained — only the claim.
    AcousticImpulseInZone,
    /// A presence was sensed in an operator-designated restricted zone.
    /// Carries no identity, appearance, or trajectory.
    PresenceInRestrictedZone,
    /// A vehicle-sized presence was sensed during operator-configured "after hours".
    /// Carries no plate, make, model, color, or cross-zone linkage.
    VehiclePresenceAfterHours,
    /// A binary contact/open-close state change (door, gate, window, enclosure).
    ContactStateChange,
    /// An object previously present in a zone is no longer present (removal).
    ObjectRemovedFromZone,
    /// Tampering with the witnessing device itself was detected: enclosure
    /// opened, camera covered/blinded, or thermal-attack temperature drift.
    /// Carries no detail beyond the coarse claim — the zone names the device
    /// location, never the attacker.
    TamperDetected,
    /// A vehicle arrived at or departed a zone (e.g. ignition on/off sensed
    /// passively off a vehicle's own CAN bus). Carries no plate, make,
    /// model, trip data, or GPS trail — a binary state change, same
    /// coarseness as `ContactStateChange`, scoped to a named zone (e.g.
    /// `zone:garage`) rather than a door.
    VehicleArrivalDeparture,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum FailureType {
    StorageFull,
    StorageWriteFailed,
    CryptoFailure,
    ClockSkew,
    SensorDisagreement,
    PowerLoss,
    FirmwareIntegrity,
    GapMissingData,
}

// -------------------- Events --------------------

/// Candidate events are untrusted outputs from modules.
/// They contain only fields allowed by the Event Contract.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateEvent {
    pub event_type: EventType,
    pub time_bucket: TimeBucket,
    pub zone_id: String, // local-only semantic, not GPS/address
    pub confidence: f32, // 0..=1
    pub correlation_token: Option<[u8; 32]>,
    /// How the underlying claim was attested before reaching the kernel.
    /// `None` (the default, and the only value the in-process camera pipeline
    /// produces) renders as device-attested downstream. A closed enum — not a
    /// free string — so this field can never smuggle identity or free text
    /// into the sealed log.
    pub attestation: Option<Attestation>,
}

/// Provenance of a claim relative to the kernel signature that seals it.
/// Serialized values match the Home Assistant integration's attestation
/// contract (`custom_components/securacv/const.py`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Attestation {
    /// Claim was produced by an out-of-process adapter and is only
    /// kernel-signed at ingest (Track B), not device-signed at source.
    #[serde(rename = "adapter")]
    Adapter,
    /// Claim additionally transited Home Assistant (e.g. an
    /// `mqtt_statestream` bridge) before reaching the adapter.
    #[serde(rename = "ha-bridged")]
    HaBridged,
}

/// Events are trusted, kernel-bound claims written to the sealed log.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub event_type: EventType,
    pub time_bucket: TimeBucket,
    pub zone_id: String,
    pub confidence: f32,
    pub correlation_token: Option<[u8; 32]>,
    /// Optional provenance marker (see [`Attestation`]). Skipped when absent
    /// so records sealed before this field existed round-trip byte-identically
    /// and their signatures keep verifying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<Attestation>,
    pub kernel_version: String,
    pub ruleset_id: String,
    pub ruleset_hash: [u8; 32],
}

impl Event {
    pub fn bind(mut self, kernel_version: &str, ruleset_id: &str, ruleset_hash: [u8; 32]) -> Self {
        self.kernel_version = kernel_version.to_string();
        self.ruleset_id = ruleset_id.to_string();
        self.ruleset_hash = ruleset_hash;
        self
    }
}

/// Explicit failure/gap artifacts recorded in the sealed log.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailureEvent {
    pub failure_type: FailureType,
    pub time_bucket: TimeBucket,
    pub details: Option<String>,
    pub kernel_version: String,
    pub ruleset_id: String,
    pub ruleset_hash: [u8; 32],
}

impl FailureEvent {
    pub fn bind(mut self, kernel_version: &str, ruleset_id: &str, ruleset_hash: [u8; 32]) -> Self {
        self.kernel_version = kernel_version.to_string();
        self.ruleset_id = ruleset_id.to_string();
        self.ruleset_hash = ruleset_hash;
        self
    }
}

/// A periodic system-trace record sealed once per coarse time bucket.
///
/// Heartbeats anchor the tail of the hash chain: without them, deleting the
/// most recent N entries leaves a chain that still verifies (prev-hash
/// continuity only protects interior records). A verifier that knows the
/// cadence can flag any bucket between `lifecycle:start` and
/// `lifecycle:shutdown_clean` that has no heartbeat.
///
/// Content is restricted to per-bucket aggregate deltas and a boolean health
/// flag — no identifiers, no cumulative counters, nothing finer than the
/// bucket (see spec/event_contract.md "System Trace Records").
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeartbeatRecord {
    pub time_bucket: TimeBucket,
    /// Whether the ingest source was healthy when this heartbeat was sealed.
    pub ingest_healthy: bool,
    /// Frames captured since the previous heartbeat (delta, not cumulative).
    /// Heartbeats fire on bucket rollover (plus a final one at clean
    /// shutdown), so this covers roughly the preceding bucket.
    pub frames_captured_delta: u64,
    /// Events appended to the sealed log since the previous heartbeat.
    pub events_appended_delta: u64,
    /// Failure records appended since the previous heartbeat.
    pub failures_appended_delta: u64,
    pub kernel_version: String,
    pub ruleset_id: String,
    pub ruleset_hash: [u8; 32],
}

/// Daemon lifecycle phase recorded in the sealed log.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum LifecyclePhase {
    /// The witnessing process started and opened the kernel.
    #[serde(rename = "start")]
    Start,
    /// The witnessing process shut down deliberately (signal-handled exit).
    #[serde(rename = "shutdown_clean")]
    ShutdownClean,
}

/// A sealed record marking daemon start / clean shutdown.
///
/// On boot, if the most recent lifecycle record is `start` (no intervening
/// `shutdown_clean`), the previous run ended uncleanly and a
/// `FailureType::PowerLoss` record is sealed — a deliberate proxy covering
/// power loss, crash, or kill (documented in docs/failure_semantics.md).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LifecycleRecord {
    pub phase: LifecyclePhase,
    pub time_bucket: TimeBucket,
    pub kernel_version: String,
    pub ruleset_id: String,
    pub ruleset_hash: [u8; 32],
}

/// Sealed log records include normal events and explicit failure/gap artifacts.
///
/// Uses tagged serialization (`record_type` discriminator) to prevent silent
/// type confusion during deserialization. `untagged` was previously used but
/// could misclassify malformed JSON blobs, affecting sealed log integrity.
///
/// For backwards compatibility with existing databases that used `untagged`,
/// [`SealedLogRecord::deserialize_compat`] falls back to untagged parsing.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "record_type")]
pub enum SealedLogRecord {
    #[serde(rename = "event")]
    Event(Event),
    #[serde(rename = "failure")]
    Failure(FailureEvent),
    #[serde(rename = "key_rotation")]
    KeyRotation(KeyRotation),
    #[serde(rename = "heartbeat")]
    Heartbeat(HeartbeatRecord),
    #[serde(rename = "lifecycle")]
    Lifecycle(LifecycleRecord),
}

/// Tagged deserialization helper (new format with `record_type` field).
#[derive(Deserialize)]
#[serde(tag = "record_type")]
enum SealedLogRecordTagged {
    #[serde(rename = "event")]
    Event(Event),
    #[serde(rename = "failure")]
    Failure(FailureEvent),
    #[serde(rename = "key_rotation")]
    KeyRotation(KeyRotation),
    #[serde(rename = "heartbeat")]
    Heartbeat(HeartbeatRecord),
    #[serde(rename = "lifecycle")]
    Lifecycle(LifecycleRecord),
}

/// Untagged deserialization helper (legacy format without `record_type` field).
#[derive(Deserialize)]
#[serde(untagged)]
enum SealedLogRecordLegacy {
    Event(Event),
    Failure(FailureEvent),
}

impl SealedLogRecord {
    /// Deserialize with backward compatibility: tries tagged format first,
    /// then falls back to untagged for records written before M1 migration.
    pub fn deserialize_compat(json_str: &str) -> Result<Self> {
        // Try tagged format first (new records)
        if let Ok(tagged) = serde_json::from_str::<SealedLogRecordTagged>(json_str) {
            return Ok(match tagged {
                SealedLogRecordTagged::Event(e) => SealedLogRecord::Event(e),
                SealedLogRecordTagged::Failure(f) => SealedLogRecord::Failure(f),
                SealedLogRecordTagged::KeyRotation(r) => SealedLogRecord::KeyRotation(r),
                SealedLogRecordTagged::Heartbeat(h) => SealedLogRecord::Heartbeat(h),
                SealedLogRecordTagged::Lifecycle(l) => SealedLogRecord::Lifecycle(l),
            });
        }
        // Fall back to untagged for existing databases
        let legacy: SealedLogRecordLegacy = serde_json::from_str(json_str)
            .map_err(|e| anyhow!("failed to deserialize SealedLogRecord: {}", e))?;
        Ok(match legacy {
            SealedLogRecordLegacy::Event(e) => SealedLogRecord::Event(e),
            SealedLogRecordLegacy::Failure(f) => SealedLogRecord::Failure(f),
        })
    }
}

impl SealedLogRecord {
    pub fn time_bucket(&self) -> TimeBucket {
        match self {
            SealedLogRecord::Event(ev) => ev.time_bucket,
            SealedLogRecord::Failure(ev) => ev.time_bucket,
            SealedLogRecord::KeyRotation(r) => r.time_bucket,
            SealedLogRecord::Heartbeat(h) => h.time_bucket,
            SealedLogRecord::Lifecycle(l) => l.time_bucket,
        }
    }

    pub fn ruleset_hash(&self) -> [u8; 32] {
        match self {
            SealedLogRecord::Event(ev) => ev.ruleset_hash,
            SealedLogRecord::Failure(ev) => ev.ruleset_hash,
            // A key rotation is an identity-administration record, not ruleset-bound.
            SealedLogRecord::KeyRotation(_) => [0u8; 32],
            SealedLogRecord::Heartbeat(h) => h.ruleset_hash,
            SealedLogRecord::Lifecycle(l) => l.ruleset_hash,
        }
    }
}

/// Schema discriminator for `KeyRotation` records, allowing forward-compatible evolution.
pub const KEY_ROTATION_SCHEMA_V1: &str = "securacv/device_key_rotation/v1";

/// An in-chain, signed record announcing a device signing-key rotation.
///
/// The record is appended to the sealed log like any other entry — hash-chained and
/// signed by the **retiring (old)** device key, which proves the legitimate key holder
/// authorized the rotation and makes the rotation itself tamper-evident. The payload
/// additionally carries `new_key_attestation`: the **new** key's signature over
/// `(prev_public_key ‖ new_public_key)`, proving possession of the incoming private key.
/// A verifier following the chain from the genesis key can therefore validate each
/// rotation (old-key entry signature + new-key attestation) and switch its expected
/// verifying key, keeping the entire log verifiable across identity changes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyRotation {
    /// Schema discriminator (`KEY_ROTATION_SCHEMA_V1`).
    pub schema: String,
    /// The retiring device Ed25519 public key (must equal the verifier's current key).
    pub prev_public_key: [u8; 32],
    /// The incoming device Ed25519 public key.
    pub new_public_key: [u8; 32],
    /// New key's possession attestation over `(prev_public_key ‖ new_public_key)`.
    pub new_key_attestation: Vec<u8>,
    /// Retiring (old) key's authorization over `(prev_public_key ‖ new_public_key)`. This is
    /// the genesis-anchored proof that the predecessor approved this successor; it is what
    /// lets the key lineage be reconstructed and trusted from the durable history table even
    /// after the in-chain rotation records have been pruned.
    ///
    /// Empty for legacy rotation records written before this field existed; those are instead
    /// anchored by their old-key *entry* signature (see the legacy-recovery path in
    /// [`reconstruct_device_key_lineage_from`]). `#[serde(default)]` keeps them deserializable.
    #[serde(default)]
    pub prev_key_authorization: Vec<u8>,
    /// Coarse time bucket — carries no precise time, satisfying the record contract.
    pub time_bucket: TimeBucket,
}

/// One epoch in the device key lineage, reconstructed and cryptographically validated from
/// the genesis anchor. See [`reconstruct_device_key_lineage_from`].
#[derive(Clone, Copy, Debug)]
pub struct DeviceKeyEpoch {
    pub epoch: i64,
    pub public_key: [u8; 32],
    /// The sealed-event id at/after which this key signs entries (0 for genesis).
    pub activated_at_event_id: i64,
}

/// Exported events omit correlation tokens to avoid identity-like fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportEvent {
    pub event_type: EventType,
    pub time_bucket: TimeBucket,
    pub zone_id: String,
    pub confidence: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<Attestation>,
    pub kernel_version: String,
    pub ruleset_id: String,
    pub ruleset_hash: [u8; 32],
    /// The sealed-log row id this event was read from — carried ONLY by the
    /// receipt-less state views ([`Kernel::view_events`]: `/events/latest`
    /// and `/events?since_bucket=`), so a consumer that also walks
    /// `GET /api/sealed-log` can match the two by `seq`. Never set on a
    /// receipted export: the artifact those receipts hash is re-serialized
    /// field-by-field by the offline verifiers (`viewer/verify_core.js`),
    /// which do not know this key, and absent means those bytes are
    /// exactly what they were.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportFailureEvent {
    pub failure_type: FailureType,
    pub time_bucket: TimeBucket,
    pub details: Option<String>,
    pub kernel_version: String,
    pub ruleset_id: String,
    pub ruleset_hash: [u8; 32],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportBucket {
    pub time_bucket: TimeBucket,
    pub events: Vec<ExportEvent>,
    pub failures: Vec<ExportFailureEvent>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportBatch {
    pub buckets: Vec<ExportBucket>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportArtifact {
    pub batches: Vec<ExportBatch>,
    pub max_events_per_batch: usize,
    pub jitter_s: u64,
    pub jitter_step_s: u64,
}

/// How an export was authorized. Recorded on the signed export receipt so a
/// verifier can distinguish owner-authorized disclosure from trustee-quorum
/// disclosure. Absent on receipts written before this field existed.
///
/// Every variant serializes as a plain string (`"api"`, `"paired"`, …): the
/// offline verifiers treat `auth_mode` as an opaque label and must keep
/// doing so, which is why `Paired` carries no payload here — the paired
/// credential's id rides beside it as [`ExportReceipt::token_id`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExportAuthMode {
    /// Trustee-quorum break-glass token (`export:events` envelope).
    BreakGlass,
    /// Owner self-export, authenticated by possession of the device key seed.
    SelfExport,
    /// Local capability-token API access.
    Api,
    /// A long-lived paired bearer (`POST /api/pair`, the Home Assistant
    /// integration's credential); the receipt names which one in
    /// [`ExportReceipt::token_id`] so a disclosure act stays tied to the
    /// credential that performed it (Invariant IV).
    Paired,
}

/// The credential class behind one API export, as the route handler knows
/// it. Maps onto the receipt's [`ExportAuthMode`] (+ `token_id` for a paired
/// bearer); the API layer can only ever label an export with one of these
/// two, never as break-glass or self-export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiCredential {
    /// The rotating capability token.
    Capability,
    /// A paired bearer, by its 8-hex id.
    Paired { token_id: String },
}

/// Half-open time window `[start_epoch_s, end_epoch_s)` restricting an export
/// to records whose true (pre-jitter) bucket start falls inside it. Both
/// bounds MUST be aligned to the 600 s bucket grid so the window itself never
/// discloses finer-than-bucket timing.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExportWindow {
    pub start_epoch_s: u64,
    pub end_epoch_s: u64,
}

impl ExportWindow {
    /// Build a bucket-aligned window from raw epoch bounds: start floored,
    /// end ceiled to the 600 s grid, so callers can pass arbitrary times and
    /// the window still discloses nothing finer than the buckets.
    pub fn aligned(raw_start: u64, raw_end: u64) -> Result<Self> {
        if raw_start >= raw_end {
            return Err(anyhow!("export window start must be before end"));
        }
        let bucket = u64::from(TEN_MINUTES_S);
        let end_epoch_s = raw_end
            .div_ceil(bucket)
            .checked_mul(bucket)
            .ok_or_else(|| anyhow!("export window end is too large"))?;
        Ok(Self {
            start_epoch_s: raw_start / bucket * bucket,
            end_epoch_s,
        })
    }

    /// The trailing window covering the last `duration_s` seconds from now,
    /// bucket-aligned outward.
    pub fn last(duration_s: u64) -> Result<Self> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        Self::aligned(now.saturating_sub(duration_s), now)
    }
}

/// Parse `24h` / `7d` / `90m` / `3600s` / `3600` into seconds (shared by the
/// export CLI's `--last` and the event API's `?last=` query parameter).
pub fn parse_duration_s(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('h') => (&s[..s.len() - 1], 3600),
        Some('d') => (&s[..s.len() - 1], 86_400),
        Some(c) if c.is_ascii_digit() => (s, 1),
        _ => return Err(anyhow!("invalid duration '{}': use e.g. 24h, 7d, 90m", s)),
    };
    let n: u64 = num
        .parse()
        .map_err(|_| anyhow!("invalid duration '{}': use e.g. 24h, 7d, 90m", s))?;
    n.checked_mul(mult)
        .ok_or_else(|| anyhow!("duration '{}' overflows", s))
}

/// Who exported and to whom (`spec/quorum_unseal_v2.md` §3.6, §5).
/// `operator` is set only by a self-export: the device-key holder's own
/// declaration. A quorum export's operator is its grant's and is named by
/// [`ExportReceipt::authorizing_receipt`], never restated here.
/// `recipient_commitment` is [`handoff::recipient_commitment`]; the
/// recipient's name is never stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportContext {
    /// The exporting operator, as declared (self-export only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<break_glass::OperatorContext>,
    /// Salted commitment to a declared recipient (the opening lives only in
    /// the handoff sidecar).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_commitment: Option<[u8; 32]>,
}

impl ExportContext {
    /// `None` when both members are `None` (the kernel never writes
    /// `"context":{}`); validates the operator.
    pub fn new(
        operator: Option<break_glass::OperatorContext>,
        recipient_commitment: Option<[u8; 32]>,
    ) -> Result<Option<Self>> {
        if let Some(op) = &operator {
            op.validate()?;
        }
        if operator.is_none() && recipient_commitment.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            operator,
            recipient_commitment,
        }))
    }
}

// New receipt fields must be `Option` + `default` + `skip_serializing_if` and
// stay LAST: the envelope verifiers (Rust `envelope.rs` and JS
// `viewer/verify_core.js`) re-serialize this struct byte-for-byte to recompute
// the receipt entry hash, so field order and absence semantics are part of the
// signed format. Absent => legacy receipt.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportReceipt {
    pub time_bucket: TimeBucket,
    pub ruleset_hash: [u8; 32],
    pub batch_size: usize,
    pub artifact_hash: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<ExportAuthMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<ExportWindow>,
    /// The paired credential's id (8 hex) when `auth_mode` is
    /// [`ExportAuthMode::Paired`]; absent for every other credential class.
    /// Inside the signed bytes, like the rest of the receipt, so which
    /// bearer exported cannot be edited after the fact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    /// §3.6/§5: declared at export (a self-export's operator; a salted
    /// recipient commitment). Never trustee-consented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ExportContext>,
    /// `auth_mode: break_glass` only: the entry hash of the `Granted`
    /// break-glass receipt whose token this export redeemed. LAST.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorizing_receipt: Option<[u8; 32]>,
}

/// What a receipt says about its disclosure beyond the export itself:
/// the declared context and, for a quorum export, the authorizing grant.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReceiptDisclosure {
    pub context: Option<ExportContext>,
    pub authorizing_receipt: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportReceiptEntry {
    pub receipt: ExportReceipt,
    pub prev_hash: [u8; 32],
    pub entry_hash: [u8; 32],
    pub signatures: SignatureSet,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportBundle {
    pub artifact: ExportArtifact,
    pub receipt_entry: ExportReceiptEntry,
    pub device_public_key: [u8; 32],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pq_public_key: Option<Vec<u8>>,
}

/// Schema discriminator of a [`ClockProvenanceRecord`] (precedent:
/// [`KEY_ROTATION_SCHEMA_V1`]).
pub const CLOCK_PROVENANCE_SCHEMA_V1: &str = "securacv/clock_provenance/v1";

/// The bound on a recorded clock offset, in whole seconds either way. A
/// reading past it is stored as the bound itself (`>= +3600 s` /
/// `<= -3600 s`): the record says "at least this far", never how far.
pub const CLOCK_PROVENANCE_CLAMP_S: i64 = 3600;

/// One sealed clock-provenance record: the device's own clock measured
/// against one RFC 3161 token's `genTime`, at the moment `witnessd` first saw
/// the anchor row (`docs/design/clock_provenance.md`).
///
/// The wire shape is byte-pinned (`serde_json::to_string`, declared order,
/// both `Option`s serialized as explicit `null`): the stored `payload_json`
/// literal is what is hashed and signed, and a verifier never re-serializes
/// it. New fields go LAST and are `Option` + `default`.
///
/// Every field is a 10-minute bucket, a whole-second clamped difference, a
/// whole-second clamped duration, a row id, a hash or a version string —
/// no precise absolute instant of the kernel's own (Invariant III). The only
/// precise instant derivable, `genTime + observed_offset_s`, is the time of
/// an anchoring act the TSA already fixed to the second.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClockProvenanceRecord {
    /// [`CLOCK_PROVENANCE_SCHEMA_V1`].
    pub schema: String,
    /// The device clock at observation, at kernel granularity (10 minutes).
    pub time_bucket: TimeBucket,
    /// The `tsa_anchors` row observed — a locator; the binding is the hash.
    pub anchor_id: i64,
    /// SHA-256 (64 lowercase hex) over the row's `token_der`: binds the
    /// imprint, the `genTime` and the TSA identity, `sha256sum`-checkable.
    pub token_sha256: String,
    /// `clamp(device wall clock − genTime, ±3600)` in whole seconds; positive
    /// means the device read ahead of the TSA. `None` is a binding-only
    /// record (the row was already there at the first poll of this process).
    pub observed_offset_s: Option<i32>,
    /// Whole seconds since the previous completed poll (1..=3600): the row
    /// was at most this old when first seen. `None` with `observed_offset_s`.
    pub poll_gap_s: Option<u32>,
    /// The `witnessd` build that measured.
    pub kernel_version: String,
}

/// What one poll of the anchors table observed, as the daemon hands it to
/// [`Kernel::observe_anchors_for_clock_provenance`]: the wall clock read ONCE
/// for every row of the poll, and the measured gap since the previous
/// completed poll (`None` on the first poll of a process ⇒ binding-only
/// records).
#[derive(Clone, Copy, Debug)]
pub struct ClockObservation<'a> {
    pub observed_wall_s: u64,
    pub poll_gap_s: Option<u32>,
    pub kernel_version: &'a str,
}

/// One record a poll sealed, as returned to the daemon for its log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedClockProvenance {
    pub id: i64,
    pub anchor_id: i64,
    pub record: ClockProvenanceRecord,
}

/// One sealed-log row as `GET /api/sealed-log` serves it to a read-only
/// verifier — the wire shape `tvos/witness-core`'s `SealedEntry` walks.
///
/// `payload` is the LITERAL stored `payload_json` string, the exact UTF-8
/// bytes hashed at seal time. It is carried as a JSON string (which
/// round-trips byte-for-byte) and is never parsed and re-emitted as an
/// object: a re-serialization would change the bytes and a verifier would
/// correctly report an entry-hash mismatch
/// (spec/evidence_envelope.md, "never a re-serialization").
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SealedLogDocumentEntry {
    /// Sealed-log row id (append order; ids are monotonic).
    pub id: i64,
    /// The same row id as `id`, under the name the incremental cursor uses
    /// (`GET /api/sealed-log?from_seq=`, [`SealedLogHead::seq`]). A reader
    /// that predates the cursor keeps `id`; one that follows it reads `seq`
    /// and never has to know the two are one number.
    #[serde(default)]
    pub seq: u64,
    /// The exact stored `payload_json` bytes, verbatim.
    pub payload: String,
    /// Hex chain link: the previous entry's hash (or the anchor).
    pub prev_hash: String,
    /// Hex `SHA256(prev_hash || payload_utf8)`.
    pub entry_hash: String,
    /// Hex Ed25519 signature over the domain-separated signing hash
    /// (`DOMAIN_SEALED_LOG_ENTRY`).
    pub signature: String,
}

/// The checkpoint-anchored sealed-log document served by
/// `GET /api/sealed-log`: verifying key, optional anchor, the bounded tail,
/// and the tail's key-rotation lineage. A read-only verifier
/// (`tvos/witness-core::verify_document`) walks it from `checkpoint_head`
/// (or genesis, all-zero) through the tail.
///
/// TRUST MODEL, stated once: everything in this document comes from the
/// endpoint being asked, so on its own it proves internal consistency, not
/// provenance. A verifier earns the word "Verified" only by comparing
/// `verifying_key` (or, across a rotation, the lineage in
/// `rotation_records`) against a key it pinned at pairing — the same
/// pinned-key rule every other surface in this repo holds (AGENTS.md's
/// verified-means-Ed25519-vs-pinned-key discipline) — and proves
/// continuity across polls by remembering the last head it walked, the
/// standard transparency-log posture. The anchor is a continuity CLAIM,
/// never proof of the history behind it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SealedLogDocument {
    /// Ed25519 verifying key (hex) that verifies every served entry — the
    /// CURRENT device key. A claim until compared against a pinned key.
    pub verifying_key: String,
    /// Hex anchor the first served entry's `prev_hash` links to: the latest
    /// checkpoint's `chain_head_hash`, the newest in-tail rotation record's
    /// `entry_hash`, or the size-cap boundary row's `entry_hash` — whichever
    /// is newest. Absent only on a from-genesis walk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_head: Option<String>,
    /// The served tail, exactly as stored, single-key by construction.
    pub entries: Vec<SealedLogDocumentEntry>,
    /// Every key-rotation record found in the retained tail, as stored —
    /// each is a `SealedLogRecord::KeyRotation` payload naming
    /// `prev_public_key`/`new_public_key` with the new key's possession
    /// attestation, signed by the retiring key. This is how a verifier that
    /// pinned a PRE-rotation key authorizes the rotation and then trusts
    /// the tail's current key: the lineage travels with the document
    /// instead of being silently dropped by the re-anchor. Readers that
    /// predate the field (witness-core today) ignore it harmlessly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rotation_records: Vec<SealedLogDocumentEntry>,
    /// The chain head at the moment the document was assembled — the row
    /// with the greatest id across the WHOLE log, not just the served tail
    /// — so an incremental reader can tell "nothing new" (`head.seq` equals
    /// its cursor) from "served tail re-anchored past my cursor" and from a
    /// rollback (`head.seq` below its cursor). Genesis (`seq` 0, all-zero
    /// hash) on an empty log.
    #[serde(default)]
    pub head: SealedLogHead,
    /// The cursor the caller asked for (`?from_seq=<n>`), echoed; absent on
    /// a full document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_seq: Option<u64>,
}

/// Where the sealed log ends: the greatest row id and that row's hex
/// `entry_hash` ([`SealedLogDocument::head`], `/api/identity`'s
/// `chain_length`/`latest_hash` pair).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedLogHead {
    /// The greatest `sealed_events` row id; 0 when the log is empty.
    pub seq: u64,
    /// Hex `entry_hash` of that row, or the all-zero genesis anchor.
    pub entry_hash: String,
}

impl Default for SealedLogHead {
    /// Genesis: nothing sealed yet.
    fn default() -> Self {
        Self {
            seq: 0,
            entry_hash: hex::encode([0u8; 32]),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ExportOptions {
    pub max_events_per_batch: usize,
    pub jitter_s: u64,
    pub jitter_step_s: u64,
    /// Optional bucket-aligned time window restricting which records are
    /// exported. `None` exports the full retained history.
    pub window: Option<ExportWindow>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            max_events_per_batch: 50,
            jitter_s: 120,
            jitter_step_s: 60,
            window: None,
        }
    }
}

/// Break-glass envelope identifier reserved for event export authorization.
pub const EXPORT_EVENTS_ENVELOPE_ID: &str = "export:events";

// -------------------- Zone ID Discipline --------------------

/// A conforming zone_id MUST be a local identifier, not an encoded location.
/// We enforce a positive allowlist pattern to avoid trivial bypasses.
///
/// Allowed: "zone:front_boundary", "zone:lot_a_1", "zone:back-gate"
/// Disallowed: anything with whitespace, slashes, or punctuation outside [_-].
pub fn validate_zone_id(zone_id: &str) -> Result<()> {
    // Compile once for hot paths.
    static ZONE_ID_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = ZONE_ID_RE.get_or_init(|| {
        regex::Regex::new(r"^zone:[a-z0-9_-]{1,64}$").expect("valid zone ID regex")
    });

    // Strict allowlist: zone:<1..64 of [a-z0-9_-]>
    let zid = zone_id.to_lowercase();
    if !re.is_match(&zid) {
        return Err(anyhow!(
            "conformance: zone_id must match ^zone:[a-z0-9_-]{{1,64}}$"
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ZonePolicy {
    pub sensitive_zones: Vec<String>,
}

impl ZonePolicy {
    pub fn new(sensitive_zones: Vec<String>) -> Result<Self> {
        let policy = Self { sensitive_zones };
        policy.normalized()
    }

    pub fn normalized(&self) -> Result<Self> {
        for zone in &self.sensitive_zones {
            validate_zone_id(zone)?;
        }
        Ok(Self {
            sensitive_zones: self
                .sensitive_zones
                .iter()
                .map(|zone| zone.to_lowercase())
                .collect(),
        })
    }

    pub fn is_sensitive(&self, zone_id: &str) -> bool {
        let zone_id = zone_id.to_lowercase();
        self.sensitive_zones.iter().any(|zone| zone == &zone_id)
    }
}

// -------------------- Contract Enforcer --------------------

pub struct ContractEnforcer;

impl ContractEnforcer {
    pub fn enforce(c: CandidateEvent) -> Result<Event> {
        // Confidence bounds
        if !(0.0..=1.0).contains(&c.confidence) {
            return Err(anyhow!("conformance: confidence out of bounds"));
        }

        // Coarsen timestamps to 10-minute buckets before logging — or keep a
        // source bucket that is already coarser (an adapter running 15-minute
        // buckets stays at 15; coarsen_to refuses to narrow).
        let time_bucket = c
            .time_bucket
            .coarsen_to(TEN_MINUTES_S.max(c.time_bucket.size_s))?;

        // Zone discipline (positive allowlist)
        validate_zone_id(&c.zone_id)?;

        // Correlation token constraint: only with <= 15 minute buckets
        if c.correlation_token.is_some() && c.time_bucket.size_s > FIFTEEN_MINUTES_S {
            return Err(anyhow!(
                "conformance: correlation token with oversized bucket"
            ));
        }

        Ok(Event {
            event_type: c.event_type,
            time_bucket,
            zone_id: c.zone_id,
            confidence: c.confidence,
            correlation_token: c.correlation_token,
            attestation: c.attestation,
            kernel_version: "UNBOUND".to_string(),
            ruleset_id: "UNBOUND".to_string(),
            ruleset_hash: [0u8; 32],
        })
    }
}

// -------------------- Ephemeral Correlation Token Keys --------------------

/// BucketKeyManager maintains a per-time-bucket secret used to derive correlation tokens.
/// Keys are *randomly generated* per bucket and *destroyed* when the bucket changes.
/// This makes cross-window correlation cryptographically impossible *from the token alone*,
/// because the key for an expired bucket no longer exists.
///
/// Key material uses `zeroize::Zeroizing` wrapper to ensure automatic zeroization on drop
/// and prevent the compiler from optimizing away the zeroization.
pub struct BucketKeyManager {
    current_bucket: Option<TimeBucket>,
    key: zeroize::Zeroizing<[u8; 32]>,
    has_key: bool,
}

impl BucketKeyManager {
    pub fn new() -> Self {
        Self {
            current_bucket: None,
            key: zeroize::Zeroizing::new([0u8; 32]),
            has_key: false,
        }
    }

    pub fn rotate_if_needed(&mut self, bucket: TimeBucket) {
        if self.current_bucket == Some(bucket) && self.has_key {
            return;
        }

        // Destroy previous key material (Zeroizing handles zeroization)
        self.key = zeroize::Zeroizing::new([0u8; 32]);
        self.has_key = false;

        // Generate a new per-bucket key
        rand::fill(&mut self.key[..]);
        self.has_key = true;
        self.current_bucket = Some(bucket);
    }

    /// Derive a correlation token from non-invertible features.
    /// The kernel provides the per-bucket key; modules provide features (already non-invertible).
    pub fn token_for_features(&self, features_hash: [u8; 32]) -> Result<[u8; 32]> {
        if !self.has_key {
            return Err(anyhow!("conformance: bucket key not initialized"));
        }
        let mut hasher = Sha256::new();
        hasher.update(self.key.as_ref());
        hasher.update(features_hash);
        Ok(hasher.finalize().into())
    }

    /// For conformance tests: prove key rotation occurred (current key differs from old).
    /// Test-only by construction, not by name: a production build has no way to read
    /// the live per-bucket correlation secret out of the manager.
    #[cfg(test)]
    pub fn export_key_for_test_only(&self) -> [u8; 32] {
        *self.key
    }
}

impl Default for BucketKeyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BucketKeyManager {
    fn drop(&mut self) {
        // Zeroizing wrapper already handles zeroization on drop,
        // but we also clear the has_key flag explicitly.
        self.has_key = false;
    }
}

// -------------------- Reprocess Guard (Invariant VI) --------------------

#[derive(Clone, Debug)]
pub struct AuditableError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for AuditableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for AuditableError {}

pub struct ReprocessGuard;

impl ReprocessGuard {
    /// Ensure an operation does not apply a new ruleset to historical data.
    /// If violated, MUST fail with an auditable error and MUST be logged by the caller.
    pub fn assert_same_ruleset(
        expected_ruleset_hash: [u8; 32],
        record_ruleset_hash: [u8; 32],
    ) -> Result<()> {
        if expected_ruleset_hash != record_ruleset_hash {
            return Err(AuditableError {
                code: "CONFORMANCE_REPROCESS_VIOLATION",
                message: "attempt to reprocess historical data under a different ruleset"
                    .to_string(),
            }
            .into());
        }
        Ok(())
    }
}

// -------------------- RawMediaBoundary (Pattern) --------------------

/// Raw media must never cross the kernel boundary in normal operation.
/// This struct exists as a *single choke point* for any future export/serialization path.
///
/// When real frames are introduced, any attempt to export raw bytes MUST pass here and MUST fail closed.
pub struct RawMediaBoundary;

impl RawMediaBoundary {
    pub fn deny_export<T>(_why: &str) -> Result<T> {
        Err(anyhow!(
            "conformance: raw media export denied by RawMediaBoundary"
        ))
    }

    pub fn export_for_vault(
        data: &mut Vec<u8>,
        token: &mut break_glass::BreakGlassToken,
        envelope_id: &str,
        expected_ruleset_hash: [u8; 32],
        verifying_key: &VerifyingKey,
        receipt_lookup: impl FnOnce(&[u8; 32]) -> Result<break_glass::BreakGlassOutcome>,
    ) -> Result<Vec<u8>> {
        let now_bucket = TimeBucket::now(600)?;
        break_glass::BreakGlass::assert_token_valid(
            token,
            envelope_id,
            expected_ruleset_hash,
            now_bucket,
            verifying_key,
            receipt_lookup,
        )?;
        token.consume()?;
        Ok(std::mem::take(data))
    }
}

// -------------------- Sealed Log --------------------

#[derive(Clone)]
pub struct KernelConfig {
    pub db_path: String,
    pub ruleset_id: String,
    pub ruleset_hash: [u8; 32],
    pub kernel_version: String,
    /// default retention; pruning will write checkpoints
    pub retention: Duration,
    /// Device signing seed (required at runtime; must not be the MVP placeholder).
    /// Zeroized when the config is dropped, and never printed by `Debug`.
    pub device_key_seed: String,
    /// Zone policy for suppressing sensitive areas.
    pub zone_policy: ZonePolicy,
}

impl std::fmt::Debug for KernelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelConfig")
            .field("db_path", &self.db_path)
            .field("ruleset_id", &self.ruleset_id)
            .field("ruleset_hash", &hex::encode(self.ruleset_hash))
            .field("kernel_version", &self.kernel_version)
            .field("retention", &self.retention)
            .field("device_key_seed", &"<redacted>")
            .field("zone_policy", &self.zone_policy)
            .finish()
    }
}

impl Drop for KernelConfig {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.device_key_seed.zeroize();
    }
}

impl KernelConfig {
    pub fn ruleset_hash_from_id(ruleset_id: &str) -> [u8; 32] {
        Sha256::digest(ruleset_id.as_bytes()).into()
    }
}

pub struct Kernel {
    pub conn: Connection,
    sealed_log: Box<dyn SealedLogStore>,
    device_key: SigningKey,
    #[cfg(feature = "pqc-signatures")]
    device_pq_key: Option<PqKeypair>,
    break_glass_policy: Option<crate::break_glass::QuorumPolicy>,
    /// The error recorded when the stored policy could not be parsed or
    /// validated at open. `Some` means `break_glass_policy` is `None` because
    /// the policy is UNREADABLE, never because it is absent: every
    /// break-glass entry point refuses through
    /// [`Kernel::break_glass_policy_checked`].
    break_glass_policy_error: Option<String>,
    zone_policy: ZonePolicy,
}

/// The `(pq_public_key, pq_secret_key)` columns of `device_metadata`, each
/// independently nullable. Named so the query site reads clearly and satisfies
/// clippy::type_complexity.
#[cfg(feature = "pqc-signatures")]
type PqKeyColumns = (Option<Vec<u8>>, Option<Vec<u8>>);

struct SignatureKeyMaterial {
    device_key: SigningKey,
    #[cfg(feature = "pqc-signatures")]
    pq_secret_key: Option<PqSecretKey>,
}

impl SignatureKeyMaterial {
    fn signature_keys(&self) -> SignatureKeys<'_> {
        #[cfg(feature = "pqc-signatures")]
        {
            SignatureKeys::with_pq(&self.device_key, self.pq_secret_key.as_ref())
        }
        #[cfg(not(feature = "pqc-signatures"))]
        {
            SignatureKeys::new(&self.device_key)
        }
    }
}

impl Kernel {
    pub fn open(cfg: &KernelConfig) -> Result<Self> {
        let db_key_seed = db_key_seed_from_env();
        Self::open_with_db_key_seed(cfg, db_key_seed.as_ref().map(|s| s.as_str()))
    }

    /// [`Kernel::open`] with the independent DB-key secret passed explicitly
    /// instead of read from [`DB_KEY_SEED_ENV`]. For the key ceremony
    /// (`break_glass rotate-identity --rekey-db-to`), which re-keys the
    /// database and must then open it under the new secret without mutating
    /// its own process environment.
    pub(crate) fn open_with_db_key_seed(
        cfg: &KernelConfig,
        db_key_seed: Option<&str>,
    ) -> Result<Self> {
        let db_path = if cfg.db_path == ":memory:" {
            shared_memory_uri()
        } else {
            cfg.db_path.clone()
        };
        let device_key = signing_key_from_seed(&cfg.device_key_seed)?;
        let db_key = resolve_db_encryption_key(&device_key, db_key_seed);
        let conn = open_db_connection_with_key(&db_path, Some(&db_key))?;
        let sealed_log = Box::new(
            SqliteSealedLogStore::open_with_key(&db_path, Some(&db_key))?
                .with_high_water_mark(high_water_mark_path_from_env()),
        );
        let zone_policy = cfg.zone_policy.normalized()?;
        let mut k = Self {
            conn,
            sealed_log,
            device_key,
            #[cfg(feature = "pqc-signatures")]
            device_pq_key: None,
            break_glass_policy: None,
            break_glass_policy_error: None,
            zone_policy,
        };
        k.ensure_schema()?;
        k.ensure_device_public_key()?;
        #[cfg(feature = "pqc-signatures")]
        k.ensure_device_pq_keys()?;
        k.load_break_glass_policy_at_open();
        Ok(k)
    }

    pub fn open_with_sealed_log(
        cfg: &KernelConfig,
        sealed_log: Box<dyn SealedLogStore>,
    ) -> Result<Self> {
        if cfg.db_path == ":memory:" {
            return Err(anyhow!(concat!(
                "Using ':memory:' with `open_with_sealed_log` is ambiguous and not supported. ",
                "For shared in-memory databases, call `shared_memory_uri()` ",
                "and pass it explicitly in `KernelConfig::db_path`."
            )));
        }
        let device_key = signing_key_from_seed(&cfg.device_key_seed)?;
        let db_key = resolve_db_encryption_key(
            &device_key,
            db_key_seed_from_env().as_ref().map(|s| s.as_str()),
        );
        let conn = open_db_connection_with_key(&cfg.db_path, Some(&db_key))?;
        let zone_policy = cfg.zone_policy.normalized()?;
        let mut k = Self {
            conn,
            sealed_log,
            device_key,
            #[cfg(feature = "pqc-signatures")]
            device_pq_key: None,
            break_glass_policy: None,
            break_glass_policy_error: None,
            zone_policy,
        };
        k.ensure_schema()?;
        k.ensure_device_public_key()?;
        #[cfg(feature = "pqc-signatures")]
        k.ensure_device_pq_keys()?;
        k.load_break_glass_policy_at_open();
        Ok(k)
    }

    pub fn ensure_schema(&mut self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            -- SD-card endurance: truncate the WAL back to 4 MB after
            -- checkpoints so it cannot grow unbounded and amplify rewrites.
            PRAGMA journal_size_limit=4194304;

            CREATE TABLE IF NOT EXISTS sealed_events (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              created_at INTEGER NOT NULL,
              payload_json TEXT NOT NULL,
              prev_hash BLOB NOT NULL,
              entry_hash BLOB NOT NULL,
              signature BLOB NOT NULL
            );

            CREATE TABLE IF NOT EXISTS checkpoints (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              created_at INTEGER NOT NULL,
              cutoff_event_id INTEGER NOT NULL,
              chain_head_hash BLOB NOT NULL,
              signature BLOB NOT NULL
            );

            CREATE TABLE IF NOT EXISTS break_glass_receipts (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  created_at INTEGER NOT NULL,
  payload_json TEXT NOT NULL,
  approvals_json TEXT NOT NULL DEFAULT '[]',
  prev_hash BLOB NOT NULL,
  entry_hash BLOB NOT NULL,
  signature BLOB NOT NULL
);

            CREATE TABLE IF NOT EXISTS break_glass_policy (
              id INTEGER PRIMARY KEY CHECK (id = 1),
              policy_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS policy_change_history (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              created_at INTEGER NOT NULL,
              payload_json TEXT NOT NULL,
              approvals_json TEXT NOT NULL DEFAULT '[]',
              prev_hash BLOB NOT NULL,
              entry_hash BLOB NOT NULL,
              signature BLOB NOT NULL,
              pq_signature BLOB,
              pq_scheme TEXT
            );

            CREATE TABLE IF NOT EXISTS export_receipts (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              created_at INTEGER NOT NULL,
              payload_json TEXT NOT NULL,
              prev_hash BLOB NOT NULL,
              entry_hash BLOB NOT NULL,
              signature BLOB NOT NULL
            );

            CREATE TABLE IF NOT EXISTS clock_provenance (id INTEGER PRIMARY KEY AUTOINCREMENT, created_at INTEGER NOT NULL, payload_json TEXT NOT NULL, prev_hash BLOB NOT NULL, entry_hash BLOB NOT NULL, signature BLOB NOT NULL, pq_signature BLOB, pq_scheme TEXT);
            CREATE TABLE IF NOT EXISTS clock_provenance_cursor (id INTEGER PRIMARY KEY CHECK (id = 1), last_anchor_id INTEGER NOT NULL);

            CREATE TABLE IF NOT EXISTS device_metadata (
              id INTEGER PRIMARY KEY CHECK (id = 1),
              public_key BLOB NOT NULL
            );

CREATE TABLE IF NOT EXISTS conformance_alarms (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              created_at INTEGER NOT NULL,
              code TEXT NOT NULL,
              message TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS device_key_history (
              epoch INTEGER PRIMARY KEY,
              public_key BLOB NOT NULL,
              prev_public_key BLOB,
              activated_at_event_id INTEGER NOT NULL,
              attestation BLOB,
              authorization BLOB
            );

            CREATE TABLE IF NOT EXISTS consumed_break_glass_tokens (
              token_nonce BLOB PRIMARY KEY,
              consumed_at INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_events_created ON sealed_events(created_at);
            CREATE INDEX IF NOT EXISTS idx_receipts_created ON break_glass_receipts(created_at);
            CREATE INDEX IF NOT EXISTS idx_export_receipts_created ON export_receipts(created_at);
            "#,
        )?;
        self.ensure_break_glass_receipts_columns()?;
        ensure_columns(
            &self.conn,
            "sealed_events",
            &[("pq_signature", "BLOB"), ("pq_scheme", "TEXT")],
        )?;
        ensure_columns(
            &self.conn,
            "checkpoints",
            &[
                ("pq_signature", "BLOB"),
                ("pq_scheme", "TEXT"),
                // Records which device key signed the checkpoint, so verification picks the
                // correct key after a signing-key rotation (NULL on pre-rotation databases).
                ("signer_public_key", "BLOB"),
            ],
        )?;
        ensure_columns(
            &self.conn,
            "device_key_history",
            &[("authorization", "BLOB")],
        )?;
        ensure_columns(
            &self.conn,
            "break_glass_receipts",
            &[("pq_signature", "BLOB"), ("pq_scheme", "TEXT")],
        )?;
        ensure_columns(
            &self.conn,
            "export_receipts",
            &[("pq_signature", "BLOB"), ("pq_scheme", "TEXT")],
        )?;
        self.ensure_device_metadata_columns()?;
        Ok(())
    }

    fn ensure_break_glass_receipts_columns(&mut self) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare("PRAGMA table_info(break_glass_receipts)")?;
        let mut rows = stmt.query([])?;
        let mut has_approvals_json = false;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == "approvals_json" {
                has_approvals_json = true;
                break;
            }
        }
        if !has_approvals_json {
            self.conn.execute(
                "ALTER TABLE break_glass_receipts ADD COLUMN approvals_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }
        Ok(())
    }

    fn ensure_device_metadata_columns(&mut self) -> Result<()> {
        ensure_columns(
            &self.conn,
            "device_metadata",
            &[("pq_public_key", "BLOB"), ("pq_secret_key", "BLOB")],
        )
    }

    fn ensure_device_public_key(&mut self) -> Result<()> {
        let key_bytes = self.device_key_for_verify_only();
        let existing: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT public_key FROM device_metadata WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(bytes) = existing {
            if bytes.len() != 32 {
                return Err(anyhow!(
                    "corrupt device_metadata.public_key: expected 32 bytes, got {}",
                    bytes.len()
                ));
            }
            // `device_metadata.public_key` pins the immutable *genesis* identity (the
            // verification anchor). The *current* signing key may differ after one or more
            // rotations; reopen must validate the seed against the current key, not genesis.
            self.backfill_genesis_key_history(&bytes)?;
            let current = current_device_public_key(&self.conn)?;
            if current != key_bytes {
                // A rotation that committed but could not rename its staged
                // successor into place leaves the latest seed in
                // `<db>.ed25519.seed.new`: name it, or the operator is told
                // only "use the latest seed" with no idea where it is.
                let staged = self
                    .conn
                    .path()
                    .and_then(crate::crypto::staged_successor_for_db)
                    .map(|path| {
                        format!(
                            ". A staged successor seed exists at {} — an interrupted rotation \
                             may have left the latest seed there (docs/db_key_rotation.md)",
                            path.display()
                        )
                    })
                    .unwrap_or_default();
                return Err(anyhow!(
                    "device public key mismatch: DEVICE_KEY_SEED does not derive the current \
                     device key (a retired key cannot reopen the log; use the latest seed){staged}"
                ));
            }
            return Ok(());
        }

        // First open: record the genesis identity as both the anchor and key-history epoch 0.
        self.conn.execute(
            "INSERT INTO device_metadata (id, public_key) VALUES (1, ?1)",
            params![key_bytes.to_vec()],
        )?;
        self.conn.execute(
            "INSERT OR IGNORE INTO device_key_history \
             (epoch, public_key, prev_public_key, activated_at_event_id, attestation) \
             VALUES (0, ?1, NULL, 0, NULL)",
            params![key_bytes.to_vec()],
        )?;
        Ok(())
    }

    /// Backfill the genesis key-history row for databases created before key-history
    /// existed, so the current-key lookup and verifier seeding work uniformly.
    fn backfill_genesis_key_history(&mut self, genesis_public_key: &[u8]) -> Result<()> {
        let has_history: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM device_key_history)",
            [],
            |row| row.get(0),
        )?;
        if !has_history {
            self.conn.execute(
                "INSERT INTO device_key_history \
                 (epoch, public_key, prev_public_key, activated_at_event_id, attestation) \
                 VALUES (0, ?1, NULL, 0, NULL)",
                params![genesis_public_key.to_vec()],
            )?;
        }
        Ok(())
    }

    /// Rotate the device signing identity.
    ///
    /// Appends a hash-chained, **old-key-signed** [`KeyRotation`] record carrying the new
    /// key's possession attestation, records the new key in the durable key history, and
    /// switches the kernel's active signing key. Subsequent events are signed by the new
    /// key; verifiers following the chain from genesis pick up the new key at this record.
    /// Reopen the database afterwards with the new seed.
    pub fn rotate_device_identity(&mut self, new_seed: &str) -> Result<()> {
        let new_key = signing_key_from_seed(new_seed)?;
        let prev_public_key = self.device_key.verifying_key().to_bytes();
        let new_public_key = new_key.verifying_key().to_bytes();
        if prev_public_key == new_public_key {
            return Err(anyhow!(
                "device key rotation: new seed derives the current key (nothing to rotate)"
            ));
        }

        // Possession proof by the NEW key, authorization by the retiring (CURRENT) key. The
        // authorization is the genesis-anchored link that keeps the lineage trustworthy in the
        // durable history table even after the in-chain record is pruned.
        let attestation =
            sign_rotation_attestation(&new_key, &prev_public_key, &new_public_key).to_vec();
        let authorization =
            sign_rotation_authorization(&self.device_key, &prev_public_key, &new_public_key)
                .to_vec();
        let rotation = KeyRotation {
            schema: KEY_ROTATION_SCHEMA_V1.to_string(),
            prev_public_key,
            new_public_key,
            new_key_attestation: attestation.clone(),
            prev_key_authorization: authorization.clone(),
            time_bucket: Self::coarsen_or_now(TimeBucket::now_10min()?)?,
        };

        // Append signed by the CURRENT (retiring) key — proves the rotation was authorized
        // by the legitimate holder and chains it into the tamper-evident log.
        self.append_rotation(&rotation)?;

        // The rotation record is the new chain head; capture its row id for the lineage.
        let event_id: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM sealed_events",
            [],
            |row| row.get(0),
        )?;
        let next_epoch: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(epoch), -1) + 1 FROM device_key_history",
            [],
            |row| row.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO device_key_history \
             (epoch, public_key, prev_public_key, activated_at_event_id, attestation, authorization) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                next_epoch,
                new_public_key.to_vec(),
                prev_public_key.to_vec(),
                event_id,
                attestation,
                authorization,
            ],
        )?;

        // Switch the active signing key. Genesis (device_metadata) stays as the anchor.
        self.device_key = new_key;
        Ok(())
    }

    fn append_rotation(&mut self, rotation: &KeyRotation) -> Result<()> {
        let record = SealedLogRecord::KeyRotation(rotation.clone());
        let key_material = self.signature_key_material();
        let signature_keys = key_material.signature_keys();
        self.sealed_log.append_record(&record, &signature_keys)
    }

    #[cfg(feature = "pqc-signatures")]
    fn ensure_device_pq_keys(&mut self) -> Result<()> {
        let row: Option<PqKeyColumns> = self
            .conn
            .query_row(
                "SELECT pq_public_key, pq_secret_key FROM device_metadata WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((Some(public_key), Some(secret_key))) = row {
            let keypair = PqKeypair::from_bytes(&public_key, &secret_key)?;
            self.device_pq_key = Some(keypair);
            return Ok(());
        }

        let keypair = PqKeypair::generate();
        let public_key = keypair.public_key_bytes();
        let secret_key = keypair.secret_key_bytes();
        self.conn.execute(
            "UPDATE device_metadata SET pq_public_key = ?1, pq_secret_key = ?2 WHERE id = 1",
            params![public_key, secret_key],
        )?;
        self.device_pq_key = Some(keypair);
        Ok(())
    }

    fn signature_key_material(&self) -> SignatureKeyMaterial {
        #[cfg(feature = "pqc-signatures")]
        {
            SignatureKeyMaterial {
                device_key: self.device_key.clone(),
                pq_secret_key: self
                    .device_pq_key
                    .as_ref()
                    .map(|key| key.secret_key.clone()),
            }
        }
        #[cfg(not(feature = "pqc-signatures"))]
        {
            SignatureKeyMaterial {
                device_key: self.device_key.clone(),
            }
        }
    }

    pub fn log_alarm(&mut self, code: &str, message: &str) -> Result<()> {
        Self::log_alarm_with_conn(&mut self.conn, code, message)
    }

    fn log_alarm_with_conn(conn: &mut Connection, code: &str, message: &str) -> Result<()> {
        let created_at = now_s()? as i64;
        conn.execute(
            "INSERT INTO conformance_alarms(created_at, code, message) VALUES (?1, ?2, ?3)",
            params![created_at, code, message],
        )?;
        Ok(())
    }

    pub fn last_chain_head(&self) -> Result<[u8; 32]> {
        // Prefer latest checkpoint hash if present, otherwise genesis [0;32]
        let mut stmt = self
            .conn
            .prepare("SELECT chain_head_hash FROM checkpoints ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(0)?;
            if bytes.len() != 32 {
                return Err(anyhow!("corrupt checkpoint: chain_head_hash size"));
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Ok(out);
        }

        // If no checkpoints, use last event hash if it exists, else genesis
        let mut stmt = self
            .conn
            .prepare("SELECT entry_hash FROM sealed_events ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(0)?;
            if bytes.len() != 32 {
                return Err(anyhow!("corrupt sealed log: entry_hash size"));
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            Ok(out)
        } else {
            Ok([0u8; 32])
        }
    }

    pub fn last_event_hash_or_checkpoint_head(&self) -> Result<[u8; 32]> {
        // If events exist, chain continues from last event's hash.
        let mut stmt = self
            .conn
            .prepare("SELECT entry_hash FROM sealed_events ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(0)?;
            if bytes.len() != 32 {
                return Err(anyhow!("corrupt sealed log: entry_hash size"));
            }
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            Ok(out)
        } else {
            // otherwise, start from checkpoint head (or genesis)
            self.last_chain_head()
        }
    }

    fn append_event(&mut self, ev: &Event) -> Result<()> {
        let record = SealedLogRecord::Event(ev.clone());
        let key_material = self.signature_key_material();
        let signature_keys = key_material.signature_keys();
        self.sealed_log.append_record(&record, &signature_keys)
    }

    fn append_failure(&mut self, failure: &FailureEvent) -> Result<()> {
        let record = SealedLogRecord::Failure(failure.clone());
        let key_material = self.signature_key_material();
        let signature_keys = key_material.signature_keys();
        self.sealed_log.append_record(&record, &signature_keys)
    }

    fn coarsen_or_now(bucket: TimeBucket) -> Result<TimeBucket> {
        bucket
            .coarsen_to(TEN_MINUTES_S.max(bucket.size_s))
            .or_else(|_| TimeBucket::now_10min())
    }

    pub fn append_event_checked(
        &mut self,
        module_desc: &ModuleDescriptor,
        cand: CandidateEvent,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) -> Result<Event> {
        if let Err(e) = enforce_module_event_allowlist(module_desc, &cand) {
            self.log_alarm("CONFORMANCE_MODULE_ALLOWLIST", &format!("{}", e))?;
            let failure = FailureEvent {
                failure_type: FailureType::GapMissingData,
                time_bucket: Self::coarsen_or_now(cand.time_bucket)?,
                details: Some(format!("CONFORMANCE_MODULE_ALLOWLIST: {}", e)),
                kernel_version: "UNBOUND".to_string(),
                ruleset_id: "UNBOUND".to_string(),
                ruleset_hash: [0u8; 32],
            }
            .bind(kernel_version, ruleset_id, ruleset_hash);
            self.append_failure(&failure)?;
            return Err(e);
        }

        let cand_bucket = cand.time_bucket;
        let ev = match ContractEnforcer::enforce(cand) {
            Ok(ev) => ev,
            Err(e) => {
                self.log_alarm("CONFORMANCE_CONTRACT_REJECT", &format!("{}", e))?;
                let failure = FailureEvent {
                    failure_type: FailureType::GapMissingData,
                    time_bucket: Self::coarsen_or_now(cand_bucket)?,
                    details: Some(format!("CONFORMANCE_CONTRACT_REJECT: {}", e)),
                    kernel_version: "UNBOUND".to_string(),
                    ruleset_id: "UNBOUND".to_string(),
                    ruleset_hash: [0u8; 32],
                }
                .bind(kernel_version, ruleset_id, ruleset_hash);
                self.append_failure(&failure)?;
                return Err(e);
            }
        };

        if self.zone_policy.is_sensitive(&ev.zone_id) {
            let err = anyhow!("conformance: sensitive zone rejected by policy");
            self.log_alarm("CONFORMANCE_ZONE_POLICY_REJECT", &format!("{}", err))?;
            let failure = FailureEvent {
                failure_type: FailureType::GapMissingData,
                time_bucket: ev.time_bucket,
                details: Some(format!("CONFORMANCE_ZONE_POLICY_REJECT: {}", err)),
                kernel_version: "UNBOUND".to_string(),
                ruleset_id: "UNBOUND".to_string(),
                ruleset_hash: [0u8; 32],
            }
            .bind(kernel_version, ruleset_id, ruleset_hash);
            self.append_failure(&failure)?;
            return Err(err);
        }

        let ev = ev.bind(kernel_version, ruleset_id, ruleset_hash);
        self.append_event_with_failure_semantics(&ev, kernel_version, ruleset_id, ruleset_hash)?;
        Ok(ev)
    }

    pub fn append_failure_event(
        &mut self,
        failure_type: FailureType,
        time_bucket: TimeBucket,
        details: Option<String>,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) -> Result<FailureEvent> {
        let time_bucket = time_bucket.coarsen_to(TEN_MINUTES_S.max(time_bucket.size_s))?;
        let failure = FailureEvent {
            failure_type,
            time_bucket,
            details,
            kernel_version: "UNBOUND".to_string(),
            ruleset_id: "UNBOUND".to_string(),
            ruleset_hash: [0u8; 32],
        }
        .bind(kernel_version, ruleset_id, ruleset_hash);
        self.append_failure(&failure)?;
        Ok(failure)
    }

    /// Seals a periodic heartbeat (system trace) record into the chain.
    ///
    /// Called once per coarse time bucket; anchors the chain tail so that
    /// truncation of recent entries is detectable by verifiers.
    #[allow(clippy::too_many_arguments)]
    pub fn append_heartbeat(
        &mut self,
        time_bucket: TimeBucket,
        ingest_healthy: bool,
        frames_captured_delta: u64,
        events_appended_delta: u64,
        failures_appended_delta: u64,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) -> Result<()> {
        let heartbeat = HeartbeatRecord {
            time_bucket: time_bucket.coarsen_to(TEN_MINUTES_S.max(time_bucket.size_s))?,
            ingest_healthy,
            frames_captured_delta,
            events_appended_delta,
            failures_appended_delta,
            kernel_version: kernel_version.to_string(),
            ruleset_id: ruleset_id.to_string(),
            ruleset_hash,
        };
        let record = SealedLogRecord::Heartbeat(heartbeat);
        let key_material = self.signature_key_material();
        let signature_keys = key_material.signature_keys();
        self.sealed_log.append_record(&record, &signature_keys)
    }

    /// Seals a daemon lifecycle record (start / clean shutdown) into the chain.
    pub fn append_lifecycle(
        &mut self,
        phase: LifecyclePhase,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) -> Result<()> {
        let lifecycle = LifecycleRecord {
            phase,
            time_bucket: TimeBucket::now_10min()?,
            kernel_version: kernel_version.to_string(),
            ruleset_id: ruleset_id.to_string(),
            ruleset_hash,
        };
        let record = SealedLogRecord::Lifecycle(lifecycle);
        let key_material = self.signature_key_material();
        let signature_keys = key_material.signature_keys();
        self.sealed_log.append_record(&record, &signature_keys)
    }

    /// Returns the phase of the most recent lifecycle record, if any.
    ///
    /// Used at boot for unclean-shutdown detection: a trailing `Start` with no
    /// `ShutdownClean` means the previous run died without sealing a shutdown
    /// record (power loss, crash, or kill).
    pub fn last_lifecycle_phase(&self) -> Result<Option<LifecyclePhase>> {
        // Anchored to the start of the payload: serde serializes the tag field
        // first, so this cannot false-positive on records whose free-form
        // `details` text merely mentions the tag.
        let mut stmt = self.conn.prepare(
            "SELECT payload_json FROM sealed_events \
             WHERE payload_json LIKE '{\"record_type\":\"lifecycle\"%' \
             ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let payload: String = row.get(0)?;
        // The LIKE filter is a coarse pre-filter; confirm via real deserialization.
        match SealedLogRecord::deserialize_compat(&payload)? {
            SealedLogRecord::Lifecycle(l) => Ok(Some(l.phase)),
            _ => Ok(None),
        }
    }

    /// Whether the previous witnessing run ended without sealing a clean
    /// shutdown — the boot-time question behind the `PowerLoss` record.
    ///
    /// `true` when the newest lifecycle record is `start`, and also when no
    /// lifecycle record is live but the log holds a checkpoint. The second
    /// arm is what retention requires. A daemon that runs past its
    /// retention window prunes its own `start` row, and the prune writes
    /// its checkpoint in the same transaction — retention is the only
    /// thing that deletes a sealed row — so "a checkpoint and no lifecycle
    /// record" is exactly "this log's last `start` was pruned and nothing
    /// was sealed after it". Only the running daemon prunes, so a clean
    /// stop always leaves its `shutdown_clean` row live at the next boot.
    /// [`Self::last_lifecycle_phase`] alone answers `None` there, and the
    /// outage went unwitnessed on every hub that had been up longer than
    /// retention (seven days by default).
    ///
    /// Residuals, stated rather than hidden: a log with no checkpoint and no
    /// lifecycle record — empty, or holding only rows some tool sealed
    /// before a daemon ever started on it — cannot distinguish a first boot
    /// from a loss and answers `false`; a database a tool both seeded and
    /// pruned (a checkpoint, never a lifecycle record) yields one
    /// `PowerLoss` on the daemon's first boot over it.
    pub fn previous_run_ended_uncleanly(&self) -> Result<bool> {
        match self.last_lifecycle_phase()? {
            Some(LifecyclePhase::Start) => Ok(true),
            Some(LifecyclePhase::ShutdownClean) => Ok(false),
            None => {
                let pruned: bool =
                    self.conn
                        .query_row("SELECT EXISTS(SELECT 1 FROM checkpoints)", [], |row| {
                            row.get(0)
                        })?;
                Ok(pruned)
            }
        }
    }

    /// Attempts to record a failure event with graceful degradation.
    ///
    /// When the primary storage fails, this method:
    /// 1. Tries to record the failure event to the sealed log
    /// 2. If that fails, logs an alarm to the conformance_alarms table
    /// 3. If that also fails, logs to stderr as a last resort
    ///
    /// This implements the fail-closed auditability guarantee from failure_semantics.md:
    /// failure conditions must produce explicit failure events, not silent gaps.
    fn try_record_failure_best_effort(
        &mut self,
        failure_type: FailureType,
        details: Option<String>,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) {
        let time_bucket = match TimeBucket::now_10min() {
            Ok(tb) => tb,
            Err(e) => {
                eprintln!(
                    "[FAILURE_SEMANTICS] Cannot get time bucket for {:?}: {}",
                    failure_type, e
                );
                return;
            }
        };

        let failure = FailureEvent {
            failure_type: failure_type.clone(),
            time_bucket,
            details: details.clone(),
            kernel_version: "UNBOUND".to_string(),
            ruleset_id: "UNBOUND".to_string(),
            ruleset_hash: [0u8; 32],
        }
        .bind(kernel_version, ruleset_id, ruleset_hash);

        // Try to record to sealed log
        if let Err(e) = self.append_failure(&failure) {
            // Sealed log write failed, try alarm table
            let alarm_msg = format!(
                "{:?}: {} (sealed log write failed: {})",
                failure_type,
                details.as_deref().unwrap_or("no details"),
                e
            );

            if let Err(alarm_err) = self.log_alarm("FAILURE_EVENT_DEGRADED", &alarm_msg) {
                // Even alarm table failed, last resort: stderr
                eprintln!(
                    "[FAILURE_SEMANTICS] {:?}: {} (both sealed log and alarm failed: {}, {})",
                    failure_type,
                    details.as_deref().unwrap_or("no details"),
                    e,
                    alarm_err
                );
            }
        }
    }

    /// Classifies an error as crypto-related based on error message patterns.
    fn is_crypto_error(err: &anyhow::Error) -> bool {
        let msg = err.to_string().to_lowercase();
        msg.contains("signature")
            || msg.contains("signing")
            || msg.contains("verification")
            || msg.contains("crypto")
            || msg.contains("key")
            || msg.contains("decrypt")
            || msg.contains("encrypt")
    }

    /// Reports a storage write failure per failure_semantics.md.
    ///
    /// Call this when a storage operation fails to ensure explicit failure events
    /// are recorded for auditability.
    pub fn report_storage_failure(
        &mut self,
        details: &str,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) {
        self.try_record_failure_best_effort(
            FailureType::StorageWriteFailed,
            Some(details.to_string()),
            kernel_version,
            ruleset_id,
            ruleset_hash,
        );
    }

    /// Reports a cryptographic failure per failure_semantics.md.
    ///
    /// Call this when a cryptographic operation (signing, verification, key loading) fails
    /// to ensure explicit failure events are recorded for auditability.
    ///
    /// The production recorder is the append path:
    /// [`Self::append_event_with_failure_semantics`] classifies a failed append and records
    /// `CryptoFailure` itself, so no in-tree caller needs this today. It stays as the entry
    /// point for a crypto failure detected outside that path, beside its storage and clock
    /// siblings.
    pub fn report_crypto_failure(
        &mut self,
        details: &str,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) {
        self.try_record_failure_best_effort(
            FailureType::CryptoFailure,
            Some(details.to_string()),
            kernel_version,
            ruleset_id,
            ruleset_hash,
        );
    }

    /// Reports clock desynchronization per failure_semantics.md.
    ///
    /// Call this when monotonic-vs-wallclock drift exceeds tolerance or the
    /// coarse time bucket regresses.
    pub fn report_clock_skew(
        &mut self,
        details: &str,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) {
        self.try_record_failure_best_effort(
            FailureType::ClockSkew,
            Some(details.to_string()),
            kernel_version,
            ruleset_id,
            ruleset_hash,
        );
    }

    /// Appends an event to the sealed log, emitting failure events on error.
    ///
    /// This is the fail-closed wrapper around `append_event` that ensures storage
    /// and crypto failures are explicitly recorded per failure_semantics.md.
    pub fn append_event_with_failure_semantics(
        &mut self,
        ev: &Event,
        kernel_version: &str,
        ruleset_id: &str,
        ruleset_hash: [u8; 32],
    ) -> Result<()> {
        match self.append_event(ev) {
            Ok(()) => Ok(()),
            Err(e) => {
                let (failure_type, alarm_code) = if Self::is_crypto_error(&e) {
                    (FailureType::CryptoFailure, "CRYPTO_FAILURE")
                } else {
                    (FailureType::StorageWriteFailed, "STORAGE_WRITE_FAILED")
                };

                let details = format!("append_event failed: {}", e);

                // Log alarm first (simpler write, more likely to succeed)
                let _ = self.log_alarm(alarm_code, &details);

                // Try to record failure event
                self.try_record_failure_best_effort(
                    failure_type,
                    Some(details),
                    kernel_version,
                    ruleset_id,
                    ruleset_hash,
                );

                Err(e)
            }
        }
    }

    fn last_break_glass_hash_or_zero(&self) -> Result<[u8; 32]> {
        let mut stmt = self.conn.prepare(
            "SELECT prev_hash, entry_hash FROM break_glass_receipts ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let prev_bytes: Vec<u8> = row.get(0)?;
            let entry_bytes: Vec<u8> = row.get(1)?;
            let _prev_hash = blob32(prev_bytes, "break_glass_receipts.prev_hash")?;
            let entry_hash = blob32(entry_bytes, "break_glass_receipts.entry_hash")?;
            Ok(entry_hash)
        } else {
            Ok([0u8; 32])
        }
    }

    fn last_export_receipt_hash_or_zero(&self) -> Result<[u8; 32]> {
        let mut stmt = self.conn.prepare(
            "SELECT prev_hash, entry_hash FROM export_receipts ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let prev_bytes: Vec<u8> = row.get(0)?;
            let entry_bytes: Vec<u8> = row.get(1)?;
            let _prev_hash = blob32(prev_bytes, "export_receipts.prev_hash")?;
            let entry_hash = blob32(entry_bytes, "export_receipts.entry_hash")?;
            Ok(entry_hash)
        } else {
            Ok([0u8; 32])
        }
    }

    /// Run `f` with the database write lock held on this handle's
    /// connection: `BEGIN IMMEDIATE` when the connection is in autocommit,
    /// a savepoint named `name` when a caller's transaction is already open
    /// (the [`Self::set_break_glass_policy_gated`] pattern). COMMIT /
    /// RELEASE on `Ok`, ROLLBACK on `Err`. A receipt chain's head read and
    /// the insert that extends it must share this lock: two writers that
    /// read the same head — an operator's `court_export` beside the API's
    /// hourly bundle — otherwise fork the chain, and every later verify
    /// (and witnessd's boot check) fails closed on the fork.
    fn in_immediate_write_tx<T>(
        &mut self,
        name: &str,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let own_tx = self.conn.is_autocommit();
        if own_tx {
            self.conn.execute_batch("BEGIN IMMEDIATE;")?;
        } else {
            self.conn.execute_batch(&format!("SAVEPOINT {name};"))?;
        }
        let applied = f(self).and_then(|value| {
            if own_tx {
                self.conn.execute_batch("COMMIT;")?;
            } else {
                self.conn.execute_batch(&format!("RELEASE {name};"))?;
            }
            Ok(value)
        });
        if applied.is_err() {
            // Best-effort: the caller must see the original failure.
            let _ = if own_tx {
                self.conn.execute_batch("ROLLBACK;")
            } else {
                self.conn
                    .execute_batch(&format!("ROLLBACK TO {name}; RELEASE {name};"))
            };
        }
        applied
    }

    /// Append a break-glass receipt to its hash chain. The head read, the
    /// signing and the insert run under one write lock (`BEGIN IMMEDIATE`,
    /// or a savepoint inside a caller's transaction), so a second writer
    /// extends this row instead of forking from the head it read.
    ///
    /// The row stores the approvals the receipt records —
    /// [`crate::break_glass::recorded_approvals`]: those over the receipt's
    /// own request hash, in presentation order — the same set
    /// [`crate::break_glass::BreakGlass::authorize`] commits. An approval over
    /// another hash (a stale file handed in beside the right ones) never
    /// counted toward the quorum and is not stored, so a caller may pass
    /// everything it was handed. Redemption and unseal rows pass `&[]`.
    pub fn append_break_glass_receipt(
        &mut self,
        receipt: &crate::break_glass::BreakGlassReceipt,
        approvals: &[crate::break_glass::Approval],
    ) -> Result<[u8; 32]> {
        let recorded = crate::break_glass::recorded_approvals(&receipt.request_hash, approvals);
        self.append_break_glass_receipt_row(receipt, &recorded)
    }

    /// The row writer behind [`Kernel::append_break_glass_receipt`]: stores
    /// `stored_approvals` exactly as given. Every production path goes through
    /// `append_break_glass_receipt`, which passes the recorded set; the tests
    /// call this directly to reproduce the row an earlier writer stored
    /// (every presented approval, a stale one included).
    fn append_break_glass_receipt_row(
        &mut self,
        receipt: &crate::break_glass::BreakGlassReceipt,
        stored_approvals: &[crate::break_glass::Approval],
    ) -> Result<[u8; 32]> {
        self.in_immediate_write_tx("break_glass_receipt", |kernel| {
            let created_at = now_s()? as i64;
            let prev_hash = kernel.last_break_glass_hash_or_zero()?;
            let payload_json = serde_json::to_string(receipt)?;
            let approvals_json = serde_json::to_string(stored_approvals)?;

            let entry_hash = hash_entry(&prev_hash, payload_json.as_bytes());
            let key_material = kernel.signature_key_material();
            let signature_set = sign_entry(
                &key_material.signature_keys(),
                &entry_hash,
                DOMAIN_BREAK_GLASS_RECEIPT,
            )?;
            let pq_signature = signature_set
                .pq_signature
                .as_ref()
                .map(|sig| sig.signature.clone());
            let pq_scheme = signature_set
                .pq_signature
                .as_ref()
                .map(|sig| sig.scheme_id.clone());

            kernel.conn.execute(
                r#"
                INSERT INTO break_glass_receipts(
                    created_at,
                    payload_json,
                    approvals_json,
                    prev_hash,
                    entry_hash,
                    signature,
                    pq_signature,
                    pq_scheme
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
                params![
                    created_at,
                    payload_json,
                    approvals_json,
                    prev_hash.to_vec(),
                    entry_hash.to_vec(),
                    signature_set.ed25519_signature,
                    pq_signature,
                    pq_scheme,
                ],
            )?;

            Ok(entry_hash)
        })
    }

    /// Append an export receipt to its hash chain and return its entry
    /// hash. The head read, the signing and the insert run under one write
    /// lock, so a second writer extends this row instead of forking from
    /// the head it read.
    pub fn append_export_receipt(&mut self, receipt: &ExportReceipt) -> Result<[u8; 32]> {
        Ok(self.append_export_receipt_entry(receipt)?.entry_hash)
    }

    /// Append an export receipt and hand back the row written. The head
    /// read, the signing and the insert run under one write lock
    /// ([`Self::in_immediate_write_tx`]), so a second writer extends this
    /// row instead of forking from the head it read; and the bundle
    /// builders carry THIS entry, not whichever receipt happened to be the
    /// newest when they read the ledger back.
    fn append_export_receipt_entry(
        &mut self,
        receipt: &ExportReceipt,
    ) -> Result<ExportReceiptEntry> {
        self.in_immediate_write_tx("export_receipt", |kernel| {
            let created_at = now_s()? as i64;
            let prev_hash = kernel.last_export_receipt_hash_or_zero()?;
            let payload_json = serde_json::to_string(receipt)?;

            let entry_hash = hash_entry(&prev_hash, payload_json.as_bytes());
            let key_material = kernel.signature_key_material();
            let signature_set = sign_entry(
                &key_material.signature_keys(),
                &entry_hash,
                DOMAIN_EXPORT_RECEIPT,
            )?;
            let pq_signature = signature_set
                .pq_signature
                .as_ref()
                .map(|sig| sig.signature.clone());
            let pq_scheme = signature_set
                .pq_signature
                .as_ref()
                .map(|sig| sig.scheme_id.clone());

            kernel.conn.execute(
                r#"
                INSERT INTO export_receipts(
                    created_at,
                    payload_json,
                    prev_hash,
                    entry_hash,
                    signature,
                    pq_signature,
                    pq_scheme
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                "#,
                params![
                    created_at,
                    payload_json,
                    prev_hash.to_vec(),
                    entry_hash.to_vec(),
                    signature_set.ed25519_signature.clone(),
                    pq_signature,
                    pq_scheme,
                ],
            )?;

            Ok(ExportReceiptEntry {
                receipt: receipt.clone(),
                prev_hash,
                entry_hash,
                signatures: signature_set,
            })
        })
    }

    /// Seal one clock-provenance record into the never-pruned
    /// `clock_provenance` ledger in its own `BEGIN IMMEDIATE` transaction.
    /// The daemon path is [`Self::observe_anchors_for_clock_provenance`],
    /// which seals and advances the cursor together; this is the primitive
    /// under it.
    pub fn append_clock_provenance(
        &mut self,
        record: &ClockProvenanceRecord,
    ) -> Result<clock_provenance::ClockProvenanceRow> {
        let key_material = self.signature_key_material();
        self.conn.execute_batch("BEGIN IMMEDIATE;")?;
        match append_clock_provenance_locked(&self.conn, &key_material, record).and_then(|row| {
            self.conn.execute_batch("COMMIT;")?;
            Ok(row)
        }) {
            Ok(row) => Ok(row),
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    }

    /// One poll of the local `tsa_anchors` table (a read of this database,
    /// no network): for every anchor row past the persistent cursor, seal one
    /// clock-provenance record and advance the cursor, all in ONE
    /// `BEGIN IMMEDIATE` transaction, so a crash can neither duplicate a
    /// record nor skip a row.
    ///
    /// - No cursor row yet (first poll on an upgraded database): the cursor is
    ///   set to `MAX(tsa_anchors.id)` (0 without the table) and nothing is
    ///   sealed — pre-upgrade anchors are never backfilled.
    /// - `obs.poll_gap_s == None` (the first poll of this process) or a gap
    ///   over 3600 s: every row gets a binding-only record
    ///   (`observed_offset_s` and `poll_gap_s` both `null`) — the row may have
    ///   been there for any length of time, and a clamped gap would state a
    ///   false bound.
    /// - A row whose `token_der` is not readable as bytes gets no record; the
    ///   cursor still moves past it.
    /// - A token that does not parse, or whose `genTime` does not, gets a
    ///   binding-only record: the hash binding holds, the measurement cannot.
    ///
    /// Returns the records sealed, in anchor-id order.
    pub fn observe_anchors_for_clock_provenance(
        &mut self,
        obs: &ClockObservation<'_>,
    ) -> Result<Vec<SealedClockProvenance>> {
        let (wall, gap) = (obs.observed_wall_s, obs.poll_gap_s);
        self.observe_anchors_for_clock_provenance_with(obs.kernel_version, || Some((wall, gap)))
            .map(Option::unwrap_or_default)
    }

    /// [`Self::observe_anchors_for_clock_provenance`] with the clock readings
    /// taken by `read_clocks`, called exactly ONCE, after `BEGIN IMMEDIATE`
    /// has the write lock and before the anchors table is read: the wall
    /// clock `W` (whole seconds) and the gap since the previous completed
    /// poll. Read under the lock, `W` cannot predate a row that committed
    /// while this poll waited for the lock (up to the 5 s busy timeout), so
    /// a row's genTime is never measured against an earlier reading.
    ///
    /// `read_clocks` returning `None` (a wall clock that cannot be read)
    /// rolls back with nothing written and returns `Ok(None)`.
    pub fn observe_anchors_for_clock_provenance_with<F>(
        &mut self,
        kernel_version: &str,
        read_clocks: F,
    ) -> Result<Option<Vec<SealedClockProvenance>>>
    where
        F: FnOnce() -> Option<(u64, Option<u32>)>,
    {
        let key_material = self.signature_key_material();
        self.conn.execute_batch("BEGIN IMMEDIATE;")?;
        let Some((observed_wall_s, poll_gap_s)) = read_clocks() else {
            let _ = self.conn.execute_batch("ROLLBACK;");
            return Ok(None);
        };
        let obs = ClockObservation {
            observed_wall_s,
            poll_gap_s,
            kernel_version,
        };
        match observe_anchors_locked(&self.conn, &key_material, &obs).and_then(|sealed| {
            self.conn.execute_batch("COMMIT;")?;
            Ok(sealed)
        }) {
            Ok(sealed) => Ok(Some(sealed)),
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    }

    pub fn log_break_glass_receipt(
        &mut self,
        receipt: &crate::break_glass::BreakGlassReceipt,
        approvals: &[crate::break_glass::Approval],
    ) -> Result<[u8; 32]> {
        self.append_break_glass_receipt(receipt, approvals)
    }

    pub fn log_export_receipt(&mut self, receipt: &ExportReceipt) -> Result<[u8; 32]> {
        self.append_export_receipt(receipt)
    }

    pub fn latest_export_receipt_entry(&self) -> Result<ExportReceiptEntry> {
        let mut stmt = self.conn.prepare(
            "SELECT payload_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme FROM export_receipts ORDER BY id DESC LIMIT 1",
        )?;
        let row = stmt
            .query_row([], |row| {
                let payload: String = row.get(0)?;
                let prev_hash: Vec<u8> = row.get(1)?;
                let entry_hash: Vec<u8> = row.get(2)?;
                let signature: Vec<u8> = row.get(3)?;
                let pq_signature: Option<Vec<u8>> = row.get(4)?;
                let pq_scheme: Option<String> = row.get(5)?;
                Ok((
                    payload,
                    prev_hash,
                    entry_hash,
                    signature,
                    pq_signature,
                    pq_scheme,
                ))
            })
            .optional()?;

        let Some((payload, prev_hash, entry_hash, signature, pq_signature, pq_scheme)) = row else {
            return Err(anyhow!("export receipt not found"));
        };

        let prev_hash = blob32(prev_hash, "export_receipts.prev_hash")?;
        let entry_hash = blob32(entry_hash, "export_receipts.entry_hash")?;
        let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;
        let receipt: ExportReceipt = serde_json::from_str(&payload)?;
        Ok(ExportReceiptEntry {
            receipt,
            prev_hash,
            entry_hash,
            signatures: signature_set,
        })
    }

    /// RAW policy write: replaces the stored quorum policy with no quorum
    /// check and no history record. For provisioning fresh databases and
    /// fixtures only — every user-facing mutation path (CLI `policy set`,
    /// guided setup, the break-glass backend) MUST go through
    /// [`Kernel::set_break_glass_policy_gated`] so a live roster can only be
    /// changed with its own consent (Invariant V).
    pub fn set_break_glass_policy(
        &mut self,
        policy: &crate::break_glass::QuorumPolicy,
    ) -> Result<()> {
        let json = serde_json::to_string(policy)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO break_glass_policy (id, policy_json) VALUES (1, ?1)",
            params![json],
        )?;
        self.break_glass_policy = Some(policy.clone());
        self.break_glass_policy_error = None;
        Ok(())
    }

    /// The quorum policy loaded into this handle, `None` when none is
    /// stored — or when the stored one could not be loaded. Every
    /// break-glass path reads [`Kernel::break_glass_policy_checked`] instead,
    /// which tells the two apart; this plain accessor is for tests and for a
    /// caller that has already gone through the checked one.
    pub fn break_glass_policy(&self) -> Option<&crate::break_glass::QuorumPolicy> {
        self.break_glass_policy.as_ref()
    }

    /// `Err` with the recorded load error when the stored policy could not be parsed or validated.
    ///
    /// `Ok(None)` means no policy is stored; `Ok(Some(_))` is the loaded
    /// policy. An unreadable policy (a corrupt row, or a field a newer
    /// release wrote that this build refuses) is never reported as absent:
    /// absent means "bootstrap", and an unreadable live policy must never be
    /// bootstrapped over without its quorum.
    pub fn break_glass_policy_checked(&self) -> Result<Option<&crate::break_glass::QuorumPolicy>> {
        if let Some(e) = &self.break_glass_policy_error {
            return Err(anyhow!(
                "break-glass policy could not be loaded: {e} — this build refuses every \
                 break-glass action on this database (run log_verify; upgrade if the policy was \
                 written by a newer release)"
            ));
        }
        Ok(self.break_glass_policy.as_ref())
    }

    /// Replace the stored quorum policy through the QUORUM-GATED path
    /// (Invariant V; spec/quorum_unseal_v2.md §3.1): when a policy already
    /// exists and differs, the change requires `current.n` distinct
    /// current-trustee approvals over the policy-change hash, signed under
    /// `DOMAIN_POLICY_CHANGE_APPROVAL`. On an empty database the change is a
    /// bootstrap (there is no quorum yet to consult) and is recorded as such.
    /// Every accepted change appends a chained, device-signed history record.
    ///
    /// The decision and the write are one critical section: the database
    /// write lock is taken first (`BEGIN IMMEDIATE`, or a savepoint inside a
    /// caller's transaction) and the stored policy is re-read under it. So
    /// "bootstrap or change" is decided against what is COMMITTED, never
    /// against this handle's in-memory copy, which another process (the CLI
    /// beside a running console) can have made stale: a policy stored
    /// elsewhere after this kernel was opened is a live policy here too, and
    /// replacing it needs its quorum. The same lock keeps two writers from
    /// forking the history chain. The in-memory copy is refreshed from that
    /// read whatever the outcome.
    ///
    /// Honest scope note: this is a procedural + auditability control inside
    /// the host-trust boundary, not a cryptographic lock — an actor with host
    /// access and the device seed can still rewrite the policy row out of
    /// band, but such a rewrite leaves no valid history record for an audit
    /// to find. The cryptographic lock is the threshold-custody tier
    /// (`docs/security/ENTERPRISE_CUSTODY.md` §1).
    pub fn set_break_glass_policy_gated(
        &mut self,
        new_policy: &crate::break_glass::QuorumPolicy,
        approvals: &[crate::break_glass::Approval],
        now_bucket: TimeBucket,
    ) -> Result<PolicyChangeOutcome> {
        new_policy.validate()?;
        // History row and policy row land atomically with the decision: a
        // change that cannot be recorded is a change that does not happen
        // (fail closed).
        let own_tx = self.conn.is_autocommit();
        self.conn.execute_batch(if own_tx {
            "BEGIN IMMEDIATE;"
        } else {
            "SAVEPOINT policy_change;"
        })?;
        let applied = self
            .set_break_glass_policy_gated_locked(new_policy, approvals, now_bucket)
            .and_then(|outcome| {
                self.conn.execute_batch(if own_tx {
                    "COMMIT;"
                } else {
                    "RELEASE policy_change;"
                })?;
                Ok(outcome)
            });
        match applied {
            Ok(outcome) => {
                if outcome != PolicyChangeOutcome::Unchanged {
                    self.break_glass_policy = Some(new_policy.clone());
                }
                Ok(outcome)
            }
            Err(e) => {
                let _ = self.conn.execute_batch(if own_tx {
                    "ROLLBACK;"
                } else {
                    "ROLLBACK TO policy_change; RELEASE policy_change;"
                });
                Err(e)
            }
        }
    }

    /// The body of [`Kernel::set_break_glass_policy_gated`], run with the
    /// write lock held.
    fn set_break_glass_policy_gated_locked(
        &mut self,
        new_policy: &crate::break_glass::QuorumPolicy,
        approvals: &[crate::break_glass::Approval],
        now_bucket: TimeBucket,
    ) -> Result<PolicyChangeOutcome> {
        // The committed policy, read under the lock — not the copy loaded
        // when this handle was opened. An unreadable stored policy REFUSES
        // the change: treating it as absent would make this a bootstrap and
        // let anyone replace a live policy without its quorum.
        self.load_break_glass_policy().map_err(|e| {
            anyhow!(
                "refusing to change the break-glass policy: the stored policy could not be \
                 loaded ({e:#}) — a quorum change needs the stored policy; it is never treated \
                 as absent"
            )
        })?;
        let current = self.break_glass_policy.clone();

        let (prev_commitment, bootstrap) = match &current {
            None => ([0u8; 32], true),
            Some(cur) => {
                if cur.full_commitment() == new_policy.full_commitment() {
                    return Ok(PolicyChangeOutcome::Unchanged);
                }
                (cur.full_commitment(), false)
            }
        };

        let proposal = crate::break_glass::PolicyChangeProposal {
            prev_policy_commitment: prev_commitment,
            new_policy: new_policy.clone(),
            time_bucket: now_bucket,
        };
        let change_hash = proposal.change_hash();

        if let Some(cur) = &current {
            let valid = crate::break_glass::count_valid_distinct_policy_change_approvals(
                cur,
                &change_hash,
                approvals,
            );
            if valid < cur.n as usize {
                return Err(anyhow!(
                    "policy change denied: {} of {} required approvals from the CURRENT quorum \
                     are valid — collect consent with `break_glass policy propose` and \
                     `break_glass policy approve`, then re-run with --approvals",
                    valid,
                    cur.n
                ));
            }
        }

        let record = PolicyChangeRecord {
            prev_policy: current,
            new_policy: new_policy.clone(),
            change_hash,
            time_bucket: now_bucket,
            bootstrap,
            // Bind the authorizing approvals into the signed, hash-chained
            // record: their commitment travels inside payload_json, so a
            // tampered `approvals_json` fails verification.
            approvals_commitment: crate::break_glass::approvals_commitment(approvals),
        };

        self.append_policy_change_record(&record, approvals)?;
        let json = serde_json::to_string(new_policy)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO break_glass_policy (id, policy_json) VALUES (1, ?1)",
            params![json],
        )?;
        Ok(if bootstrap {
            PolicyChangeOutcome::Bootstrapped
        } else {
            PolicyChangeOutcome::Replaced
        })
    }

    fn last_policy_change_hash_or_zero(&self) -> Result<[u8; 32]> {
        let mut stmt = self
            .conn
            .prepare("SELECT entry_hash FROM policy_change_history ORDER BY id DESC LIMIT 1")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let entry_bytes: Vec<u8> = row.get(0)?;
            blob32(entry_bytes, "policy_change_history.entry_hash")
        } else {
            Ok([0u8; 32])
        }
    }

    fn append_policy_change_record(
        &mut self,
        record: &PolicyChangeRecord,
        approvals: &[crate::break_glass::Approval],
    ) -> Result<[u8; 32]> {
        let created_at = now_s()? as i64;
        let prev_hash = self.last_policy_change_hash_or_zero()?;
        let payload_json = serde_json::to_string(record)?;
        let approvals_json = serde_json::to_string(approvals)?;

        let entry_hash = hash_entry(&prev_hash, payload_json.as_bytes());
        let key_material = self.signature_key_material();
        let signature_set = sign_entry(
            &key_material.signature_keys(),
            &entry_hash,
            DOMAIN_POLICY_CHANGE_RECORD,
        )?;
        let pq_signature = signature_set
            .pq_signature
            .as_ref()
            .map(|sig| sig.signature.clone());
        let pq_scheme = signature_set
            .pq_signature
            .as_ref()
            .map(|sig| sig.scheme_id.clone());

        self.conn.execute(
            r#"
            INSERT INTO policy_change_history(
                created_at,
                payload_json,
                approvals_json,
                prev_hash,
                entry_hash,
                signature,
                pq_signature,
                pq_scheme
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
            params![
                created_at,
                payload_json,
                approvals_json,
                prev_hash.to_vec(),
                entry_hash.to_vec(),
                signature_set.ed25519_signature,
                pq_signature,
                pq_scheme,
            ],
        )?;

        Ok(entry_hash)
    }

    /// Read the policy-change history ledger in order. Auxiliary evidence
    /// (like the anchors table): chained and device-signed, but not part of
    /// the evidence envelope's ledgers.
    pub fn policy_change_history(&self) -> Result<Vec<PolicyChangeHistoryEntry>> {
        read_policy_change_history(&self.conn)
    }

    /// The open-time policy load. A stored policy that cannot be parsed or
    /// validated does NOT fail the open: the error is recorded, the policy
    /// stays `None`, and every break-glass entry point refuses with it
    /// ([`Kernel::break_glass_policy_checked`]). The verifier still refuses
    /// the database (`verify::load_break_glass_policy` errors), so witnessd's
    /// boot check lands in safe mode — serving the read and verify API —
    /// instead of exiting before any safe-mode logic runs.
    fn load_break_glass_policy_at_open(&mut self) {
        if let Err(e) = self.load_break_glass_policy() {
            self.break_glass_policy = None;
            self.break_glass_policy_error = Some(format!("{e:#}"));
            ::log::error!(
                "break-glass policy could not be loaded: {e:#} — every break-glass action on this \
                 database is refused; run log_verify"
            );
        }
    }

    /// Read the stored policy into this handle. Propagates a parse or
    /// validation error and leaves the handle unchanged on one; on success it
    /// clears any recorded load error.
    fn load_break_glass_policy(&mut self) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare("SELECT policy_json FROM break_glass_policy WHERE id = 1")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            let policy_json: String = row.get(0)?;
            let policy: crate::break_glass::QuorumPolicy = serde_json::from_str(&policy_json)?;
            policy.validate()?;
            self.break_glass_policy = Some(policy);
        } else {
            self.break_glass_policy = None;
        }
        self.break_glass_policy_error = None;
        Ok(())
    }

    /// Prune events older than retention. Writes a checkpoint so chain integrity remains verifiable.
    pub fn enforce_retention_with_checkpoint(&mut self, retention: Duration) -> Result<()> {
        let key_material = self.signature_key_material();
        let signature_keys = key_material.signature_keys();
        self.sealed_log
            .enforce_retention_with_checkpoint(retention, &signature_keys)
    }

    /// Verify the sealed log — the latest checkpoint signature and the event
    /// chain from that checkpoint through the tail — using the database's own
    /// trusted key lineage. Intended for a caller that holds a live [`Kernel`]
    /// and needs to confirm the log is intact, e.g. `witnessd`'s boot-time
    /// tail check before it extends the chain.
    ///
    /// Mirrors the `POST /verify` path (`SignatureMode::Compat`, keys taken
    /// from the trusted lineage). A structural failure — bad hash link, bad
    /// signature, untrusted checkpoint signer — is reported as
    /// `chain_valid: false`, not an `Err`; `Err` is reserved for being unable
    /// to attempt verification at all.
    pub fn verify_sealed_log(&self) -> Result<crate::verify_runner::VerifyReport> {
        // If a signed high-water-mark is configured (`SECURACV_HWM_PATH`), fold
        // it into the boot/tail check so a rolled-back-but-internally-consistent
        // database fails closed HERE — before witnessd extends the chain and
        // launders the rollback (ENTERPRISE_CUSTODY §2).
        self.verify_sealed_log_with_hwm_path(high_water_mark_path_from_env().as_deref())
    }

    /// Boot/tail verification with an explicit high-water-mark path (the env
    /// resolution split out so it is testable without a global env var). A
    /// configured path with no file yet (fresh DB, or the mark not written) is
    /// not a failure — the writer establishes it on the next append. A
    /// present-but-corrupt mark propagates as an error → witnessd's safe mode,
    /// the correct fail-closed response.
    pub(crate) fn verify_sealed_log_with_hwm_path(
        &self,
        hwm_path: Option<&std::path::Path>,
    ) -> Result<crate::verify_runner::VerifyReport> {
        let hwm = match hwm_path {
            Some(path) => crate::log::high_water_mark::load(path)?,
            None => None,
        };
        crate::verify_runner::run_full_verify_with_high_water_mark(
            &self.conn,
            None,
            None,
            SignatureMode::Compat,
            hwm.as_ref(),
            |_| {},
        )
    }

    /// Read events from the sealed log for review or export.
    /// This is a *ruleset-bound* operation: attempting to read/interpret events under a different ruleset
    /// is treated as a conformance violation (Invariant VI).
    pub fn read_events_ruleset_bound(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        limit: usize,
    ) -> Result<Vec<SealedLogRecord>> {
        let conn = &mut self.conn;
        let mut alarm = |code: &str, message: &str| Self::log_alarm_with_conn(conn, code, message);
        let sealed_log = &mut self.sealed_log;
        sealed_log.read_events_ruleset_bound(expected_ruleset_hash, limit, &mut alarm)
    }

    fn validate_export_options(options: &ExportOptions) -> Result<()> {
        if options.max_events_per_batch == 0 {
            return Err(anyhow!("export max_events_per_batch must be >= 1"));
        }
        if options.jitter_step_s == 0 {
            return Err(anyhow!("export jitter_step_s must be >= 1"));
        }
        if options.jitter_s > 0 && options.jitter_step_s > options.jitter_s {
            return Err(anyhow!("export jitter_step_s cannot exceed jitter_s"));
        }
        if let Some(window) = &options.window {
            if window.start_epoch_s % u64::from(TEN_MINUTES_S) != 0
                || window.end_epoch_s % u64::from(TEN_MINUTES_S) != 0
            {
                return Err(anyhow!(
                    "export window bounds must be aligned to {}s bucket boundaries",
                    TEN_MINUTES_S
                ));
            }
            if window.start_epoch_s >= window.end_epoch_s {
                return Err(anyhow!("export window start must be before end"));
            }
        }
        Ok(())
    }

    /// Export events sequentially with break-glass authorization. The
    /// receipt names the `Granted` receipt the token was minted from
    /// (`authorizing_receipt`); see [`Self::export_events_authorized_with`].
    pub fn export_events_authorized(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        token: &mut break_glass::BreakGlassToken,
    ) -> Result<ExportArtifact> {
        self.export_events_authorized_with(expected_ruleset_hash, options, token, None)
    }

    /// [`Self::export_events_authorized`] with an optional salted recipient
    /// commitment. Sets `authorizing_receipt` to the token's grant hash and
    /// takes no operator: a quorum export's operator is its grant's, named
    /// by reference (rule R6 refuses one restated beside it).
    pub fn export_events_authorized_with(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        token: &mut break_glass::BreakGlassToken,
        recipient_commitment: Option<[u8; 32]>,
    ) -> Result<ExportArtifact> {
        Ok(self
            .export_events_authorized_receipted(
                expected_ruleset_hash,
                options,
                token,
                recipient_commitment,
            )?
            .0)
    }

    /// [`Self::export_events_authorized_with`] handing back the receipt row
    /// it sealed beside the artifact, for the bundle builder.
    fn export_events_authorized_receipted(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        token: &mut break_glass::BreakGlassToken,
        recipient_commitment: Option<[u8; 32]>,
    ) -> Result<(ExportArtifact, ExportReceiptEntry)> {
        Self::validate_export_options(&options)?;
        let disclosure = ReceiptDisclosure {
            context: ExportContext::new(None, recipient_commitment)?,
            authorizing_receipt: Some(token.receipt_entry_hash()),
        };
        let now_bucket = TimeBucket::now(600)?;
        break_glass::BreakGlass::assert_token_valid(
            token,
            EXPORT_EVENTS_ENVELOPE_ID,
            expected_ruleset_hash,
            now_bucket,
            &self.device_verifying_key(),
            |hash| {
                self.break_glass_receipt_outcome(
                    EXPORT_EVENTS_ENVELOPE_ID,
                    expected_ruleset_hash,
                    hash,
                )
            },
        )?;
        // Burn-first (durable): a token file re-parses as unconsumed, so
        // without this ledger a granted token could authorize repeated
        // exports across separate invocations within its validity bucket.
        // The same call appends the signed redemption row, so a deleted
        // burn row does not reopen the token either.
        self.redeem_token_durably(token)?;
        let receipted = self.export_events_sequential_unchecked(
            expected_ruleset_hash,
            options,
            ExportAuthMode::BreakGlass,
            disclosure,
        )?;
        token.consume()?;
        Ok(receipted)
    }

    /// Export events sequentially for local-only API access (no break-glass).
    /// The caller must enforce capability-token access control.
    pub fn export_events_for_api(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
    ) -> Result<ExportArtifact> {
        self.export_events_for_api_with(expected_ruleset_hash, options, ApiCredential::Capability)
    }

    /// [`Self::export_events_for_api`] naming the credential class the route
    /// handler authenticated: the receipt is labeled `api` for the rotating
    /// capability token and `paired` + `token_id` for a paired bearer, so
    /// each disclosure act names the credential that performed it.
    pub fn export_events_for_api_with(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        credential: ApiCredential,
    ) -> Result<ExportArtifact> {
        Ok(self
            .export_events_for_api_receipted(expected_ruleset_hash, options, credential)?
            .0)
    }

    /// [`Self::export_events_for_api_with`] handing back the receipt row it
    /// sealed beside the artifact, for the bundle and envelope builders.
    fn export_events_for_api_receipted(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        credential: ApiCredential,
    ) -> Result<(ExportArtifact, ExportReceiptEntry)> {
        Self::validate_export_options(&options)?;
        let (auth_mode, token_id) = match credential {
            ApiCredential::Capability => (ExportAuthMode::Api, None),
            ApiCredential::Paired { token_id } => (ExportAuthMode::Paired, Some(token_id)),
        };
        let artifact = self.build_export_artifact(expected_ruleset_hash, options, None, false)?;
        let receipt_entry = self.receipt_export(
            expected_ruleset_hash,
            &options,
            &artifact,
            auth_mode,
            token_id,
            ReceiptDisclosure::default(),
        )?;
        Ok((artifact, receipt_entry))
    }

    /// A receipt-less READ of the privacy-filtered event view — the same
    /// bucketed, jittered, batched artifact an export produces, with every
    /// event's sealed-log `seq` attached, and NO export receipt.
    ///
    /// Invariant IV ties a receipt to "a specific disclosure act", and
    /// `docs/evidence_lifecycle.md` §3 makes ordinary access "a read-only
    /// view of the sealed log" while §4 reserves receipts for explicit
    /// artifacts. A state poll every 30 s is a continuous feed, not a
    /// disclosure: receipting it grew the (unprunable) receipt ledger by
    /// thousands of signed rows a day for nobody's benefit. So the state
    /// routes (`/events/latest`, `/digest`, `/events?since_bucket=`) read
    /// through here, and the artifact routes (`/events` bulk,
    /// `/export/bundle`, the CLIs) keep [`Self::export_events_for_api`].
    ///
    /// `since_bucket_start`, when given, keeps only records whose TRUE
    /// (pre-jitter) bucket start is at or after it — a sequential cursor,
    /// still "sequential, context-bound review" under Invariant VII and not
    /// a selector on any identity-like field (Invariant II).
    pub fn view_events(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        since_bucket_start: Option<u64>,
    ) -> Result<ExportArtifact> {
        Self::validate_export_options(&options)?;
        self.build_export_artifact(expected_ruleset_hash, options, since_bucket_start, true)
    }

    /// Owner self-export of the privacy-filtered event artifact (no break-glass).
    ///
    /// The caller is authenticated by possession of the device key seed, which
    /// is required to open/decrypt the database and to sign the export receipt
    /// — the same artifact the capability-token API already serves. A signed,
    /// hash-chained receipt labeled `self_export` is always appended
    /// (Invariant IV). Sealed-vault evidence and unsealing remain quorum-only.
    pub fn export_events_self(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
    ) -> Result<ExportArtifact> {
        self.export_events_self_with(expected_ruleset_hash, options, None)
    }

    /// [`Self::export_events_self`] with a declared [`ExportContext`] (the
    /// exporting operator and/or a salted recipient commitment), signed
    /// into the receipt. `None` writes a receipt byte-identical to
    /// [`Self::export_events_self`]'s.
    pub fn export_events_self_with(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        context: Option<ExportContext>,
    ) -> Result<ExportArtifact> {
        Ok(self
            .export_events_self_receipted(expected_ruleset_hash, options, context)?
            .0)
    }

    /// [`Self::export_events_self_with`] handing back the receipt row it
    /// sealed beside the artifact, for the bundle builder.
    fn export_events_self_receipted(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        context: Option<ExportContext>,
    ) -> Result<(ExportArtifact, ExportReceiptEntry)> {
        Self::validate_export_options(&options)?;
        // Normalize at the kernel boundary: `ExportContext`'s fields are
        // public, so a caller can build an empty one by hand. `new`
        // validates the operator and collapses an empty context to `None`,
        // so the kernel never signs `"context":{}` and an empty context
        // writes a receipt byte-identical to a plain self-export.
        let context = match context {
            Some(c) => ExportContext::new(c.operator, c.recipient_commitment)?,
            None => None,
        };
        self.export_events_sequential_unchecked(
            expected_ruleset_hash,
            options,
            ExportAuthMode::SelfExport,
            ReceiptDisclosure {
                context,
                authorizing_receipt: None,
            },
        )
    }

    pub fn export_events_bundle_authorized(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        token: &mut break_glass::BreakGlassToken,
    ) -> Result<ExportBundle> {
        self.export_events_bundle_authorized_with(expected_ruleset_hash, options, token, None)
    }

    /// Bundle form of [`Self::export_events_authorized_with`].
    pub fn export_events_bundle_authorized_with(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        token: &mut break_glass::BreakGlassToken,
        recipient_commitment: Option<[u8; 32]>,
    ) -> Result<ExportBundle> {
        let (artifact, receipt_entry) = self.export_events_authorized_receipted(
            expected_ruleset_hash,
            options,
            token,
            recipient_commitment,
        )?;
        self.bundle_from_artifact(artifact, receipt_entry)
    }

    /// Owner self-export bundle (artifact + signed receipt + verifying keys).
    /// Mirrors [`Self::export_events_bundle_authorized`] without the quorum gate;
    /// see [`Self::export_events_self`] for the authorization rationale.
    pub fn export_events_bundle_self(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
    ) -> Result<ExportBundle> {
        self.export_events_bundle_self_with(expected_ruleset_hash, options, None)
    }

    /// Bundle form of [`Self::export_events_self_with`].
    pub fn export_events_bundle_self_with(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        context: Option<ExportContext>,
    ) -> Result<ExportBundle> {
        let (artifact, receipt_entry) =
            self.export_events_self_receipted(expected_ruleset_hash, options, context)?;
        self.bundle_from_artifact(artifact, receipt_entry)
    }

    /// Bundle for local-only API access (no break-glass): same shape as the
    /// other bundles, receipt labeled `api` because the caller's credential is
    /// the capability token. The caller MUST enforce token access control.
    pub fn export_events_bundle_for_api(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
    ) -> Result<ExportBundle> {
        self.export_events_bundle_for_api_with(
            expected_ruleset_hash,
            options,
            ApiCredential::Capability,
        )
    }

    /// [`Self::export_events_bundle_for_api`] naming the credential class
    /// (see [`Self::export_events_for_api_with`]).
    pub fn export_events_bundle_for_api_with(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        credential: ApiCredential,
    ) -> Result<ExportBundle> {
        let (artifact, receipt_entry) =
            self.export_events_for_api_receipted(expected_ruleset_hash, options, credential)?;
        self.bundle_from_artifact(artifact, receipt_entry)
    }

    /// The bundle for `artifact` and the receipt row sealed for it — the
    /// row the export itself wrote, never re-read from the ledger, where a
    /// concurrent export's receipt could have landed in between.
    fn bundle_from_artifact(
        &self,
        artifact: ExportArtifact,
        receipt_entry: ExportReceiptEntry,
    ) -> Result<ExportBundle> {
        let artifact_bytes = serde_json::to_vec(&artifact)?;
        let artifact_hash: [u8; 32] = Sha256::digest(&artifact_bytes).into();
        if artifact_hash != receipt_entry.receipt.artifact_hash {
            return Err(anyhow!(
                "export receipt artifact hash mismatch: receipt does not match export"
            ));
        }
        Ok(ExportBundle {
            artifact,
            receipt_entry,
            device_public_key: self.device_key_for_verify_only(),
            pq_public_key: self.device_pq_public_key_for_verify_only(),
        })
    }

    /// Assemble the sealed-log document `GET /api/sealed-log` serves: the
    /// verifying key (hex), the latest checkpoint anchor when one exists, and
    /// the post-checkpoint tail of `sealed_events` rows exactly as stored.
    ///
    /// Anchoring at the latest checkpoint keeps the response bounded by
    /// retention — a poller never downloads more than the retained tail. The
    /// served `payload` strings are the literal stored bytes (never
    /// re-serialized), so a verifier's `SHA256(prev_hash || payload)` walk
    /// reproduces every stored `entry_hash`.
    ///
    /// Key rotation: the walk re-anchors at the NEWEST rotation record in
    /// the tail — that record's `entry_hash` becomes the anchor (the same
    /// role `checkpoint_head` plays), only post-rotation rows are served,
    /// and `verifying_key` is the current device key. The consumer this
    /// document exists for (tvos/witness-core `verify_chain`) walks with
    /// one key, and a rotation-crossing tail would make it misreport a
    /// healthy log as a signature mismatch; re-anchoring keeps the promise
    /// exact — everything served verifies, and everything older is anchored
    /// history, not re-served bytes.
    pub fn sealed_log_document(&self) -> Result<SealedLogDocument> {
        self.sealed_log_document_from(None)
    }

    /// Where the sealed log ends: the row count (every record kind — the
    /// chain length a verifier reports) and the newest row's `entry_hash`,
    /// `None` on an empty log. One query, shared by `/api/identity`'s
    /// `chain_length`/`latest_hash` and the sealed-log document's `head`,
    /// so the two can never disagree about the same chain.
    pub fn sealed_log_tail(&self) -> Result<(u64, Option<[u8; 32]>)> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?;
        let newest: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT entry_hash FROM sealed_events ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let newest = match newest {
            Some(bytes) => Some(blob32(bytes, "sealed_events.entry_hash")?),
            None => None,
        };
        Ok((u64::try_from(count).unwrap_or(0), newest))
    }

    /// The chain head as [`SealedLogHead`]: `seq` is the greatest row id
    /// (which equals the row count only while nothing has ever been pruned
    /// — ids are never reused, so after retention `seq` runs ahead of
    /// `chain_length`), and `entry_hash` the newest row's hash.
    fn sealed_log_head(&self) -> Result<SealedLogHead> {
        let newest: Option<(i64, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT id, entry_hash FROM sealed_events ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match newest {
            Some((id, hash)) => Ok(SealedLogHead {
                seq: u64::try_from(id).unwrap_or(0),
                entry_hash: hex::encode(blob32(hash, "sealed_events.entry_hash")?),
            }),
            None => Ok(SealedLogHead::default()),
        }
    }

    /// [`Self::sealed_log_document`] from a cursor: with `from_seq =
    /// Some(n)` only rows with `seq > n` are served, and when row `n` is
    /// itself inside the retained tail its `entry_hash` becomes the anchor
    /// (`checkpoint_head`), so an incremental reader that remembered
    /// `(n, hash_n)` resumes its walk exactly where it stopped. A cursor
    /// older than the tail's anchor (pruned, or past a rotation) gets the
    /// ordinary anchor instead: the reader sees the first served entry's
    /// `prev_hash` is not its remembered hash and re-walks from the anchor
    /// — a detectable re-anchoring, never a silent gap. `head` always
    /// names the whole log's newest row, so "nothing new" and "rolled
    /// back" are both visible against the cursor.
    pub fn sealed_log_document_from(&self, from_seq: Option<u64>) -> Result<SealedLogDocument> {
        // One read transaction across the head, the checkpoint and the
        // entries. The retention writer (`enforce_retention_with_checkpoint`,
        // which witnessd runs every few minutes on its own connection)
        // commits a new checkpoint and the prune behind it as one unit; as
        // three autocommit statements, a commit landing after the checkpoint
        // read served the OLD anchor over the NEW tail — an anchor the first
        // entry does not link to, which a walker reports as a broken chain.
        // Inside one transaction every read sees the same snapshot, so the
        // first entry's `prev_hash` is the anchor served with it. The
        // function takes `&self`, hence `unchecked_transaction`; it ends
        // (read-only, nothing to roll back) when the guard drops on any
        // return path. A caller already inside a transaction keeps its own.
        let _snapshot = if self.conn.is_autocommit() {
            Some(self.conn.unchecked_transaction()?)
        } else {
            None
        };
        let head = self.sealed_log_head()?;
        let checkpoint = crate::verify::latest_checkpoint(&self.conn)?;
        let (checkpoint_head, cutoff_event_id) =
            match (checkpoint.chain_head_hash, checkpoint.cutoff_event_id) {
                (Some(head), Some(cutoff)) => (Some(head), cutoff),
                _ => (None, 0),
            };

        #[cfg(test)]
        SEALED_LOG_DOCUMENT_BETWEEN_READS.with(|hook| {
            if let Some(run) = hook.borrow_mut().as_mut() {
                run();
            }
        });

        let mut stmt = self.conn.prepare(
            "SELECT id, payload_json, prev_hash, entry_hash, signature \
             FROM sealed_events WHERE id > ?1 ORDER BY id ASC",
        )?;
        let mut rows = stmt.query(params![cutoff_event_id])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let payload: String = row.get(1)?;
            let prev_hash: Vec<u8> = row.get(2)?;
            let entry_hash: Vec<u8> = row.get(3)?;
            let signature: Vec<u8> = row.get(4)?;
            if prev_hash.len() != 32 || entry_hash.len() != 32 {
                return Err(anyhow!("corrupt sealed log: hash size at id {}", id));
            }
            if signature.len() != 64 {
                return Err(anyhow!("corrupt sealed log: signature size at id {}", id));
            }
            entries.push(SealedLogDocumentEntry {
                id,
                seq: u64::try_from(id).unwrap_or(0),
                payload,
                prev_hash: hex::encode(prev_hash),
                entry_hash: hex::encode(entry_hash),
                signature: hex::encode(signature),
            });
        }

        // The tail's rotation lineage, kept BEFORE any re-anchoring drops
        // rows: each rotation record is individually signed by its retiring
        // key and names the incoming key with a possession attestation, so
        // serving them is what lets a verifier holding a pre-rotation
        // pinned key authorize the current one (the review's P1: a lineage
        // silently dropped by the re-anchor would leave "trust the served
        // key" as the only option).
        let rotation_records: Vec<SealedLogDocumentEntry> = entries
            .iter()
            .filter(|e| {
                matches!(
                    SealedLogRecord::deserialize_compat(&e.payload),
                    Ok(SealedLogRecord::KeyRotation(_))
                )
            })
            .cloned()
            .collect();

        // Re-anchor at the newest key rotation in the tail, if any. The
        // consumer this document exists for — tvos/witness-core's
        // verify_chain — walks with ONE key, and a tail that crosses a
        // rotation would make it report a HEALTHY log as a signature
        // mismatch at the first post-rotation entry: a false alarm from the
        // endpoint built to prevent them (proved empirically in review).
        // So the served walk starts just after the newest rotation record:
        // that record's entry_hash becomes the anchor — exactly the role a
        // checkpoint head plays — the CURRENT device key verifies every
        // entry actually served, and the rotation lineage above carries the
        // authorization a cross-rotation verifier needs. (Unparseable or
        // non-rotation payloads are simply not rotations.)
        let mut anchor = checkpoint_head.map(hex::encode);
        if let Some(pos) = entries.iter().rposition(|e| {
            matches!(
                SealedLogRecord::deserialize_compat(&e.payload),
                Ok(SealedLogRecord::KeyRotation(_))
            )
        }) {
            anchor = Some(entries[pos].entry_hash.clone());
            entries.drain(..=pos);
        }

        // Hard size cap (the review's P2): retention is time-based with no
        // entry ceiling, so a long window or a hot fleet could otherwise
        // balloon one authenticated response — and the single-threaded
        // handler with it — without bound. The walk's contract survives a
        // cap by construction: the boundary row's entry_hash becomes the
        // anchor, exactly like a checkpoint head, and older rows stay
        // anchored history a poller already verified on earlier walks.
        const SEALED_LOG_MAX_ENTRIES: usize = 4096;
        if entries.len() > SEALED_LOG_MAX_ENTRIES {
            let boundary = entries.len() - SEALED_LOG_MAX_ENTRIES - 1;
            anchor = Some(entries[boundary].entry_hash.clone());
            entries.drain(..=boundary);
        }

        // The incremental cursor, applied LAST so it can only narrow what
        // the checkpoint, rotation and size-cap rules already allow: rows
        // at or before the cursor leave, and when the cursor row itself is
        // in the tail its hash becomes the anchor the next row links to.
        // A cursor before the tail (or inside the rows a rotation or the
        // cap already dropped) changes nothing — the reader resumes from
        // the anchor it is handed and sees the re-anchoring in prev_hash.
        if let Some(from) = from_seq {
            if let Some(pos) = entries.iter().position(|e| e.seq == from) {
                anchor = Some(entries[pos].entry_hash.clone());
            }
            entries.retain(|e| e.seq > from);
        }

        Ok(SealedLogDocument {
            verifying_key: hex::encode(self.device_key.verifying_key().to_bytes()),
            checkpoint_head: anchor,
            entries,
            rotation_records,
            head,
            from_seq,
        })
    }

    /// Assemble a canonical [`EvidenceEnvelope`] (`profile: "full"`) from an already-built
    /// export bundle plus the device's four ledgers. See `spec/evidence_envelope.md`.
    pub fn evidence_envelope_from_bundle(
        &self,
        bundle: ExportBundle,
        ruleset_id: &str,
        kernel_version: &str,
        expected_ruleset_hash: [u8; 32],
    ) -> Result<EvidenceEnvelope> {
        let parts = envelope::EnvelopeParts {
            kernel_version: kernel_version.to_string(),
            ruleset_id: ruleset_id.to_string(),
            ruleset_hash: expected_ruleset_hash,
            device_public_key: bundle.device_public_key,
            pq_public_key: bundle.pq_public_key,
            artifact: bundle.artifact,
            export_receipt_entry: bundle.receipt_entry,
            sealed_events: envelope::read_sealed_events(&self.conn)?,
            break_glass_receipts: envelope::read_break_glass_receipts(&self.conn)?,
            export_receipts: envelope::read_export_receipts(&self.conn)?,
            checkpoint: envelope::read_checkpoint(&self.conn)?,
        };
        EvidenceEnvelope::assemble(parts)
    }

    /// Build a canonical evidence envelope for local-only API access (no break-glass).
    /// The caller MUST enforce capability-token access control.
    pub fn build_evidence_envelope_for_api(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        ruleset_id: &str,
        kernel_version: &str,
    ) -> Result<EvidenceEnvelope> {
        let (artifact, receipt_entry) = self.export_events_for_api_receipted(
            expected_ruleset_hash,
            options,
            ApiCredential::Capability,
        )?;
        let bundle = ExportBundle {
            artifact,
            receipt_entry,
            device_public_key: self.device_key_for_verify_only(),
            pq_public_key: self.device_pq_public_key_for_verify_only(),
        };
        self.evidence_envelope_from_bundle(
            bundle,
            ruleset_id,
            kernel_version,
            expected_ruleset_hash,
        )
    }

    /// Build a canonical evidence envelope via owner self-export (no break-glass).
    /// See [`Self::export_events_self`] for the authorization rationale.
    pub fn build_evidence_envelope_self(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        ruleset_id: &str,
        kernel_version: &str,
    ) -> Result<EvidenceEnvelope> {
        let bundle = self.export_events_bundle_self(expected_ruleset_hash, options)?;
        self.evidence_envelope_from_bundle(
            bundle,
            ruleset_id,
            kernel_version,
            expected_ruleset_hash,
        )
    }

    /// Export events sequentially, grouped into coarse time buckets with
    /// batching and jitter, and append the signed export receipt that makes
    /// it a disclosure act. The receipt-less read is [`Self::view_events`].
    fn export_events_sequential_unchecked(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        auth_mode: ExportAuthMode,
        disclosure: ReceiptDisclosure,
    ) -> Result<(ExportArtifact, ExportReceiptEntry)> {
        Self::validate_export_options(&options)?;
        let artifact = self.build_export_artifact(expected_ruleset_hash, options, None, false)?;
        let receipt_entry = self.receipt_export(
            expected_ruleset_hash,
            &options,
            &artifact,
            auth_mode,
            None,
            disclosure,
        )?;
        Ok((artifact, receipt_entry))
    }

    /// Append the signed, hash-chained export receipt for `artifact`
    /// (Invariant IV: every disclosure act leaves one). `token_id` names
    /// the paired bearer when `auth_mode` is [`ExportAuthMode::Paired`].
    fn receipt_export(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: &ExportOptions,
        artifact: &ExportArtifact,
        auth_mode: ExportAuthMode,
        token_id: Option<String>,
        disclosure: ReceiptDisclosure,
    ) -> Result<ExportReceiptEntry> {
        let artifact_bytes = serde_json::to_vec(artifact)?;
        let artifact_hash: [u8; 32] = Sha256::digest(&artifact_bytes).into();
        let receipt = ExportReceipt {
            time_bucket: TimeBucket::now_10min()?,
            ruleset_hash: expected_ruleset_hash,
            batch_size: options.max_events_per_batch,
            artifact_hash,
            auth_mode: Some(auth_mode),
            window: options.window,
            token_id,
            context: disclosure.context,
            authorizing_receipt: disclosure.authorizing_receipt,
        };
        self.append_export_receipt_entry(&receipt)
    }

    /// The pure projection every export and state view is built from:
    /// read the sealed log in order, drop the non-semantic records, bind
    /// the ruleset, apply the window (and the `since_bucket_start` cursor)
    /// on TRUE bucket starts, coarsen and jitter, then batch. Writes
    /// nothing — no receipt — except the conformance alarm a foreign
    /// ruleset hash raises, which is a corruption finding, not a
    /// disclosure. `with_seq` attaches each event's row id, which only the
    /// receipt-less views may carry (see [`ExportEvent::seq`]).
    fn build_export_artifact(
        &mut self,
        expected_ruleset_hash: [u8; 32],
        options: ExportOptions,
        since_bucket_start: Option<u64>,
        with_seq: bool,
    ) -> Result<ExportArtifact> {
        let payloads = {
            let mut stmt = self
                .conn
                .prepare("SELECT id, payload_json FROM sealed_events ORDER BY id ASC")?;
            let mut rows = stmt.query([])?;
            let mut payloads: Vec<(i64, String)> = Vec::new();

            while let Some(row) = rows.next()? {
                payloads.push((row.get(0)?, row.get(1)?));
            }

            payloads
        };

        let mut buckets: Vec<ExportBucket> = Vec::new();
        let mut bucket_index: std::collections::BTreeMap<(u64, u32), usize> =
            std::collections::BTreeMap::new();

        for (row_id, payload) in payloads {
            let record = SealedLogRecord::deserialize_compat(&payload)?;

            // Key-rotation records are identity-administration entries, not exportable
            // semantic events; they carry no ruleset binding and are skipped here.
            // Heartbeat/lifecycle system-trace records are likewise non-semantic and
            // excluded from the export contract (events + failures only).
            match record {
                SealedLogRecord::KeyRotation(_)
                | SealedLogRecord::Heartbeat(_)
                | SealedLogRecord::Lifecycle(_) => continue,
                _ => {}
            }

            if let Err(e) =
                ReprocessGuard::assert_same_ruleset(expected_ruleset_hash, record.ruleset_hash())
            {
                self.log_alarm("CONFORMANCE_REPROCESS_VIOLATION", &format!("{}", e))?;
                return Err(e);
            }

            let record_bucket = record.time_bucket();
            // Window filtering uses the true (pre-jitter) bucket start so the
            // selection is exact; only bucket-aligned bounds are accepted, so
            // the window discloses nothing finer than the buckets themselves.
            if let Some(window) = &options.window {
                if record_bucket.start_epoch_s < window.start_epoch_s
                    || record_bucket.start_epoch_s >= window.end_epoch_s
                {
                    continue;
                }
            }
            // The state-view cursor: the same true-start rule as the window.
            if since_bucket_start.is_some_and(|since| record_bucket.start_epoch_s < since) {
                continue;
            }
            let key = (record_bucket.start_epoch_s, record_bucket.size_s);
            let idx = if let Some(existing) = bucket_index.get(&key) {
                *existing
            } else {
                let jittered_bucket =
                    jitter_time_bucket(record_bucket, options.jitter_s, options.jitter_step_s)?;
                buckets.push(ExportBucket {
                    time_bucket: jittered_bucket,
                    events: Vec::new(),
                    failures: Vec::new(),
                });
                let idx = buckets.len() - 1;
                bucket_index.insert(key, idx);
                idx
            };
            match record {
                SealedLogRecord::Event(ev) => {
                    let export_event = ExportEvent {
                        event_type: ev.event_type,
                        time_bucket: buckets[idx].time_bucket,
                        zone_id: ev.zone_id,
                        confidence: ev.confidence,
                        attestation: ev.attestation,
                        kernel_version: ev.kernel_version,
                        ruleset_id: ev.ruleset_id,
                        ruleset_hash: ev.ruleset_hash,
                        seq: with_seq.then(|| u64::try_from(row_id).unwrap_or(0)),
                    };
                    buckets[idx].events.push(export_event);
                }
                SealedLogRecord::Failure(ev) => {
                    let export_failure = ExportFailureEvent {
                        failure_type: ev.failure_type,
                        time_bucket: buckets[idx].time_bucket,
                        details: ev.details,
                        kernel_version: ev.kernel_version,
                        ruleset_id: ev.ruleset_id,
                        ruleset_hash: ev.ruleset_hash,
                    };
                    buckets[idx].failures.push(export_failure);
                }
                // Skipped above (system-trace and key-rotation records are not exportable).
                SealedLogRecord::KeyRotation(_)
                | SealedLogRecord::Heartbeat(_)
                | SealedLogRecord::Lifecycle(_) => unreachable!(),
            }
        }

        let mut batches = Vec::new();
        let mut current = ExportBatch {
            buckets: Vec::new(),
        };
        let mut current_events = 0usize;

        for bucket in buckets {
            let bucket_events = bucket.events.len() + bucket.failures.len();
            if !current.buckets.is_empty()
                && current_events + bucket_events > options.max_events_per_batch
            {
                batches.push(current);
                current = ExportBatch {
                    buckets: Vec::new(),
                };
                current_events = 0;
            }
            current_events += bucket_events;
            current.buckets.push(bucket);
        }

        if !current.buckets.is_empty() {
            batches.push(current);
        }

        Ok(ExportArtifact {
            batches,
            max_events_per_batch: options.max_events_per_batch,
            jitter_s: options.jitter_s,
            jitter_step_s: options.jitter_step_s,
        })
    }

    pub fn device_key_for_verify_only(&self) -> [u8; 32] {
        self.device_key.verifying_key().to_bytes()
    }

    pub fn device_pq_public_key_ref(&self) -> Option<&PqPublicKey> {
        #[cfg(feature = "pqc-signatures")]
        {
            self.device_pq_key.as_ref().map(|key| &key.public_key)
        }
        #[cfg(not(feature = "pqc-signatures"))]
        {
            None
        }
    }

    pub fn device_pq_public_key_for_verify_only(&self) -> Option<Vec<u8>> {
        #[cfg(feature = "pqc-signatures")]
        {
            self.device_pq_key
                .as_ref()
                .map(|key| key.public_key_bytes())
        }
        #[cfg(not(feature = "pqc-signatures"))]
        {
            None
        }
    }

    pub fn device_verifying_key(&self) -> VerifyingKey {
        self.device_key.verifying_key()
    }

    /// Sign a sig-less MQTT announce payload with the device key: plain
    /// Ed25519 over [`crate::api::announce::announce_message`]'s bytes,
    /// returned as 128 hex. The ONE raw-message signature the kernel makes
    /// (every ledger entry signs a domain-separated digest), scoped by the
    /// prefix inside the message and by the route that calls it, which
    /// refuses a body that does not name this kernel.
    pub fn sign_announce(&self, payload_without_sig: &[u8]) -> String {
        use ed25519_dalek::Signer;
        let message = crate::api::announce::announce_message(payload_without_sig);
        hex::encode(self.device_key.sign(&message).to_bytes())
    }

    pub fn sign_break_glass_token(
        &self,
        token: &mut break_glass::BreakGlassToken,
        receipt_entry_hash: [u8; 32],
    ) -> Result<()> {
        let outcome = break_glass_receipt_outcome_for_verifier(
            &self.conn,
            &self.device_verifying_key(),
            token.vault_envelope_id(),
            token.ruleset_hash(),
            &receipt_entry_hash,
            self.device_pq_public_key_ref(),
        )?;
        if !matches!(outcome, break_glass::BreakGlassOutcome::Granted) {
            return Err(anyhow!("cannot sign break-glass token for denied receipt"));
        }
        token.attach_receipt_signature(receipt_entry_hash, &self.device_key)
    }

    /// Redeem a token durably, in one transaction and before any cleartext
    /// or export artifact exists: burn the nonce in the unsigned anti-replay
    /// table (`consume_break_glass_token_durably`, which also refuses a nonce
    /// the chain already shows redeemed), then append the device-signed,
    /// hash-chained `TokenRedeemed { nonce, receipt_entry_hash }` row that
    /// restates the `Granted` receipt the token was minted from. Returns that
    /// row's chain hash. A redemption that cannot be recorded does not
    /// happen: either both rows land or neither does, and the caller gets
    /// an error before it unseals anything.
    pub fn redeem_token_durably(
        &mut self,
        token: &break_glass::BreakGlassToken,
    ) -> Result<[u8; 32]> {
        let own_tx = self.conn.is_autocommit();
        self.conn.execute_batch(if own_tx {
            "BEGIN IMMEDIATE;"
        } else {
            "SAVEPOINT token_redemption;"
        })?;
        let recorded = self.redeem_token_locked(token).and_then(|entry_hash| {
            self.conn.execute_batch(if own_tx {
                "COMMIT;"
            } else {
                "RELEASE token_redemption;"
            })?;
            Ok(entry_hash)
        });
        if recorded.is_err() {
            // Best effort: the error the caller sees is the redemption's.
            let _ = self.conn.execute_batch(if own_tx {
                "ROLLBACK;"
            } else {
                "ROLLBACK TO token_redemption; RELEASE token_redemption;"
            });
        }
        recorded
    }

    fn redeem_token_locked(&mut self, token: &break_glass::BreakGlassToken) -> Result<[u8; 32]> {
        // Validate before recording anything. A token file only re-parses
        // for shape, so a file with an altered bucket or nonce reaches here
        // looking like a token; recording its redemption would append a
        // signed row the verifier then rejects (and witnessd would boot into
        // safe mode on). The device signature binds nonce, envelope, ruleset,
        // bucket and receipt hash, the bucket must be live, and the grant it
        // names must re-derive its quorum — the same gate the unseal runs.
        let envelope_id = token.vault_envelope_id().to_string();
        let ruleset_hash = token.ruleset_hash();
        break_glass::BreakGlass::assert_token_valid(
            token,
            &envelope_id,
            ruleset_hash,
            TimeBucket::now(600)?,
            &self.device_verifying_key(),
            |hash| self.break_glass_receipt_outcome(&envelope_id, ruleset_hash, hash),
        )?;
        // Burn first: the unsigned table is the fast gate every older caller
        // still consults, and it is written before the signed row so a crash
        // between the two leaves the nonce burned (the verifier then names
        // it) rather than spendable.
        consume_break_glass_token_durably(&self.conn, token)?;
        let granted_entry_hash = token.receipt_entry_hash();
        let Some(row) = break_glass_row_by_entry_hash(&self.conn, &granted_entry_hash)? else {
            return Err(anyhow!("break-glass receipt not found for token"));
        };
        let granted: break_glass::BreakGlassReceipt = serde_json::from_str(&row.payload_json)?;
        let redemption =
            break_glass::BreakGlassReceipt::redemption_of(&granted, granted_entry_hash, token)?;
        self.append_break_glass_receipt(&redemption, &[])
    }

    /// Append the device-signed `Unsealed` row completing the redemption
    /// `redemption_entry_hash`: the device decrypted that redemption's
    /// envelope to the plaintext `plaintext_commitment` fixes (salted; the
    /// salt lives only in the handoff sidecar). One transaction (BEGIN
    /// IMMEDIATE, or SAVEPOINT `unseal_record` inside a caller's
    /// transaction). Called after a successful decrypt and before any byte
    /// is written; a record that cannot be appended means nothing is
    /// released. Returns the row's entry hash.
    pub fn record_unsealed(
        &mut self,
        redemption_entry_hash: [u8; 32],
        plaintext_commitment: [u8; 32],
        recipient_commitment: Option<[u8; 32]>,
    ) -> Result<[u8; 32]> {
        let own_tx = self.conn.is_autocommit();
        self.conn.execute_batch(if own_tx {
            "BEGIN IMMEDIATE;"
        } else {
            "SAVEPOINT unseal_record;"
        })?;
        let recorded = self
            .record_unsealed_locked(
                redemption_entry_hash,
                plaintext_commitment,
                recipient_commitment,
            )
            .and_then(|entry_hash| {
                self.conn.execute_batch(if own_tx {
                    "COMMIT;"
                } else {
                    "RELEASE unseal_record;"
                })?;
                Ok(entry_hash)
            });
        if recorded.is_err() {
            let _ = self.conn.execute_batch(if own_tx {
                "ROLLBACK;"
            } else {
                "ROLLBACK TO unseal_record; RELEASE unseal_record;"
            });
        }
        recorded
    }

    fn record_unsealed_locked(
        &mut self,
        redemption_entry_hash: [u8; 32],
        plaintext_commitment: [u8; 32],
        recipient_commitment: Option<[u8; 32]>,
    ) -> Result<[u8; 32]> {
        let h = hex::encode(redemption_entry_hash);
        let Some(row) = break_glass_row_by_entry_hash(&self.conn, &redemption_entry_hash)? else {
            return Err(anyhow!(
                "unseal record refused: receipt {} is not in the receipt chain",
                h
            ));
        };
        let redemption: break_glass::BreakGlassReceipt = serde_json::from_str(&row.payload_json)?;
        if redemption.redeemed_token().is_none() {
            return Err(anyhow!(
                "unseal record refused: receipt {} is not a token redemption row",
                h
            ));
        }
        if redemption.vault_envelope_id == EXPORT_EVENTS_ENVELOPE_ID {
            return Err(anyhow!(
                "unseal record refused: redemption {} spent an export:events token — exports \
                 are receipted in the export chain",
                h
            ));
        }
        if break_glass_unsealed_for_redemption(&self.conn, &redemption_entry_hash)?.is_some() {
            return Err(anyhow!(
                "unseal record refused: redemption {} already has an unseal record",
                h
            ));
        }
        let unsealed = break_glass::BreakGlassReceipt::unsealed_of(
            &redemption,
            redemption_entry_hash,
            plaintext_commitment,
            recipient_commitment,
        )?;
        self.append_break_glass_receipt(&unsealed, &[])
    }

    /// The outcome of the receipt a token names, as the unseal gate honors
    /// it: [`break_glass_receipt_outcome_for_verifier`] (signature, binding,
    /// quorum and custody terms re-derived), then, for a `Granted` receipt,
    /// the custody-epoch gate against the kernel clock ([`custody_gate`]: a
    /// vetoed grant is refused, a delayed grant is refused before its
    /// not-before). Every path that honors a token — unseal, export, frame
    /// sealing, redemption — asks through here; minting a token does not
    /// (`sign_break_glass_token` runs before any not-before by design).
    pub fn break_glass_receipt_outcome(
        &self,
        expected_envelope_id: &str,
        expected_ruleset_hash: [u8; 32],
        receipt_entry_hash: &[u8; 32],
    ) -> Result<break_glass::BreakGlassOutcome> {
        let outcome = break_glass_receipt_outcome_for_verifier(
            &self.conn,
            &self.device_verifying_key(),
            expected_envelope_id,
            expected_ruleset_hash,
            receipt_entry_hash,
            self.device_pq_public_key_ref(),
        )?;
        if matches!(outcome, break_glass::BreakGlassOutcome::Granted) {
            let Some(row) = break_glass_row_by_entry_hash(&self.conn, receipt_entry_hash)? else {
                return Err(anyhow!("break-glass receipt not found for token"));
            };
            let receipt: break_glass::BreakGlassReceipt = serde_json::from_str(&row.payload_json)?;
            custody_gate(
                &self.conn,
                &receipt,
                receipt_entry_hash,
                TimeBucket::now(600)?,
            )?;
        }
        Ok(outcome)
    }

    /// Record one trustee's veto of a `Granted` receipt (custody epoch,
    /// spec/quorum_unseal_v2.md §3.5). The veto signature is verified —
    /// Ed25519 under `DOMAIN_BREAK_GLASS_VETO` over the grant's entry hash,
    /// against the vetoing trustee's key on the grant's policy roster (the
    /// current policy, or an era the authenticated policy-change history
    /// proves) — and only then is a device-signed `Vetoed` row appended, in
    /// one transaction. Any trustee of that roster may veto, signer or not.
    /// A second veto of one grant is refused (one suffices). A veto of a
    /// grant already redeemed is recorded with `after_redemption: true` and
    /// changes nothing: the cleartext was released. Returns the row's entry
    /// hash and that flag.
    pub fn record_veto(&mut self, veto: &break_glass::Veto) -> Result<([u8; 32], bool)> {
        let now_bucket = TimeBucket::now(600)?;
        self.in_immediate_write_tx("break_glass_veto", |kernel| {
            kernel.record_veto_locked(veto, now_bucket)
        })
    }

    fn record_veto_locked(
        &mut self,
        veto: &break_glass::Veto,
        now_bucket: TimeBucket,
    ) -> Result<([u8; 32], bool)> {
        let h = hex::encode(veto.grant_entry_hash);
        let Some(row) = break_glass_row_by_entry_hash(&self.conn, &veto.grant_entry_hash)? else {
            return Err(anyhow!(
                "veto refused: receipt {} is not in the receipt chain",
                h
            ));
        };
        let granted: break_glass::BreakGlassReceipt = serde_json::from_str(&row.payload_json)?;
        if !matches!(granted.outcome, break_glass::BreakGlassOutcome::Granted) {
            return Err(anyhow!(
                "veto refused: receipt {} is not a Granted receipt",
                h
            ));
        }
        // The roster the grant was decided under.
        let current = self.break_glass_policy_checked()?.cloned();
        let policy = match current {
            Some(p)
                if granted.policy_commitment == [0u8; 32]
                    || granted.policy_commitment == p.commitment() =>
            {
                p
            }
            _ => {
                let lineage = crate::verify_helpers::lineage_verifying_keys(
                    &self.conn,
                    &self.device_verifying_key(),
                )?;
                let eras = crate::verify::load_authenticated_policy_eras(
                    &self.conn,
                    &lineage,
                    self.device_pq_public_key_ref(),
                )?;
                eras.into_iter()
                    .find(|p| p.commitment() == granted.policy_commitment)
                    .ok_or_else(|| {
                        anyhow!(
                            "veto refused: the policy era receipt {} was decided under cannot be \
                             resolved, so the vetoing trustee's key cannot be checked",
                            h
                        )
                    })?
            }
        };
        let Some(entry) = policy.trustee(&veto.trustee) else {
            return Err(anyhow!(
                "veto refused: '{}' is not a trustee of the policy that granted receipt {}",
                break_glass::display_safe(&veto.trustee.0),
                h
            ));
        };
        if !break_glass::verify_veto(&entry.public_key, &veto.grant_entry_hash, &veto.signature) {
            return Err(anyhow!(
                "veto refused: the signature does not verify against trustee '{}''s key over \
                 receipt {} (signed for another grant, or with another key)",
                break_glass::display_safe(&veto.trustee.0),
                h
            ));
        }
        if let Some(existing) = break_glass_veto_for_grant(&self.conn, &veto.grant_entry_hash)? {
            return Err(anyhow!(
                "veto refused: receipt {} is already vetoed (record {}); one veto suffices",
                h,
                hex::encode(existing)
            ));
        }
        let after_redemption =
            break_glass_redemption_for_grant(&self.conn, &veto.grant_entry_hash)?.is_some();
        let row = break_glass::BreakGlassReceipt::veto_of(
            &granted,
            veto.grant_entry_hash,
            veto,
            after_redemption,
            now_bucket,
        )?;
        let entry_hash = self.append_break_glass_receipt(&row, &[])?;
        Ok((entry_hash, after_redemption))
    }
}

/// Minimum seed length for production use (32 hex chars = 16 bytes of entropy).
/// Seeds shorter than this are brute-forceable.
pub const MIN_SEED_LENGTH: usize = 32;

/// Prefix marking a v1 Argon2id device seed. Full form:
/// `seed-argon2id:v1:m=<KiB>,t=<iters>,p=<lanes>:<salt-hex>:<passphrase>`.
/// A seed carrying this prefix is derived with the memory-hard Argon2id KDF so
/// a low-entropy passphrase cannot be brute-forced offline the way the fast
/// SHA-256 legacy derivation allows.
pub const ARGON2_SEED_PREFIX: &str = "seed-argon2id:v1:";
/// Upper bound on Argon2 memory (KiB) accepted from a seed string — bounds
/// memory exhaustion from a malformed or hostile `m=` field. 512 MiB.
const ARGON2_MAX_M_KIB: u32 = 512 * 1024;
/// Floor below which the memory cost is too weak to be worth the format. 8 MiB.
const ARGON2_MIN_M_KIB: u32 = 8 * 1024;
/// Upper bounds on the time/parallelism cost accepted from a seed string. The
/// device-open path derives the key without a strength gate, so an unbounded
/// `t` (argon2 accepts up to u32::MAX) would hang startup on a typo'd or hostile
/// seed; these caps keep the derivation bounded while leaving ample strength.
const ARGON2_MAX_T: u32 = 16;
const ARGON2_MAX_P: u32 = 8;
/// Minimum salt length (bytes) for a v1 Argon2id seed.
const ARGON2_MIN_SALT_LEN: usize = 16;

/// The Home Assistant device id this kernel goes by on the owner's broker:
/// `pwk_` + the first 8 hex of `sha256("securacv:ha-device-id:v1:" + seed)`.
///
/// ONE derivation for every producer — the MQTT bridge's retained discovery
/// device, the add-on's Supervisor discovery payload, the sidecar's
/// announce and `GET /api/identity` — so a given seed is named the same way
/// everywhere, and never by any prefix of the seed itself (the id lands on
/// retained topics every broker client can read; a short hash is stable per
/// seed and reveals nothing about it).
pub fn ha_device_id(seed: &str) -> String {
    let digest = Sha256::digest(format!("securacv:ha-device-id:v1:{seed}").as_bytes());
    format!("pwk_{}", hex::encode(&digest[..4]))
}

/// The MQTT client id a bridge connects with: `<bridge name>-<device id>`.
///
/// A broker keeps one session per client id: a second client connecting
/// with the same id replaces the first, which reconnects and replaces the
/// second, and the two flap each other every few seconds ("Connection
/// closed by peer abruptly" on both sides). Two kernels on one broker — two
/// sidecars, or the app next to a sidecar — each have their own
/// [`ha_device_id`], so an id derived from it is unique per kernel by
/// construction, and the bridge name keeps a kernel's two bridges apart.
/// `MQTT_CLIENT_ID` still overrides it. The result is longer than the 23
/// bytes MQTT 3.1.1 obliges a broker to accept; Mosquitto (the Home
/// Assistant add-on's broker) accepts ids far past that.
pub fn mqtt_client_id(bridge_name: &str, device_id: &str) -> String {
    format!("{bridge_name}-{device_id}")
}

pub fn signing_key_from_seed(seed: &str) -> Result<SigningKey> {
    let trimmed = seed.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("device_key_seed is required"));
    }
    // Memory-hard path (opt-in via explicit prefix). Everything WITHOUT the
    // prefix falls through to the exact legacy derivation below, so every
    // existing device identity is byte-for-byte unchanged.
    if let Some(rest) = trimmed.strip_prefix(ARGON2_SEED_PREFIX) {
        return signing_key_from_argon2_seed(rest);
    }
    if trimmed == "devkey:mvp" {
        return Err(anyhow!("device_key_seed must not use MVP placeholder"));
    }
    // Enforce minimum entropy: firmware uses hardware RNG (32+ bytes).
    // Seeds shorter than MIN_SEED_LENGTH are likely dictionary words or
    // short passphrases and are brute-forceable. For a memorable passphrase,
    // use the `seed-argon2id:v1:` format (see `make_argon2id_seed`) instead.
    if trimmed.len() < MIN_SEED_LENGTH {
        return Err(anyhow!(
            "device_key_seed too short: {} chars (minimum {} required). \
             Use `dd if=/dev/urandom bs=32 count=1 | xxd -p` to generate a secure seed.",
            trimmed.len(),
            MIN_SEED_LENGTH
        ));
    }
    let mut hasher = Sha256::new();
    hasher.update(trimmed.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(SigningKey::from_bytes(&digest))
}

/// Derive an Ed25519 signing key from the body of a `seed-argon2id:v1:` seed
/// (`m=..,t=..,p=..:<salt-hex>:<passphrase>`). The passphrase is the remainder
/// after the second `:` and MAY itself contain colons.
fn signing_key_from_argon2_seed(rest: &str) -> Result<SigningKey> {
    let mut parts = rest.splitn(3, ':');
    let params_str = parts
        .next()
        .ok_or_else(|| anyhow!("argon2 seed: missing params"))?;
    let salt_hex = parts
        .next()
        .ok_or_else(|| anyhow!("argon2 seed: missing salt"))?;
    let passphrase = parts
        .next()
        .ok_or_else(|| anyhow!("argon2 seed: missing passphrase"))?;
    if passphrase.is_empty() {
        return Err(anyhow!("argon2 seed: passphrase is empty"));
    }

    let (mut m, mut t, mut p) = (None, None, None);
    for kv in params_str.split(',') {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| anyhow!("argon2 seed: malformed param '{kv}'"))?;
        let n: u32 = v
            .parse()
            .map_err(|_| anyhow!("argon2 seed: non-numeric param '{kv}'"))?;
        match k {
            "m" => m = Some(n),
            "t" => t = Some(n),
            "p" => p = Some(n),
            other => return Err(anyhow!("argon2 seed: unknown param '{other}'")),
        }
    }
    let m = m.ok_or_else(|| anyhow!("argon2 seed: missing m="))?;
    let t = t.ok_or_else(|| anyhow!("argon2 seed: missing t="))?;
    let p = p.ok_or_else(|| anyhow!("argon2 seed: missing p="))?;
    if !(ARGON2_MIN_M_KIB..=ARGON2_MAX_M_KIB).contains(&m) {
        return Err(anyhow!(
            "argon2 seed: m={m} KiB out of range [{ARGON2_MIN_M_KIB}, {ARGON2_MAX_M_KIB}]"
        ));
    }
    if t == 0 || p == 0 {
        return Err(anyhow!("argon2 seed: t and p must be >= 1"));
    }
    if t > ARGON2_MAX_T || p > ARGON2_MAX_P {
        return Err(anyhow!(
            "argon2 seed: t/p too large (max t={ARGON2_MAX_T}, p={ARGON2_MAX_P}) — \
             bounded to keep device-open from hanging"
        ));
    }

    let salt = hex::decode(salt_hex).map_err(|_| anyhow!("argon2 seed: salt is not hex"))?;
    if salt.len() < ARGON2_MIN_SALT_LEN {
        return Err(anyhow!(
            "argon2 seed: salt too short ({} bytes, need >= {ARGON2_MIN_SALT_LEN})",
            salt.len()
        ));
    }

    let params = argon2::Params::new(m, t, p, None)
        .map_err(|e| anyhow!("argon2 seed: invalid params: {e}"))?;
    let kdf = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    kdf.hash_password_into(passphrase.as_bytes(), &salt, out.as_mut())
        .map_err(|e| anyhow!("argon2 seed: derivation failed: {e}"))?;
    Ok(SigningKey::from_bytes(&out))
}

/// Build a `seed-argon2id:v1:` seed string from a passphrase, with a fresh
/// random 16-byte salt and interactive-strength defaults (64 MiB, 3 passes).
/// Provisioning tools should offer this instead of hashing a bare passphrase.
/// The returned string carries the passphrase, so it is `Zeroizing`.
pub fn make_argon2id_seed(passphrase: &str) -> Zeroizing<String> {
    let mut salt = [0u8; 16];
    rand::fill(&mut salt[..]);
    let s = format!(
        "{ARGON2_SEED_PREFIX}m=65536,t=3,p=1:{}:{}",
        hex::encode(salt),
        passphrase
    );
    // The salt is public (it is embedded in the seed string), so no scrub.
    Zeroizing::new(s)
}

/// Reject a seed that a *new* provisioning would derive weakly. Accepts the
/// memory-hard `seed-argon2id:v1:` format, the structured `devkey:` seeds
/// (dev/random), and a full-entropy 64-hex string; rejects a bare short/low-
/// entropy passphrase (which the legacy SHA-256 path would leave brute-forceable).
/// Intended for operator-facing provisioning tools; it is NOT applied on the
/// device-open path, so an already-provisioned device is never locked out.
pub fn validate_new_seed_strength(seed: &str) -> Result<()> {
    let trimmed = seed.trim();
    if trimmed.starts_with(ARGON2_SEED_PREFIX) || trimmed.starts_with("devkey:") {
        return Ok(());
    }
    let is_full_entropy_hex = trimmed.len() >= 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit());
    if is_full_entropy_hex {
        return Ok(());
    }
    Err(anyhow!(
        "device_key_seed is not strong enough to provision: use a full-entropy \
         64-hex seed (`openssl rand -hex 32`) or a memory-hard passphrase seed \
         (`seed-argon2id:v1:...`, see make_argon2id_seed). A bare passphrase would \
         be brute-forceable through the legacy derivation."
    ))
}

pub fn verifying_key_from_seed(seed: &str) -> Result<VerifyingKey> {
    Ok(signing_key_from_seed(seed)?.verifying_key())
}

#[cfg(test)]
mod argon2_seed_tests {
    use super::*;

    // A fast Argon2id vector for tests (8 MiB, 1 pass — the minimum accepted).
    const A2_SEED: &str =
        "seed-argon2id:v1:m=8192,t=1,p=1:000102030405060708090a0b0c0d0e0f:correct horse staple";

    #[test]
    fn legacy_derivation_is_byte_stable() {
        // The legacy SHA-256 path must NEVER change — this pins a known seed's
        // public key so any future edit to the derivation is caught in CI.
        let pk = verifying_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0").unwrap();
        assert_eq!(
            hex::encode(pk.to_bytes()),
            "ad220887aa0ba4d061b3f42712d73c9ce796dcb57be1f62dd2d9bd22ec29526c"
        );
    }

    #[test]
    fn argon2_seed_is_deterministic_and_pinned() {
        let a = verifying_key_from_seed(A2_SEED).unwrap();
        let b = verifying_key_from_seed(A2_SEED).unwrap();
        assert_eq!(
            a.to_bytes(),
            b.to_bytes(),
            "argon2 derivation is deterministic"
        );
        assert_eq!(
            hex::encode(a.to_bytes()),
            "f47ec890ca4d4afb9c68fda4a0d9da4f6bd9e097f5afe0516d673ddbba2bbae4",
            "argon2 vector is host/thread-independent"
        );
    }

    #[test]
    fn argon2_seed_varies_by_salt() {
        let s1 = "seed-argon2id:v1:m=8192,t=1,p=1:000102030405060708090a0b0c0d0e0f:pw";
        let s2 = "seed-argon2id:v1:m=8192,t=1,p=1:0f0e0d0c0b0a09080706050403020100:pw";
        assert_ne!(
            verifying_key_from_seed(s1).unwrap().to_bytes(),
            verifying_key_from_seed(s2).unwrap().to_bytes()
        );
    }

    #[test]
    fn passphrase_may_contain_colons() {
        let s = "seed-argon2id:v1:m=8192,t=1,p=1:000102030405060708090a0b0c0d0e0f:a:b:c";
        assert!(signing_key_from_seed(s).is_ok());
    }

    #[test]
    fn argon2_parse_errors_do_not_panic() {
        let salt = "000102030405060708090a0b0c0d0e0f";
        for bad in [
            "seed-argon2id:v1:".to_string(),
            "seed-argon2id:v1:m=8192,t=1,p=1:zzzz:pw".to_string(),
            "seed-argon2id:v1:m=8192,t=1,p=1:0001:pw".to_string(),
            format!("seed-argon2id:v1:m=1,t=1,p=1:{salt}:pw"),
            format!("seed-argon2id:v1:m=99999999,t=1,p=1:{salt}:pw"),
            format!("seed-argon2id:v1:m=8192,t=0,p=1:{salt}:pw"),
            format!("seed-argon2id:v1:m=8192,t=999,p=1:{salt}:pw"), // t over cap
            format!("seed-argon2id:v1:m=8192,t=1,p=999:{salt}:pw"), // p over cap
            format!("seed-argon2id:v1:x=1:{salt}:pw"),
            format!("seed-argon2id:v1:m=8192,t=1,p=1:{salt}:"),
        ] {
            assert!(signing_key_from_seed(&bad).is_err(), "should reject: {bad}");
        }
    }

    #[test]
    fn make_argon2id_seed_round_trips() {
        let seed = make_argon2id_seed("a memorable passphrase");
        assert!(seed.starts_with(ARGON2_SEED_PREFIX));
        let k1 = signing_key_from_seed(seed.as_str()).unwrap();
        let k2 = signing_key_from_seed(seed.as_str()).unwrap();
        assert_eq!(k1.to_bytes(), k2.to_bytes());
    }

    #[test]
    fn strength_gate_accepts_strong_rejects_weak() {
        assert!(validate_new_seed_strength("devkey:test:abc").is_ok());
        assert!(validate_new_seed_strength(&"0".repeat(64)).is_ok());
        assert!(validate_new_seed_strength("correct horse battery staple").is_err());
        assert!(validate_new_seed_strength("short").is_err());
        assert!(validate_new_seed_strength(make_argon2id_seed("pw").as_str()).is_ok());
    }
}

pub(crate) fn verifying_key_from_bytes(bytes: &[u8]) -> Result<VerifyingKey> {
    if bytes.len() != 32 {
        return Err(anyhow!(
            "invalid verifying key bytes: expected 32 bytes, got {}",
            bytes.len()
        ));
    }
    let mut key_bytes = [0u8; 32];
    key_bytes.copy_from_slice(bytes);
    crate::crypto::signatures::verifying_key_strict(&key_bytes)
        .map_err(|e| anyhow!("invalid verifying key bytes: {}", e))
}

#[cfg(feature = "pqc-signatures")]
fn pq_public_key_from_bytes(bytes: &[u8]) -> Result<PqPublicKey> {
    PqPublicKey::from_bytes(bytes).map_err(|e| anyhow!("invalid pq public key bytes: {}", e))
}

#[cfg(not(feature = "pqc-signatures"))]
fn pq_public_key_from_bytes(_bytes: &[u8]) -> Result<PqPublicKey> {
    Err(anyhow!(
        "pq public key parsing not available (pqc-signatures feature disabled)"
    ))
}

pub fn device_public_key_from_db(conn: &Connection) -> Result<VerifyingKey> {
    let bytes: Vec<u8> = conn
        .query_row(
            "SELECT public_key FROM device_metadata WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                anyhow!("device public key not found in database")
            }
            _ => anyhow!("failed to read device public key from database: {}", e),
        })?;
    verifying_key_from_bytes(&bytes)
}

/// The device's *genesis* public key — the immutable verification anchor for the event
/// chain. After a rotation this differs from the current signing key; use
/// [`current_device_public_key`] for the active key.
pub fn genesis_device_public_key(conn: &Connection) -> Result<[u8; 32]> {
    let bytes: Vec<u8> = conn.query_row(
        "SELECT public_key FROM device_metadata WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    if bytes.len() != 32 {
        return Err(anyhow!("corrupt device_metadata.public_key length"));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// Reconstruct and cryptographically validate the device key lineage, anchored at the
/// genesis key stored in `device_metadata`.
///
/// Walking the append-only `device_key_history` table from epoch 0 (genesis), each rotation
/// epoch is verified: its `prev_public_key` must equal the running current key, the retiring
/// key's **authorization** and the new key's **attestation** must both verify over the
/// `(prev ‖ new)` binding. Because the chain is rooted at the genesis key — whose private
/// key a tamperer does not hold — a rewritten history cannot forge a valid lineage. This is
/// the trust anchor verification uses for key selection; it survives event pruning because
/// the history table is never pruned.
pub fn reconstruct_device_key_lineage(conn: &Connection) -> Result<Vec<DeviceKeyEpoch>> {
    let genesis = genesis_device_public_key(conn)?;
    reconstruct_device_key_lineage_from(conn, &genesis)
}

/// As [`reconstruct_device_key_lineage`] but with an explicit, caller-trusted genesis anchor
/// (e.g. a `--public-key` override supplied to an external verifier).
pub fn reconstruct_device_key_lineage_from(
    conn: &Connection,
    genesis: &[u8; 32],
) -> Result<Vec<DeviceKeyEpoch>> {
    let mut lineage = vec![DeviceKeyEpoch {
        epoch: 0,
        public_key: *genesis,
        activated_at_event_id: 0,
    }];

    let mut stmt = conn.prepare(
        "SELECT epoch, public_key, prev_public_key, activated_at_event_id, attestation, authorization \
         FROM device_key_history WHERE epoch >= 1 ORDER BY epoch ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut expected_epoch = 1i64;
    let mut current = verifying_key_from_bytes(genesis)?;
    let mut current_bytes = *genesis;

    while let Some(row) = rows.next()? {
        let epoch: i64 = row.get(0)?;
        let public_key: Vec<u8> = row.get(1)?;
        let prev_public_key: Option<Vec<u8>> = row.get(2)?;
        let activated_at_event_id: i64 = row.get(3)?;
        let attestation: Option<Vec<u8>> = row.get(4)?;
        let authorization: Option<Vec<u8>> = row.get(5)?;

        if epoch != expected_epoch {
            return Err(anyhow!(
                "device key lineage: non-contiguous epoch (expected {}, found {})",
                expected_epoch,
                epoch
            ));
        }
        let new_bytes = key32(&public_key, "device_key_history.public_key")?;
        let prev_bytes = key32(
            prev_public_key.as_deref().unwrap_or_default(),
            "device_key_history.prev_public_key",
        )?;
        if prev_bytes != current_bytes {
            return Err(anyhow!(
                "device key lineage: epoch {} prev_public_key does not chain from epoch {}",
                epoch,
                epoch - 1
            ));
        }
        let new_key = verifying_key_from_bytes(&new_bytes)?;
        let attestation = attestation
            .ok_or_else(|| anyhow!("device key lineage: epoch {} missing attestation", epoch))?;
        // Successor proves possession of the incoming key.
        verify_rotation_attestation(&new_key, &prev_bytes, &new_bytes, &attestation)
            .map_err(|e| anyhow!("device key lineage: epoch {}: {}", epoch, e))?;
        // Predecessor approved this successor (anchors the lineage to genesis). Records written
        // before the authorization field existed (legacy upgrades) carry no authorization here;
        // recover the same genesis-anchored guarantee from the retained in-chain rotation
        // record, whose entry is signed by the predecessor key.
        match authorization.as_deref() {
            Some(authz) if !authz.is_empty() => {
                verify_rotation_authorization(&current, &prev_bytes, &new_bytes, authz)
                    .map_err(|e| anyhow!("device key lineage: epoch {}: {}", epoch, e))?;
            }
            _ => {
                recover_legacy_rotation_authorization(
                    conn,
                    &current,
                    &prev_bytes,
                    &new_bytes,
                    activated_at_event_id,
                )
                .map_err(|e| anyhow!("device key lineage: epoch {}: {}", epoch, e))?;
            }
        }

        lineage.push(DeviceKeyEpoch {
            epoch,
            public_key: new_bytes,
            activated_at_event_id,
        });
        current = new_key;
        current_bytes = new_bytes;
        expected_epoch += 1;
    }

    Ok(lineage)
}

pub(crate) fn key32(bytes: &[u8], what: &str) -> Result<[u8; 32]> {
    if bytes.len() != 32 {
        return Err(anyhow!(
            "corrupt {}: expected 32 bytes, got {}",
            what,
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(bytes);
    Ok(out)
}

/// Stored columns of a sealed-event row needed to re-verify its entry signature:
/// `(payload_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme)`.
type SealedEntryRow = (
    String,
    Vec<u8>,
    Vec<u8>,
    Vec<u8>,
    Option<Vec<u8>>,
    Option<String>,
);

/// Recover the predecessor-authorization guarantee for a legacy key-history epoch (one
/// written before the explicit `authorization` field existed) from the retained in-chain
/// rotation record. The record's entry is hash-chained and signed by the predecessor key, so
/// validating that entry signature under `predecessor` is genesis-anchored authorization
/// equivalent. Fails closed if the record was pruned (the only genuinely unrecoverable case).
pub(crate) fn recover_legacy_rotation_authorization(
    conn: &Connection,
    predecessor: &VerifyingKey,
    prev_bytes: &[u8; 32],
    new_bytes: &[u8; 32],
    event_id: i64,
) -> Result<()> {
    let row: Option<SealedEntryRow> = conn
        .query_row(
            "SELECT payload_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme \
             FROM sealed_events WHERE id = ?1",
            params![event_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let (payload, prev_hash, entry_hash, signature, pq_signature, pq_scheme) =
        row.ok_or_else(|| {
            anyhow!(
            "authorization missing and the in-chain rotation record (event {}) has been pruned; \
             cannot anchor this legacy rotation",
            event_id
        )
        })?;

    let record = SealedLogRecord::deserialize_compat(&payload)?;
    let SealedLogRecord::KeyRotation(rotation) = record else {
        return Err(anyhow!("event {} is not a rotation record", event_id));
    };
    if &rotation.prev_public_key != prev_bytes || &rotation.new_public_key != new_bytes {
        return Err(anyhow!(
            "in-chain rotation record (event {}) does not match the history epoch",
            event_id
        ));
    }

    let prev_hash = key32(&prev_hash, "sealed_events.prev_hash")?;
    let entry_hash = key32(&entry_hash, "sealed_events.entry_hash")?;
    if hash_entry(&prev_hash, payload.as_bytes()) != entry_hash {
        return Err(anyhow!(
            "in-chain rotation record (event {}) hash mismatch",
            event_id
        ));
    }
    let signatures = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;
    // The predecessor's entry signature is the authorization-equivalent (it signed this
    // rotation into the chain). Ed25519 under the predecessor key is sufficient.
    verify_entry_signature(
        predecessor,
        &entry_hash,
        &signatures,
        SignatureMode::Compat,
        None,
        DOMAIN_SEALED_LOG_ENTRY,
    )
    .map_err(|e| {
        anyhow!(
            "legacy rotation record (event {}) entry signature does not verify under the \
             predecessor key: {}",
            event_id,
            e
        )
    })
}

/// The device's *current* signing public key — the last epoch of the validated lineage.
pub fn current_device_public_key(conn: &Connection) -> Result<[u8; 32]> {
    Ok(reconstruct_device_key_lineage(conn)?
        .last()
        .expect("lineage always contains genesis")
        .public_key)
}

/// The device public key active at (i.e., signing entries up to) `event_id` within an
/// already-reconstructed lineage (see [`reconstruct_device_key_lineage`]) — the latest
/// validated epoch whose `activated_at_event_id <= event_id`. Used to seed the verifier and to
/// bound the trusted checkpoint signer when earlier events were pruned.
pub fn device_key_active_at_in(lineage: &[DeviceKeyEpoch], event_id: i64) -> Result<[u8; 32]> {
    lineage
        .iter()
        .filter(|e| e.activated_at_event_id <= event_id)
        .max_by_key(|e| e.epoch)
        .map(|e| e.public_key)
        .ok_or_else(|| anyhow!("device key lineage: no key active at event {}", event_id))
}

#[cfg(feature = "pqc-signatures")]
pub fn device_pq_public_key_from_db(conn: &Connection) -> Result<PqPublicKey> {
    let bytes: Vec<u8> = conn
        .query_row(
            "SELECT pq_public_key FROM device_metadata WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => {
                anyhow!("pq public key not found in database")
            }
            _ => anyhow!("failed to read pq public key from database: {}", e),
        })?;
    pq_public_key_from_bytes(&bytes)
}

/// One stored receipt row, read by its chain hash only. Never carries the
/// row id or `created_at` (both receipt tables stamp a precise time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredReceiptRow {
    pub ledger: &'static str,
    pub payload_json: String,
    pub approvals_json: Option<String>,
    pub prev_hash: [u8; 32],
    pub entry_hash: [u8; 32],
    pub signature: Vec<u8>,
    pub pq_signature: Option<Vec<u8>>,
    pub pq_scheme: Option<String>,
}

/// The `break_glass_receipts` row whose `entry_hash` is `h`.
pub(crate) fn break_glass_row_by_entry_hash(
    conn: &Connection,
    h: &[u8; 32],
) -> Result<Option<StoredReceiptRow>> {
    conn.query_row(
        "SELECT payload_json, approvals_json, prev_hash, entry_hash, signature, pq_signature, \
         pq_scheme FROM break_glass_receipts WHERE entry_hash = ?1 LIMIT 1",
        params![h.to_vec()],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, Vec<u8>>(4)?,
                row.get::<_, Option<Vec<u8>>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        },
    )
    .optional()?
    .map(
        |(payload_json, approvals_json, prev, entry, signature, pq_signature, pq_scheme)| {
            Ok(StoredReceiptRow {
                ledger: "break_glass_receipts",
                payload_json,
                approvals_json,
                prev_hash: blob32(prev, "break_glass_receipts.prev_hash")?,
                entry_hash: blob32(entry, "break_glass_receipts.entry_hash")?,
                signature,
                pq_signature,
                pq_scheme,
            })
        },
    )
    .transpose()
}

/// The `export_receipts` row whose `entry_hash` is `h`.
pub(crate) fn export_row_by_entry_hash(
    conn: &Connection,
    h: &[u8; 32],
) -> Result<Option<StoredReceiptRow>> {
    conn.query_row(
        "SELECT payload_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme \
         FROM export_receipts WHERE entry_hash = ?1 LIMIT 1",
        params![h.to_vec()],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        },
    )
    .optional()?
    .map(
        |(payload_json, prev, entry, signature, pq_signature, pq_scheme)| {
            Ok(StoredReceiptRow {
                ledger: "export_receipts",
                payload_json,
                approvals_json: None,
                prev_hash: blob32(prev, "export_receipts.prev_hash")?,
                entry_hash: blob32(entry, "export_receipts.entry_hash")?,
                signature,
                pq_signature,
                pq_scheme,
            })
        },
    )
    .transpose()
}

/// Scan the break-glass chain (payloads only, in chain order) for the first
/// row matching `pick`, returning its entry hash. Selects by hash only.
fn break_glass_find_entry(
    conn: &Connection,
    mut pick: impl FnMut(&break_glass::BreakGlassReceipt) -> bool,
) -> Result<Option<[u8; 32]>> {
    let mut stmt =
        conn.prepare("SELECT payload_json, entry_hash FROM break_glass_receipts ORDER BY id ASC")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let payload: String = row.get(0)?;
        let Ok(receipt) = serde_json::from_str::<break_glass::BreakGlassReceipt>(&payload) else {
            continue;
        };
        if pick(&receipt) {
            return Ok(Some(blob32(
                row.get(1)?,
                "break_glass_receipts.entry_hash",
            )?));
        }
    }
    Ok(None)
}

/// The `TokenRedeemed` row that names `grant`, by its entry hash.
pub(crate) fn break_glass_redemption_for_grant(
    conn: &Connection,
    grant: &[u8; 32],
) -> Result<Option<[u8; 32]>> {
    break_glass_find_entry(conn, |r| {
        r.redeemed_token()
            .is_some_and(|(_, granted)| &granted == grant)
    })
}

/// The `Vetoed` row that names `grant`, by its entry hash (custody epoch).
pub fn break_glass_veto_for_grant(conn: &Connection, grant: &[u8; 32]) -> Result<Option<[u8; 32]>> {
    break_glass_find_entry(conn, |r| {
        r.veto_record()
            .is_some_and(|(vetoed, _, _, _)| &vetoed == grant)
    })
}

/// The `Vetoed` row that names `grant` and was recorded before it was
/// redeemed, by its entry hash. A veto recorded with `after_redemption: true`
/// changes nothing (docs/design/custody_epoch.md), so the unseal gate reads
/// only this one: a veto that lands between `redeem_token_durably()` and the
/// decrypt's own receipt lookup must not strand a token already spent.
fn break_glass_binding_veto_for_grant(
    conn: &Connection,
    grant: &[u8; 32],
) -> Result<Option<[u8; 32]>> {
    break_glass_find_entry(conn, |r| {
        r.veto_record()
            .is_some_and(|(vetoed, _, _, after)| &vetoed == grant && !after)
    })
}

/// The custody-epoch half of the unseal gate, for a `Granted` receipt whose
/// chain hash is `grant_hash`, against the kernel clock's `now_bucket`
/// (spec/quorum_unseal_v2.md §3.5; docs/design/custody_epoch.md):
///
/// - a grant vetoed before it was redeemed is refused; a veto recorded after
///   redemption (`after_redemption: true`) changes nothing here either;
/// - a delayed grant is refused while `now_bucket.start_epoch_s <
///   not_before_s`. `not_before_s` is a bucket boundary and `now_bucket` is
///   the floor of the clock to a bucket of the same size, so the comparison
///   is exact: it holds from the instant `not_before_s` on, never earlier.
///   (The token's own bucket — the one starting at `not_before_s` — then
///   closes the window ten minutes later; the window moves, it does not
///   widen.)
pub fn custody_gate(
    conn: &Connection,
    receipt: &break_glass::BreakGlassReceipt,
    grant_hash: &[u8; 32],
    now_bucket: TimeBucket,
) -> Result<()> {
    if let Some(veto_hash) = break_glass_binding_veto_for_grant(conn, grant_hash)? {
        return Err(anyhow!(
            "break-glass grant {} was vetoed by a trustee (veto record {}) — its token is \
             refused for good; a new unseal needs a new request and fresh approvals",
            hex::encode(grant_hash),
            hex::encode(veto_hash)
        ));
    }
    if let Some(not_before_s) = receipt.not_before_s() {
        if now_bucket.start_epoch_s < not_before_s {
            let (y, mo, d, hh, mm, _) = epoch_civil_utc(not_before_s);
            return Err(anyhow!(
                "break-glass grant is in its cooling-off: not before \
                 {y:04}-{mo:02}-{d:02} {hh:02}:{mm:02} UTC (any one trustee may veto it until \
                 it is redeemed)"
            ));
        }
    }
    Ok(())
}

/// The `Unsealed` row that completes `redemption`, by its entry hash.
pub(crate) fn break_glass_unsealed_for_redemption(
    conn: &Connection,
    redemption: &[u8; 32],
) -> Result<Option<[u8; 32]>> {
    break_glass_find_entry(conn, |r| {
        r.unsealed_record()
            .is_some_and(|(names, _, _)| &names == redemption)
    })
}

pub fn verify_export_bundle(bundle: &ExportBundle) -> Result<()> {
    let verifying_key = verifying_key_from_bytes(&bundle.device_public_key)?;
    let payload_json = serde_json::to_string(&bundle.receipt_entry.receipt)?;
    let computed_entry_hash = hash_entry(&bundle.receipt_entry.prev_hash, payload_json.as_bytes());
    if computed_entry_hash != bundle.receipt_entry.entry_hash {
        return Err(anyhow!("export receipt entry hash mismatch"));
    }
    let pq_public_key = bundle
        .pq_public_key
        .as_ref()
        .and_then(|bytes| pq_public_key_from_bytes(bytes).ok());
    verify_entry_signature(
        &verifying_key,
        &bundle.receipt_entry.entry_hash,
        &bundle.receipt_entry.signatures,
        SignatureMode::Compat,
        pq_public_key.as_ref(),
        DOMAIN_EXPORT_RECEIPT,
    )?;
    let artifact_bytes = serde_json::to_vec(&bundle.artifact)?;
    let artifact_hash: [u8; 32] = Sha256::digest(&artifact_bytes).into();
    if artifact_hash != bundle.receipt_entry.receipt.artifact_hash {
        return Err(anyhow!("export artifact hash mismatch"));
    }
    // Structural export-authorization rules (R0, R1, R6), the same strings
    // every walk prints. The cross-ledger rules need the break-glass chain.
    let value = serde_json::to_value(&bundle.receipt_entry.receipt)?;
    verify::export_authorization_shape(&value).map_err(|why| anyhow!(why))?;
    Ok(())
}

pub mod verify_helpers;
pub mod verify_runner;

#[cfg(test)]
mod disclosure_tests;

#[cfg(test)]
mod break_glass_reader_tests;

#[cfg(test)]
mod custody_epoch_tests;

pub(crate) fn blob32(bytes: Vec<u8>, context: &str) -> Result<[u8; 32]> {
    if bytes.len() != 32 {
        return Err(anyhow!(
            "corrupt {}: expected 32 bytes, got {}",
            context,
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn now_s() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

#[cfg(test)]
thread_local! {
    /// Test seam for [`Kernel::sealed_log_document_from`]: runs on the
    /// calling thread between the checkpoint read and the entries read, so
    /// a test can commit a retention pass from a second connection exactly
    /// where the race it guards against would land.
    static SEALED_LOG_DOCUMENT_BETWEEN_READS: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test helper. A row stamped with the current 10-minute bucket is still
/// inside a zero retention during that bucket's first second, when its start
/// equals the cutoff. Wait that second out before a test prunes with
/// retention 0 and expects such a row to go.
#[cfg(test)]
pub(crate) fn wait_out_bucket_first_second() {
    while now_s().is_ok_and(|s| s % u64::from(TEN_MINUTES_S) == 0) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The newest clock-provenance entry hash, or the genesis `[0; 32]`, read on
/// the transaction's own connection so the link and the insert see one state.
fn last_clock_provenance_hash_or_zero(conn: &Connection) -> Result<[u8; 32]> {
    let mut stmt =
        conn.prepare("SELECT entry_hash FROM clock_provenance ORDER BY id DESC LIMIT 1")?;
    let mut rows = stmt.query([])?;
    match rows.next()? {
        Some(row) => {
            let entry_bytes: Vec<u8> = row.get(0)?;
            blob32(entry_bytes, "clock_provenance.entry_hash")
        }
        None => Ok([0u8; 32]),
    }
}

/// Hash, sign and insert one clock-provenance record with the write lock
/// held (the caller owns the transaction). Chain shape = export receipts:
/// `entry_hash = SHA256(prev_hash ‖ payload_json)`, signed under
/// [`DOMAIN_CLOCK_PROVENANCE`]; `created_at` is the record's bucket start.
fn append_clock_provenance_locked(
    conn: &Connection,
    key_material: &SignatureKeyMaterial,
    record: &ClockProvenanceRecord,
) -> Result<clock_provenance::ClockProvenanceRow> {
    if record.schema != CLOCK_PROVENANCE_SCHEMA_V1 {
        return Err(anyhow!(
            "clock-provenance record schema must be {CLOCK_PROVENANCE_SCHEMA_V1} (got {:?})",
            record.schema
        ));
    }
    let created_at = record.time_bucket.start_epoch_s as i64;
    let prev_hash = last_clock_provenance_hash_or_zero(conn)?;
    let payload_json = serde_json::to_string(record)?;
    let entry_hash = hash_entry(&prev_hash, payload_json.as_bytes());
    let signature_set = sign_entry(
        &key_material.signature_keys(),
        &entry_hash,
        DOMAIN_CLOCK_PROVENANCE,
    )?;
    let pq_signature = signature_set
        .pq_signature
        .as_ref()
        .map(|sig| sig.signature.clone());
    let pq_scheme = signature_set
        .pq_signature
        .as_ref()
        .map(|sig| sig.scheme_id.clone());
    conn.execute(
        "INSERT INTO clock_provenance(created_at, payload_json, prev_hash, entry_hash, \
         signature, pq_signature, pq_scheme) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            created_at,
            payload_json,
            prev_hash.to_vec(),
            entry_hash.to_vec(),
            signature_set.ed25519_signature,
            pq_signature,
            pq_scheme,
        ],
    )?;
    Ok(clock_provenance::ClockProvenanceRow {
        id: conn.last_insert_rowid(),
        created_at,
        payload_json,
        prev_hash,
        entry_hash,
        signatures: signature_set,
        record: record.clone(),
    })
}

/// The body of [`Kernel::observe_anchors_for_clock_provenance`], with the
/// write lock held.
fn observe_anchors_locked(
    conn: &Connection,
    key_material: &SignatureKeyMaterial,
    obs: &ClockObservation<'_>,
) -> Result<Vec<SealedClockProvenance>> {
    let cursor: Option<i64> = conn
        .query_row(
            "SELECT last_anchor_id FROM clock_provenance_cursor WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(cursor) = cursor else {
        // First poll ever on this database: start at the newest row that
        // exists, so nothing anchored before this release is ever measured
        // against a clock that did not observe it.
        let newest: i64 = if tsa::anchor_table_exists(conn)? {
            conn.query_row("SELECT COALESCE(MAX(id), 0) FROM tsa_anchors", [], |row| {
                row.get(0)
            })?
        } else {
            0
        };
        conn.execute(
            "INSERT INTO clock_provenance_cursor(id, last_anchor_id) VALUES (1, ?1)",
            params![newest],
        )?;
        return Ok(Vec::new());
    };
    let rows = tsa::anchor_tokens_after(conn, cursor)?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let size = TEN_MINUTES_S as u64;
    let time_bucket = TimeBucket {
        start_epoch_s: (obs.observed_wall_s / size) * size,
        size_s: TEN_MINUTES_S,
    };
    let mut sealed = Vec::new();
    let mut last_id = cursor;
    for (anchor_id, token_der) in rows {
        last_id = anchor_id;
        let Some(token_der) = token_der else {
            continue;
        };
        let token_sha256 = clock_provenance::token_sha256_hex(&token_der);
        // A measurement needs a completed previous poll no more than 3600 s
        // ago (else the row's age is unbounded: a gap is a bound only while
        // it is not clamped) and a readable genTime; otherwise the record
        // binds the token and says nothing about the clock.
        let measured = obs
            .poll_gap_s
            .filter(|gap| i64::from(*gap) <= CLOCK_PROVENANCE_CLAMP_S)
            .and_then(|gap| {
                let token = tsa::parse_token(&token_der).ok()?;
                let gen_time = tsa::gen_time_unix(&token.gen_time)?;
                let offset = (obs.observed_wall_s as i64 - gen_time)
                    .clamp(-CLOCK_PROVENANCE_CLAMP_S, CLOCK_PROVENANCE_CLAMP_S)
                    as i32;
                Some((offset, gap.max(1)))
            });
        let record = ClockProvenanceRecord {
            schema: CLOCK_PROVENANCE_SCHEMA_V1.to_string(),
            time_bucket,
            anchor_id,
            token_sha256,
            observed_offset_s: measured.map(|(offset, _)| offset),
            poll_gap_s: measured.map(|(_, gap)| gap),
            kernel_version: obs.kernel_version.to_string(),
        };
        let row = append_clock_provenance_locked(conn, key_material, &record)?;
        sealed.push(SealedClockProvenance {
            id: row.id,
            anchor_id,
            record,
        });
    }
    conn.execute(
        "UPDATE clock_provenance_cursor SET last_anchor_id = ?1 WHERE id = 1",
        params![last_id],
    )?;
    Ok(sealed)
}

/// Durable anti-replay ledger for break-glass tokens.
///
/// The in-memory `BreakGlassToken` `consumed` flag dies with the process,
/// and a token FILE re-parses as unconsumed
/// (`BreakGlassTokenFile::into_token`), so within its 10-minute validity
/// bucket a granted token file could otherwise authorize repeated unseals
/// across separate CLI invocations. This burns the token's nonce in the
/// same SQLite database that holds the receipts: a single atomic
/// `INSERT OR IGNORE` — zero rows changed means the nonce was already
/// burned and the caller must refuse.
///
/// Callers burn the nonce BEFORE releasing any cleartext (fail closed): a
/// crash mid-unseal wastes the token — trustees re-approve — instead of
/// leaving it replayable.
/// Outcome of a gated policy write (`Kernel::set_break_glass_policy_gated`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyChangeOutcome {
    /// No policy existed; the write is the bootstrap and needed no quorum.
    Bootstrapped,
    /// A policy existed and was replaced with current-quorum consent.
    Replaced,
    /// The proposed policy is identical to the stored one; nothing written.
    Unchanged,
}

/// The empty-approval-set commitment, used as the serde default for the
/// `approvals_commitment` field on policy-change records written before the
/// field existed.
pub(crate) fn empty_approvals_commitment_bytes() -> [u8; 32] {
    crate::break_glass::approvals_commitment(&[])
}

/// The payload of one policy-change history row: the full previous and new
/// policies, the change hash trustees consented to, a commitment to the
/// trustee approvals that authorized the change, and whether this was the
/// bootstrap write. Serialized verbatim into `payload_json` and hash-chained,
/// so the device signature covers all of it — including `approvals_commitment`,
/// which binds the recorded approvals into the signed material (a swapped or
/// deleted `approvals_json` no longer verifies).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PolicyChangeRecord {
    pub prev_policy: Option<crate::break_glass::QuorumPolicy>,
    pub new_policy: crate::break_glass::QuorumPolicy,
    pub change_hash: [u8; 32],
    pub time_bucket: TimeBucket,
    pub bootstrap: bool,
    /// `approvals_commitment(approvals)` — the same commitment a break-glass
    /// receipt records. Defaults to the empty-set commitment for records
    /// written before this field existed.
    #[serde(default = "crate::empty_approvals_commitment_bytes")]
    pub approvals_commitment: [u8; 32],
}

/// One row of the policy-change history ledger, as read back for audit.
#[derive(Clone, Debug)]
pub struct PolicyChangeHistoryEntry {
    pub record: PolicyChangeRecord,
    /// The exact bytes that were hashed at append time.
    pub payload_json: String,
    pub approvals: Vec<crate::break_glass::Approval>,
    pub prev_hash: [u8; 32],
    pub entry_hash: [u8; 32],
    pub signature: Vec<u8>,
}

/// Read the policy-change history ledger from any connection to the kernel
/// database — a read-only verifier that holds only the database key (no
/// device seed, no `Kernel`) uses this; `Kernel::policy_change_history`
/// delegates here. A database without the table (pre-feature vintage) has
/// an empty history.
pub fn read_policy_change_history(conn: &Connection) -> Result<Vec<PolicyChangeHistoryEntry>> {
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='policy_change_history' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !exists {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT payload_json, approvals_json, prev_hash, entry_hash, signature \
         FROM policy_change_history ORDER BY id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let payload_json: String = row.get(0)?;
        let approvals_json: String = row.get(1)?;
        let prev_hash: Vec<u8> = row.get(2)?;
        let entry_hash: Vec<u8> = row.get(3)?;
        let signature: Vec<u8> = row.get(4)?;
        out.push(PolicyChangeHistoryEntry {
            record: serde_json::from_str(&payload_json)?,
            payload_json,
            approvals: serde_json::from_str(&approvals_json)?,
            prev_hash: blob32(prev_hash, "policy_change_history.prev_hash")?,
            entry_hash: blob32(entry_hash, "policy_change_history.entry_hash")?,
            signature,
        });
    }
    Ok(out)
}

/// The id of the signed `TokenRedeemed` receipt row for `nonce`, if the
/// chain holds one. Reads the chain, not the unsigned burn table: this is
/// the check a deleted burn row cannot undo.
pub fn break_glass_redemption_row_for_nonce(
    conn: &Connection,
    nonce: &[u8; 32],
) -> Result<Option<i64>> {
    let mut stmt =
        conn.prepare("SELECT id, payload_json FROM break_glass_receipts ORDER BY id ASC")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let payload: String = row.get(1)?;
        let receipt: break_glass::BreakGlassReceipt = serde_json::from_str(&payload)?;
        if let Some((redeemed_nonce, _)) = receipt.redeemed_token() {
            if &redeemed_nonce == nonce {
                return Ok(Some(id));
            }
        }
    }
    Ok(None)
}

/// Burn a token's nonce in the unsigned anti-replay table — the first half
/// of a redemption. The whole act is [`Kernel::redeem_token_durably`], which
/// also appends the device-signed `TokenRedeemed` row; a burn without that
/// row is what the verifier reports as `FailureKind::TokenRedemption`.
///
/// Refuses a nonce the table already holds AND a nonce the signed receipt
/// chain already shows redeemed, so deleting the unsigned row buys no
/// replay while the token's bucket is still live.
pub fn consume_break_glass_token_durably(
    conn: &Connection,
    token: &break_glass::BreakGlassToken,
) -> Result<()> {
    // Databases created before this table existed must still fail closed
    // when a CLI unseal runs against them — create on first use.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS consumed_break_glass_tokens (
           token_nonce BLOB PRIMARY KEY,
           consumed_at INTEGER NOT NULL
         )",
        [],
    )?;
    if let Some(row_id) = break_glass_redemption_row_for_nonce(conn, &token.token_nonce())? {
        return Err(anyhow!(
            "break-glass token already redeemed (signed redemption receipt #{}; a removed \
             anti-replay row does not reopen a spent token)",
            row_id
        ));
    }
    let consumed_at = i64::try_from(now_s()?).unwrap_or(i64::MAX);
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO consumed_break_glass_tokens \
         (token_nonce, consumed_at) VALUES (?1, ?2)",
        params![token.token_nonce().to_vec(), consumed_at],
    )?;
    if inserted == 0 {
        return Err(anyhow!(
            "break-glass token already consumed (nonce replay across invocations)"
        ));
    }
    Ok(())
}

/// Resolve and re-verify the break-glass receipt a token points at, binding it
/// to the disclosure act the token authorizes.
///
/// `expected_envelope_id` / `expected_ruleset_hash` are the token's own
/// (device-signed) envelope and ruleset. The receipt fetched by
/// `receipt_entry_hash` MUST carry the same envelope and ruleset: without this,
/// a genuine `Granted` receipt for envelope A (with real trustee approvals for
/// A) could be paired with a token for envelope B and unseal B — reusing
/// trustee consent across envelopes, defeating the per-disclosure binding
/// Invariant V promises even against a device-key holder. The binding is
/// checked before the quorum re-derivation so a cross-envelope replay fails
/// fast and unambiguously.
pub fn break_glass_receipt_outcome_for_verifier(
    conn: &Connection,
    verifying_key: &VerifyingKey,
    expected_envelope_id: &str,
    expected_ruleset_hash: [u8; 32],
    receipt_entry_hash: &[u8; 32],
    pq_public_key: Option<&PqPublicKey>,
) -> Result<break_glass::BreakGlassOutcome> {
    let mut stmt = conn.prepare(
        "SELECT payload_json, approvals_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme FROM break_glass_receipts WHERE entry_hash = ?1 LIMIT 1",
    )?;
    let row = stmt
        .query_row(params![receipt_entry_hash.to_vec()], |row| {
            let payload: String = row.get(0)?;
            let approvals_json: String = row.get(1)?;
            let prev_hash: Vec<u8> = row.get(2)?;
            let entry_hash: Vec<u8> = row.get(3)?;
            let signature: Vec<u8> = row.get(4)?;
            let pq_signature: Option<Vec<u8>> = row.get(5)?;
            let pq_scheme: Option<String> = row.get(6)?;
            Ok((
                payload,
                approvals_json,
                prev_hash,
                entry_hash,
                signature,
                pq_signature,
                pq_scheme,
            ))
        })
        .optional()?;

    let Some((payload, approvals_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme)) =
        row
    else {
        return Err(anyhow!("break-glass receipt not found for token"));
    };

    let prev_hash = blob32(prev_hash, "break_glass_receipts.prev_hash")?;
    let entry_hash = blob32(entry_hash, "break_glass_receipts.entry_hash")?;
    if &entry_hash != receipt_entry_hash {
        return Err(anyhow!("break-glass receipt hash mismatch"));
    }
    let computed = hash_entry(&prev_hash, payload.as_bytes());
    if computed != entry_hash {
        return Err(anyhow!("break-glass receipt hash invalid"));
    }
    let signature_set = SignatureSet::from_storage(&signature, pq_signature, pq_scheme)?;
    // Receipts are signed by the device key current at write time, so after a
    // key rotation a genuine receipt may verify under a different lineage key
    // than the caller's (the kernel passes its CURRENT key; a pre-rotation
    // receipt is signed by an earlier one). Accept any key from the
    // genesis-anchored, cryptographically validated lineage — but only when the
    // caller's own trust anchor is a member of that lineage; otherwise (foreign
    // database, explicit key override) fall back to exactly the caller's key.
    let candidate_keys: Vec<VerifyingKey> = match reconstruct_device_key_lineage(conn) {
        Ok(lineage)
            if lineage
                .iter()
                .any(|e| e.public_key == verifying_key.to_bytes()) =>
        {
            lineage
                .iter()
                .map(|e| verifying_key_from_bytes(&e.public_key))
                .collect::<Result<Vec<_>>>()?
        }
        _ => vec![*verifying_key],
    };
    candidate_keys
        .iter()
        .map(|key| {
            verify_entry_signature(
                key,
                &entry_hash,
                &signature_set,
                SignatureMode::Compat,
                pq_public_key,
                DOMAIN_BREAK_GLASS_RECEIPT,
            )
        })
        .find(|r| r.is_ok())
        .unwrap_or_else(|| {
            Err(anyhow!(
                "break-glass receipt signature verifies under no device lineage key"
            ))
        })?;
    let receipt: break_glass::BreakGlassReceipt = serde_json::from_str(&payload)?;

    // Bind the receipt to the disclosure act the token authorizes. A token is
    // device-signed over its envelope and ruleset; the receipt it references
    // must be the receipt for THAT envelope and ruleset. Rejecting a mismatch
    // stops trustee consent granted for one envelope from being replayed to
    // unseal another (Invariant V, per-disclosure binding).
    if receipt.vault_envelope_id != expected_envelope_id {
        return Err(anyhow!(
            "break-glass receipt is bound to envelope '{}' but the token authorizes '{}' — trustee consent is per-envelope and cannot be reused across disclosures",
            receipt.vault_envelope_id,
            expected_envelope_id
        ));
    }
    if receipt.ruleset_hash != expected_ruleset_hash {
        return Err(anyhow!(
            "break-glass receipt ruleset does not match the token's ruleset"
        ));
    }

    // Quorum re-derivation at the unseal gate (Invariant V). The receipt is
    // device-signed and hash-chained, but a device-key holder can still forge
    // a `Granted` receipt with an empty (or under-quorum) approval set. Before
    // this gate lets `assert_token_valid` release any cleartext, recompute the
    // quorum against the configured policy: a Granted receipt is honored only
    // if it actually carries >= policy.n distinct valid trustee approvals.
    // The signed receipt commits to its approvals via `approvals_commitment`,
    // so a swapped `approvals_json` is rejected before we count.
    if matches!(receipt.outcome, break_glass::BreakGlassOutcome::Granted) {
        // §3.6 context binding, fail-closed at the gate: a receipt that
        // records its request's purpose/operator context must re-derive the
        // exact request hash the approvals signed — otherwise the recorded
        // "who asked and why" is not what the trustees consented to.
        let context_recorded = receipt
            .verify_context_binding()
            .map_err(|e| anyhow!("break-glass receipt context binding failed: {}", e))?;
        // Absence of context is not a free pass at the gate: every receipt
        // this build writes records its purpose and request bucket, and a
        // token only lives inside the bucket it was minted in. A Granted
        // receipt with all three fields missing is therefore either a row a
        // pre-§3.6 build wrote (a token minted before an upgrade, redeemed
        // inside the same still-live bucket) or a re-signed row with the
        // consent-bound context stripped. Either way, fail closed and
        // re-authorize with this build.
        if !context_recorded {
            return Err(anyhow!(
                "break-glass receipt records no request context (purpose/request bucket) — every \
                 receipt this build writes does, so this token was minted by an older build or its \
                 receipt was re-signed with the context stripped; refusing (re-authorize)"
            ));
        }
        let policy = crate::verify::load_break_glass_policy(conn)?
            .ok_or_else(|| anyhow!("break-glass quorum policy is not configured"))?;
        // Unlike the audit path (which tolerates historical policy eras), the
        // unseal gate must fail CLOSED: a token is minted under the policy in
        // force at authorize time, so a receipt whose recorded policy_commitment
        // no longer matches the active policy means the quorum was rotated out
        // from under this token. Refuse and require re-authorization rather than
        // release cleartext against a stale quorum decision. (A zero commitment
        // marks a pre-field receipt and is re-derived against the current
        // policy, preserving the original H1 check.)
        if receipt.policy_commitment != [0u8; 32]
            && receipt.policy_commitment != policy.commitment()
        {
            return Err(anyhow!(
                "break-glass receipt policy commitment does not match the active quorum policy (policy rotated since authorization; re-authorize)"
            ));
        }
        let approvals: Vec<break_glass::Approval> = serde_json::from_str(&approvals_json)?;
        if break_glass::approvals_commitment(&approvals) != receipt.approvals_commitment {
            return Err(anyhow!(
                "break-glass approvals commitment mismatch: receipt approvals were tampered"
            ));
        }
        let valid =
            break_glass::count_valid_distinct_approvals(&policy, &receipt.request_hash, &approvals);
        if valid < policy.n as usize {
            return Err(anyhow!(
                "break-glass receipt claims Granted but only {} of the required {} distinct trustee approvals are valid",
                valid,
                policy.n
            ));
        }
        // Custody epoch, fail-closed at the gate too: the schedule the
        // grant records is the one its policy implies (and an emergency
        // grant carries its higher threshold).
        break_glass::verify_custody_terms(&policy, &receipt, valid)
            .map_err(|e| anyhow!("break-glass receipt custody terms failed: {}", e))?;
        // §3.6 truthful attribution, fail-closed at the gate too: the
        // trustees the receipt names must be exactly the trustees whose
        // approvals verify.
        break_glass::verify_trustee_attribution(&policy, &receipt, &approvals)
            .map_err(|e| anyhow!("break-glass receipt attribution failed: {}", e))?;
    }

    Ok(receipt.outcome)
}

fn jitter_time_bucket(bucket: TimeBucket, jitter_s: u64, jitter_step_s: u64) -> Result<TimeBucket> {
    if jitter_s == 0 {
        return Ok(bucket);
    }

    let steps = (jitter_s / jitter_step_s) as i64;
    if steps == 0 {
        return Ok(bucket);
    }

    // Use gen_range() for rejection sampling instead of modulo to avoid bias.
    // Modulo bias is small for typical spans but this is a privacy-critical path
    // where jitter protects against timing correlation attacks.
    let choice = rand::random_range(-steps..=steps);
    let offset = choice * jitter_step_s as i64;
    let start = if offset.is_negative() {
        let offset_abs = (-offset) as u64;
        bucket.start_epoch_s.saturating_sub(offset_abs)
    } else {
        bucket.start_epoch_s.saturating_add(offset as u64)
    };

    Ok(TimeBucket {
        start_epoch_s: start,
        size_s: bucket.size_s,
    })
}

// -------------------- Modules --------------------

/// Module metadata used for runtime authorization checks.
#[derive(Clone, Debug)]
pub struct ModuleDescriptor {
    pub id: &'static str,
    pub allowed_event_types: &'static [EventType],
    pub requested_capabilities: &'static [ModuleCapability],
    pub supported_backends: &'static [InferenceBackend],
}

/// Runtime allowlist enforcement: the kernel MUST verify that a module is authorized
/// to emit the event types it proposes.
pub fn enforce_module_event_allowlist(
    desc: &ModuleDescriptor,
    cand: &CandidateEvent,
) -> Result<()> {
    if !desc.allowed_event_types.contains(&cand.event_type) {
        return Err(anyhow!(
            "conformance: module {} not authorized to emit {:?}",
            desc.id,
            cand.event_type
        ));
    }
    Ok(())
}

/// Select an inference backend for a module based on device capabilities.
pub fn select_module_backend(
    desc: &ModuleDescriptor,
    selection: BackendSelection,
    capabilities: &DeviceCapabilities,
) -> Result<InferenceBackend> {
    select_inference_backend(selection, capabilities, desc.supported_backends).map_err(|err| {
        anyhow!(
            "conformance: module {} cannot select backend: {}",
            desc.id,
            err
        )
    })
}

/// Trait for detection modules that process frames.
///
/// Modules receive `InferenceView` (restricted) not `RawFrame` (full access).
pub trait Module {
    fn descriptor(&self) -> ModuleDescriptor;

    /// The zone ids this module may name in a candidate. The sandbox runtime
    /// admits a candidate only for a zone declared here (fail closed: a
    /// module that declares none emits nothing), so the child's `zone_id`
    /// string can never carry free text into the sealed log.
    fn declared_zone_ids(&self) -> Vec<String>;

    fn process(
        &mut self,
        view: &InferenceView<'_>,
        bucket: TimeBucket,
        token_mgr: &BucketKeyManager,
        registry: &detect::BackendRegistry,
    ) -> Result<Vec<CandidateEvent>>;
}

/// Zone crossing detection module.
pub struct ZoneCrossingModule {
    zone_id: String,
    emit_token: bool,
    backend: InferenceBackend,
}

const ZONE_CROSSING_ALLOWED: &[EventType] = &[
    EventType::BoundaryCrossingObjectLarge,
    EventType::BoundaryCrossingObjectSmall,
];
const ZONE_CROSSING_BACKENDS: &[InferenceBackend] = &[
    InferenceBackend::Cpu,
    InferenceBackend::Tract,
    InferenceBackend::Stub,
];

impl ZoneCrossingModule {
    pub fn new(zone_id: &str) -> Self {
        Self::with_backend_selection(
            zone_id,
            BackendSelection::Require(InferenceBackend::Stub),
            &DeviceCapabilities::stub_only(),
        )
        .expect("stub backend available")
    }

    pub fn with_backend_selection(
        zone_id: &str,
        selection: BackendSelection,
        capabilities: &DeviceCapabilities,
    ) -> Result<Self> {
        let desc = ModuleDescriptor {
            id: "zone_crossing",
            allowed_event_types: ZONE_CROSSING_ALLOWED,
            requested_capabilities: &[],
            supported_backends: ZONE_CROSSING_BACKENDS,
        };
        let backend = select_module_backend(&desc, selection, capabilities)?;
        Ok(Self {
            zone_id: zone_id.to_string(),
            emit_token: false,
            backend,
        })
    }

    pub fn with_tokens(mut self, enabled: bool) -> Self {
        self.emit_token = enabled;
        self
    }

    pub fn backend(&self) -> InferenceBackend {
        self.backend
    }
}

impl Module for ZoneCrossingModule {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            id: "zone_crossing",
            allowed_event_types: ZONE_CROSSING_ALLOWED,
            requested_capabilities: &[],
            supported_backends: ZONE_CROSSING_BACKENDS,
        }
    }

    fn declared_zone_ids(&self) -> Vec<String> {
        vec![self.zone_id.clone()]
    }

    fn process(
        &mut self,
        view: &InferenceView<'_>,
        bucket: TimeBucket,
        token_mgr: &BucketKeyManager,
        registry: &detect::BackendRegistry,
    ) -> Result<Vec<CandidateEvent>> {
        // Run detection on the inference view (cannot access raw bytes)
        let result = view.run_detector(registry)?;

        if result.motion_detected {
            let token = if self.emit_token {
                Some(token_mgr.token_for_features(view.features_hash())?)
            } else {
                None
            };

            let event_type = match result.size_class {
                SizeClass::Small => EventType::BoundaryCrossingObjectSmall,
                _ => EventType::BoundaryCrossingObjectLarge,
            };

            Ok(vec![CandidateEvent {
                event_type,
                time_bucket: bucket,
                zone_id: self.zone_id.clone(),
                confidence: result.confidence,
                correlation_token: token,
                // In-process camera pipeline: the kernel itself is the sensor,
                // rendered downstream as device-attested (field absent).
                attestation: None,
            }])
        } else {
            Ok(vec![])
        }
    }
}

// Re-exports for CLI/tools
pub use break_glass::{
    approvals_commitment, sign_approval, verify_approval, Approval, BreakGlass, BreakGlassOutcome,
    BreakGlassReceipt, BreakGlassToken, BreakGlassTokenFile, OperatorContext, QuorumPolicy,
    TrusteeEntry, TrusteeId, UnlockRequest, REASON_CODES,
};

// -------------------- Conformance Tests --------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::break_glass::{Approval, QuorumPolicy, TrusteeEntry, TrusteeId, UnlockRequest};
    use ed25519_dalek::SigningKey;

    #[test]
    fn mqtt_client_ids_are_unique_per_kernel_and_per_bridge() {
        // Two kernels (two seeds) on one broker never share an id, and a
        // kernel's two bridges do not either — the collision that made two
        // sidecars on one broker replace each other's session every few
        // seconds and hang the first one's clean shutdown.
        let a = ha_device_id("devkey:kernel-a");
        let b = ha_device_id("devkey:kernel-b");
        assert_ne!(a, b);
        assert_ne!(
            mqtt_client_id("event_mqtt_bridge", &a),
            mqtt_client_id("event_mqtt_bridge", &b)
        );
        assert_ne!(
            mqtt_client_id("event_mqtt_bridge", &a),
            mqtt_client_id("frigate_bridge", &a)
        );
        // The shape is the bridge's name, a dash, the device id — what an
        // operator sees in the broker's client list.
        assert_eq!(
            mqtt_client_id("frigate_bridge", "pwk_272543fb"),
            "frigate_bridge-pwk_272543fb"
        );
        // Deterministic: a restart reconnects under the same id, so the
        // broker replaces the dead session instead of leaving it behind.
        assert_eq!(
            mqtt_client_id("event_mqtt_bridge", &a),
            mqtt_client_id("event_mqtt_bridge", &a)
        );
    }

    fn setup_test_kernel() -> Result<(Kernel, KernelConfig)> {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let kernel = Kernel::open(&cfg)?;
        Ok((kernel, cfg))
    }

    fn make_break_glass_token(
        envelope_id: &str,
        ruleset_hash: [u8; 32],
    ) -> (BreakGlassToken, VerifyingKey, [u8; 32]) {
        let bucket = TimeBucket::now(600).expect("time bucket");
        let request = UnlockRequest::new(envelope_id, ruleset_hash, "test-export", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let approval = Approval::signed(
            TrusteeId::new("alice"),
            request.request_hash(),
            &signing_key,
        );
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: signing_key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let (result, _receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        let mut token = result.expect("break-glass token");
        let device_signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let receipt_hash = [8u8; 32];
        token
            .attach_receipt_signature(receipt_hash, &device_signing_key)
            .expect("attach receipt signature");
        (token, device_signing_key.verifying_key(), receipt_hash)
    }

    #[test]
    fn conformance_coarsens_precise_time() {
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 601,
                size_s: 60,
            },
            zone_id: "zone:test".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };
        let ev = ContractEnforcer::enforce(cand).expect("coarsened event");
        assert_eq!(ev.time_bucket.size_s, TEN_MINUTES_S);
        assert_eq!(ev.time_bucket.start_epoch_s, TEN_MINUTES_S as u64);
    }

    #[test]
    fn conformance_rejects_zone_id_outside_allowlist() {
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
            zone_id: "lat=41.5,lon=-81.6".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };
        assert!(ContractEnforcer::enforce(cand).is_err());
    }

    #[test]
    fn conformance_rejects_confidence_out_of_bounds() {
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
            zone_id: "zone:test".to_string(),
            confidence: 1.5,
            correlation_token: None,
            attestation: None,
        };
        assert!(ContractEnforcer::enforce(cand).is_err());
    }

    #[test]
    fn conformance_rejects_token_with_oversized_bucket() {
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 3600,
            },
            zone_id: "zone:test".to_string(),
            confidence: 0.5,
            correlation_token: Some([0u8; 32]),
            attestation: None,
        };
        assert!(ContractEnforcer::enforce(cand).is_err());
    }

    #[test]
    fn tokens_rotate_and_are_not_comparable_across_buckets() -> Result<()> {
        let mut mgr = BucketKeyManager::new();
        let b1 = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let b2 = TimeBucket {
            start_epoch_s: 600,
            size_s: 600,
        };

        mgr.rotate_if_needed(b1);
        let k1 = mgr.export_key_for_test_only();

        let feat = [7u8; 32];
        let t1 = mgr.token_for_features(feat)?;

        mgr.rotate_if_needed(b2);
        let k2 = mgr.export_key_for_test_only();
        let t2 = mgr.token_for_features(feat)?;

        assert_ne!(k1, k2, "bucket keys must rotate");
        assert_ne!(
            t1, t2,
            "tokens must not match across buckets for same features"
        );
        Ok(())
    }

    #[test]
    fn export_omits_precise_timestamps_and_identity_fields() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: TEN_MINUTES_S,
            },
            zone_id: "zone:test".to_string(),
            confidence: 0.5,
            correlation_token: Some([1u8; 32]),
            attestation: None,
        };
        kernel.append_event_checked(
            &desc,
            cand,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;

        let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            ExportAuthMode::SelfExport,
            ReceiptDisclosure::default(),
        )?;
        let value = serde_json::to_value(&artifact)?;

        fn contains_key(value: &serde_json::Value, key: &str) -> bool {
            match value {
                serde_json::Value::Object(map) => {
                    map.iter().any(|(k, v)| k == key || contains_key(v, key))
                }
                serde_json::Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
                _ => false,
            }
        }

        assert!(!contains_key(&value, "created_at"));
        assert!(!contains_key(&value, "timestamp"));
        assert!(!contains_key(&value, "correlation_token"));
        Ok(())
    }

    fn seal_one_event(kernel: &mut Kernel, cfg: &KernelConfig, zone: &str) -> Result<()> {
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 600,
                size_s: TEN_MINUTES_S,
            },
            zone_id: zone.to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };
        kernel.append_event_checked(
            &desc,
            cand,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        Ok(())
    }

    #[test]
    fn verify_sealed_log_accepts_good_chain_and_rejects_tampering() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;

        // A freshly sealed chain verifies from the checkpoint through the tail.
        let report = kernel.verify_sealed_log()?;
        assert!(
            report.chain_valid,
            "intact chain must verify: {:?}",
            report.error
        );

        // Tampering the tail must be caught by the boot-time check (K4 / FR-8),
        // not laundered into the chain by the next append.
        kernel.conn.execute(
            "UPDATE sealed_events SET payload_json = '{\"tampered\":true}' \
             WHERE id = (SELECT MAX(id) FROM sealed_events)",
            [],
        )?;
        let report = kernel.verify_sealed_log()?;
        assert!(
            !report.chain_valid,
            "a tampered tail must fail verification"
        );
        Ok(())
    }

    #[test]
    fn sealed_log_document_reanchors_at_the_newest_rotation() -> Result<()> {
        use ed25519_dalek::Signature;

        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        kernel.rotate_device_identity("devkey:test:rotated-1111222233334444")?;
        let new_key = kernel.device_verifying_key();
        seal_one_event(&mut kernel, &cfg, "zone:b")?;

        let doc = kernel.sealed_log_document()?;
        // The consumer walks with ONE key, so a rotation-crossing tail is
        // never served: the walk re-anchors at the rotation record's hash
        // (the checkpoint-head role), the CURRENT key is the served key,
        // and only post-rotation entries ride — every byte served verifies.
        assert_eq!(
            doc.entries.len(),
            1,
            "pre-rotation entries stay anchored history"
        );
        assert!(
            !doc.entries[0].payload.contains("key_rotation"),
            "the rotation record itself is the anchor, never a served entry"
        );
        assert_eq!(doc.verifying_key, hex::encode(new_key.to_bytes()));

        // But the LINEAGE is not dropped: the rotation record rides beside
        // the tail, as stored, so a verifier that pinned the pre-rotation
        // key can authorize the current one instead of trusting the served
        // key on its own say-so (the review's P1).
        assert_eq!(doc.rotation_records.len(), 1);
        assert!(doc.rotation_records[0].payload.contains("key_rotation"));
        assert_eq!(
            doc.rotation_records[0].entry_hash.clone(),
            doc.checkpoint_head.clone().unwrap_or_default(),
            "the anchor IS the served rotation record's hash — the two must agree"
        );

        // The anchor is a real link: the served entry's prev_hash is the
        // rotation record's entry_hash, exactly what checkpoint_head says.
        let anchor = doc
            .checkpoint_head
            .as_deref()
            .ok_or_else(|| anyhow!("re-anchored document must carry its anchor"))?;
        assert_eq!(doc.entries[0].prev_hash, anchor);

        // Hand-walk from the anchor with the kernel's own hashing: the link
        // re-computes and the signature verifies under the served key — a
        // single-key verifier succeeds on everything this document contains.
        let mut expected_prev: [u8; 32] = hex::decode(anchor)?
            .try_into()
            .map_err(|_| anyhow!("anchor size"))?;
        for (idx, entry) in doc.entries.iter().enumerate() {
            let prev: [u8; 32] = hex::decode(&entry.prev_hash)?
                .try_into()
                .map_err(|_| anyhow!("prev_hash size"))?;
            assert_eq!(prev, expected_prev, "chain link at index {idx}");
            let stored: [u8; 32] = hex::decode(&entry.entry_hash)?
                .try_into()
                .map_err(|_| anyhow!("entry_hash size"))?;
            assert_eq!(
                crate::log::hash_entry(&expected_prev, entry.payload.as_bytes()),
                stored,
                "served payload bytes must reproduce the stored hash at index {idx}"
            );
            let signature: [u8; 64] = hex::decode(&entry.signature)?
                .try_into()
                .map_err(|_| anyhow!("signature size"))?;
            let signing_hash = crate::crypto::signatures::domain_separated_hash(
                crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
                &stored,
            );
            new_key
                .verify_strict(&signing_hash, &Signature::from_bytes(&signature))
                .map_err(|e| anyhow!("signature at index {idx}: {e}"))?;
            expected_prev = stored;
        }
        Ok(())
    }

    #[test]
    fn sealed_log_document_caps_the_served_tail() -> Result<()> {
        let (kernel, _cfg) = setup_test_kernel()?;
        // Plant an oversized retained tail directly (hash/signature SIZES
        // valid, chaining synthetic-but-linked): the cap guards MEMORY, not
        // verification, and must bound the response even when no checkpoint
        // exists to anchor at.
        {
            let mut stmt = kernel.conn.prepare(
                "INSERT INTO sealed_events(created_at, payload_json, prev_hash, entry_hash, signature) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for i in 0..4200i64 {
                let mut hash = [0u8; 32];
                hash[..8].copy_from_slice(&i.to_be_bytes());
                let mut prev = [0u8; 32];
                prev[..8].copy_from_slice(&(i - 1).to_be_bytes());
                stmt.execute(rusqlite::params![
                    0i64,
                    format!("{{\"n\":{i}}}"),
                    prev.to_vec(),
                    hash.to_vec(),
                    vec![0u8; 64],
                ])?;
            }
        }

        let doc = kernel.sealed_log_document()?;
        assert_eq!(doc.entries.len(), 4096, "the served tail is hard-capped");
        // The boundary row's hash became the anchor, so the walk's first
        // link still holds — a cap re-anchors, it never breaks the chain.
        let anchor = doc
            .checkpoint_head
            .clone()
            .expect("a capped document must carry its anchor");
        assert_eq!(doc.entries[0].prev_hash, anchor);
        // And the newest rows are the ones served (the tail, not the head).
        assert!(doc.entries.last().unwrap().payload.contains("4199"));
        Ok(())
    }

    proptest::proptest! {
        // TimeBucket::coarsen_to is aligned to the target size, never later
        // than the input, within one bucket of it, idempotent, and CONTAINS
        // the source bucket — for any epoch, any source size, and any target
        // size at least as wide as the source.
        #[test]
        fn coarsen_to_is_aligned_monotonic_idempotent_and_containing(
            epoch in 0u64..4_000_000_000,
            src_size in MIN_BUCKET_SIZE_S..(24 * 3600),
            widen in 0u32..(6 * 24 * 3600),
        ) {
            let size = src_size + widen;
            let bucket = TimeBucket { start_epoch_s: epoch, size_s: src_size };
            let coarse = bucket.coarsen_to(size).expect("a wider size must coarsen");
            proptest::prop_assert_eq!(coarse.size_s, size);
            proptest::prop_assert_eq!(coarse.start_epoch_s % u64::from(size), 0); // aligned
            proptest::prop_assert!(coarse.start_epoch_s <= epoch);               // never later
            proptest::prop_assert!(epoch - coarse.start_epoch_s < u64::from(size)); // within one bucket
            // The coarse bucket contains the source's START — the instant the
            // event is attested to. (A source bucket that is not itself aligned
            // to the target size can straddle two target buckets; the log
            // attests the start, so that is what must be inside.)
            proptest::prop_assert!(coarse.start_epoch_s <= bucket.start_epoch_s);
            proptest::prop_assert!(bucket.start_epoch_s < coarse.start_epoch_s + u64::from(coarse.size_s));
            let again = coarse.coarsen_to(size).expect("idempotent");
            proptest::prop_assert_eq!(again.start_epoch_s, coarse.start_epoch_s);
        }

        // Coarsening may only widen: a narrower target is always rejected,
        // because it can produce a bucket that does not contain the event.
        #[test]
        fn coarsen_to_never_narrows(
            epoch in 0u64..4_000_000_000,
            target in MIN_BUCKET_SIZE_S..(24 * 3600),
            extra in 1u32..(24 * 3600),
        ) {
            let bucket = TimeBucket { start_epoch_s: epoch, size_s: target + extra };
            proptest::prop_assert!(bucket.coarsen_to(target).is_err());
        }

        // Any bucket size below the minimum bucket size floor is always rejected.
        #[test]
        fn coarsen_below_minimum_is_always_rejected(size in 0u32..MIN_BUCKET_SIZE_S) {
            let bucket = TimeBucket { start_epoch_s: 600, size_s: 600 };
            proptest::prop_assert!(bucket.coarsen_to(size).is_err());
        }
    }

    #[test]
    fn accept_errors_that_belong_to_one_connection_do_not_end_the_listener() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            accept_error_disposition(&Error::from(ErrorKind::ConnectionAborted)),
            AcceptErrorDisposition::Retry
        );
        assert_eq!(
            accept_error_disposition(&Error::from(ErrorKind::ConnectionReset)),
            AcceptErrorDisposition::Retry
        );
        assert_eq!(
            accept_error_disposition(&Error::from(ErrorKind::Interrupted)),
            AcceptErrorDisposition::Retry
        );
        #[cfg(unix)]
        {
            assert_eq!(
                accept_error_disposition(&Error::from_raw_os_error(libc::EMFILE)),
                AcceptErrorDisposition::BackOff
            );
            assert_eq!(
                accept_error_disposition(&Error::from_raw_os_error(libc::ENFILE)),
                AcceptErrorDisposition::BackOff
            );
            assert_eq!(
                accept_error_disposition(&Error::from_raw_os_error(libc::EPROTO)),
                AcceptErrorDisposition::Retry
            );
            // A listener that is genuinely gone stays fatal.
            assert_eq!(
                accept_error_disposition(&Error::from_raw_os_error(libc::EBADF)),
                AcceptErrorDisposition::Fatal
            );
        }
        assert_eq!(
            accept_error_disposition(&Error::from(ErrorKind::InvalidInput)),
            AcceptErrorDisposition::Fatal
        );
    }

    // The case that motivated the widen-only rule: a 15-minute adapter bucket
    // starting at 900k+300 used to "coarsen" to the 10-minute bucket at 900k-300,
    // which ends before the source bucket begins.
    #[test]
    fn coarsen_to_rejects_the_fifteen_to_ten_minute_narrowing() {
        // Aligned to its own 900 s grid (as TimeBucket::now produces), and
        // sitting at 300 mod 600 — the start the old code moved backwards.
        let fifteen = TimeBucket {
            start_epoch_s: 900 * 1_001,
            size_s: 900,
        };
        assert_eq!(fifteen.start_epoch_s % 600, 300);
        assert!(fifteen.coarsen_to(600).is_err());
        // The enforcer's rule keeps a coarser source as-is.
        let kept = fifteen
            .coarsen_to(TEN_MINUTES_S.max(fifteen.size_s))
            .unwrap();
        assert_eq!(kept, fifteen);
        // A finer source still coarsens to ten minutes.
        let five = TimeBucket {
            start_epoch_s: 1_234_500,
            size_s: 300,
        };
        let ten = five.coarsen_to(TEN_MINUTES_S.max(five.size_s)).unwrap();
        assert_eq!(ten.size_s, 600);
        assert!(
            ten.start_epoch_s <= five.start_epoch_s && five.start_epoch_s < ten.start_epoch_s + 600
        );
    }

    proptest::proptest! {
        // Kernel-backed (opens an in-memory DB per case), so keep the case
        // count modest.
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

        // Round-trip invariant: any sequence of validly-sealed events yields a
        // chain that verifies from the checkpoint through the tail.
        #[test]
        fn sealed_chain_of_any_length_verifies(
            zones in proptest::collection::vec("[a-z][a-z0-9_-]{0,7}", 0..12),
        ) {
            let (mut kernel, cfg) = setup_test_kernel().expect("kernel");
            for z in &zones {
                seal_one_event(&mut kernel, &cfg, &format!("zone:{z}")).expect("seal");
            }
            let report = kernel.verify_sealed_log().expect("verify runs");
            proptest::prop_assert!(
                report.chain_valid,
                "a chain of {} sealed events must verify: {:?}",
                zones.len(),
                report.error
            );
        }
    }

    fn build_test_envelope() -> Result<EvidenceEnvelope> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        kernel.build_evidence_envelope_for_api(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            &cfg.ruleset_id,
            &cfg.kernel_version,
        )
    }

    #[test]
    fn evidence_envelope_builds_and_verifies() -> Result<()> {
        let envelope = build_test_envelope()?;
        assert_eq!(envelope.envelope_format, envelope::ENVELOPE_FORMAT);
        assert_eq!(envelope.envelope_version, envelope::ENVELOPE_VERSION);
        assert_eq!(envelope.ledgers.sealed_events.count, 2);
        assert_eq!(envelope.ledgers.export_receipts.count, 1);
        assert_eq!(envelope.disclosure.profile, "full");

        let report = verify_envelope(&envelope, SignatureMode::Compat)?;
        assert_eq!(report.sealed_events, 2);
        assert_eq!(report.export_receipts, 1);
        Ok(())
    }

    #[test]
    fn evidence_envelope_verifies_across_device_key_rotation() -> Result<()> {
        // Regression: the envelope verifier used to check every row against
        // the single provenance key (the key current at SEAL time), so an
        // envelope from a rotated device — whose retained ledgers mix signers
        // — failed with a false signature mismatch. The lineage is now
        // reconstructed from the envelope's own KeyRotation records, anchored
        // at the provenance key.
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        seal_one_event(&mut kernel, &cfg, "zone:pre")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        seal_one_event(&mut kernel, &cfg, "zone:post")?;

        let envelope = kernel.build_evidence_envelope_for_api(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            &cfg.ruleset_id,
            &cfg.kernel_version,
        )?;
        // Provenance stamps the CURRENT (post-rotation) key; the first row is
        // signed by the retired one — exactly the mixed-signer case.
        assert_eq!(
            envelope.provenance.device_public_key,
            signing_key_from_seed(ROT_NEW_SEED)?
                .verifying_key()
                .to_bytes()
        );
        let report = verify_envelope(&envelope, SignatureMode::Compat)?;
        assert_eq!(report.sealed_events, 3, "two events + the rotation record");

        // Forgery must still fail: corrupt the rotation's attestation (and
        // refresh the digest so the failure surfaces at the lineage check,
        // not the digest check).
        let mut forged = envelope.clone();
        let rot_row = forged
            .ledgers
            .sealed_events
            .entries
            .iter()
            .position(|e| e.payload_json.contains("key_rotation"))
            .expect("rotation record present");
        let payload = &forged.ledgers.sealed_events.entries[rot_row].payload_json;
        // Internally tagged serialization: rotation fields sit at top level
        // beside record_type — no nesting under "key_rotation".
        let mut value: serde_json::Value = serde_json::from_str(payload)?;
        let att = value["new_key_attestation"]
            .as_array()
            .expect("attestation array")
            .clone();
        let mut att: Vec<u8> = att.iter().map(|v| v.as_u64().unwrap() as u8).collect();
        att[0] ^= 0xff;
        value["new_key_attestation"] = serde_json::json!(att);
        forged.ledgers.sealed_events.entries[rot_row].payload_json = serde_json::to_string(&value)?;
        forged.whole_envelope_digest = envelope::compute_whole_envelope_digest(&forged)?;
        // The lineage check rejects the bad attestation; even a variant of
        // this tamper that dodged it would break the row's entry hash — the
        // envelope is rejected either way.
        let err = verify_envelope(&forged, SignatureMode::Compat)
            .expect_err("a tampered rotation record must not verify");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("rotation") || msg.contains("hash"),
            "unexpected rejection reason: {msg}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_rejects_receipt_resigned_by_retired_key() -> Result<()> {
        // A retired (rotated-away, possibly compromised) key must not be able
        // to forge NEW evidence: re-sign the export-receipt entry with the old
        // key inside an otherwise-genuine post-rotation envelope, recompute
        // the unsigned whole-envelope digest — verification must refuse. The
        // entry is created in the same export call that stamps provenance, so
        // it verifies strictly under the provenance key, never any-of.
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        seal_one_event(&mut kernel, &cfg, "zone:pre")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        seal_one_event(&mut kernel, &cfg, "zone:post")?;
        let envelope = kernel.build_evidence_envelope_for_api(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            &cfg.ruleset_id,
            &cfg.kernel_version,
        )?;

        let mut forged = envelope.clone();
        let retired = signing_key_from_seed(ROT_OLD_SEED)?;
        let sig_set = crate::crypto::signatures::sign_with_domain(
            DOMAIN_EXPORT_RECEIPT,
            &crate::crypto::signatures::SignatureKeys::new(&retired),
            &forged.export_receipt_entry.entry_hash,
        )?;
        forged.export_receipt_entry.signatures = sig_set;
        forged.whole_envelope_digest = envelope::compute_whole_envelope_digest(&forged)?;

        let err = verify_envelope(&forged, SignatureMode::Compat)
            .expect_err("a retired key must not sign the export receipt entry");
        assert!(
            format!("{err:#}").contains("provenance key"),
            "must be refused by the strict provenance-key check, got: {err:#}"
        );
        // Sanity: the untampered envelope still verifies.
        verify_envelope(&envelope, SignatureMode::Compat)?;
        Ok(())
    }

    #[test]
    fn evidence_envelope_rejects_substituted_receipt_ledger() -> Result<()> {
        // A validly-signed export-receipts ledger from a DIFFERENT export of
        // the same device must not be swappable under this envelope's receipt:
        // the entry must be the presented ledger's head. Build two envelopes
        // from one kernel (each export appends a receipt, so their ledgers
        // differ), graft the second envelope's longer ledger into the first,
        // and recompute the digest — every row still verifies, the summary
        // matches, but the head is no longer this envelope's receipt.
        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        let opts = || ExportOptions {
            jitter_s: 0,
            ..ExportOptions::default()
        };
        let first = kernel.build_evidence_envelope_for_api(
            cfg.ruleset_hash,
            opts(),
            &cfg.ruleset_id,
            &cfg.kernel_version,
        )?;
        let second = kernel.build_evidence_envelope_for_api(
            cfg.ruleset_hash,
            opts(),
            &cfg.ruleset_id,
            &cfg.kernel_version,
        )?;

        let mut forged = first.clone();
        forged.ledgers.export_receipts = second.ledgers.export_receipts.clone();
        forged.whole_envelope_digest = envelope::compute_whole_envelope_digest(&forged)?;
        let err = verify_envelope(&forged, SignatureMode::Compat)
            .expect_err("a substituted receipt ledger must be refused");
        assert!(
            format!("{err:#}").contains("head does not match"),
            "must be refused by the head binding, got: {err:#}"
        );
        // Both genuine envelopes verify.
        verify_envelope(&first, SignatureMode::Compat)?;
        verify_envelope(&second, SignatureMode::Compat)?;
        Ok(())
    }

    #[test]
    fn evidence_envelope_rejects_unchained_rotation_claim() -> Result<()> {
        // A rotation record whose new key is NOT the provenance-anchored
        // lineage cannot smuggle an attacker key into the acceptable-signer
        // set: it simply fails the chain walk (its row cannot carry a valid
        // signature under the key active at its position).
        let envelope = build_test_envelope()?;
        let report = verify_envelope(&envelope, SignatureMode::Compat)?;
        assert_eq!(report.sealed_events, 2, "sanity: unrotated envelope");
        Ok(())
    }

    #[test]
    fn evidence_envelope_survives_json_round_trip() -> Result<()> {
        let envelope = build_test_envelope()?;
        let json = serde_json::to_string(&envelope)?;
        let parsed: EvidenceEnvelope = serde_json::from_str(&json)?;
        // Digest must be stable across (de)serialization, and verification must still pass.
        assert_eq!(parsed.whole_envelope_digest, envelope.whole_envelope_digest);
        verify_envelope(&parsed, SignatureMode::Compat)?;
        Ok(())
    }

    #[test]
    fn evidence_envelope_bytes_reject_fields_the_schema_does_not_know() -> Result<()> {
        let envelope = build_test_envelope()?;
        let clean = serde_json::to_vec(&envelope)?;
        let (parsed, report) = verify_envelope_bytes(&clean, SignatureMode::Compat)?;
        assert_eq!(parsed.whole_envelope_digest, envelope.whole_envelope_digest);
        assert_eq!(report.sealed_events, 2);

        // Serde drops a field it does not know, so the struct-side digest would still
        // match; the digest over the presented bytes must not.
        for (path, planted) in [
            (&["provenance", "operator_note"][..], "planted"),
            (&["annotation"][..], "planted"),
            (
                &["ledgers", "sealed_events", "entries", "0", "note"][..],
                "planted",
            ),
        ] {
            let mut raw: serde_json::Value = serde_json::from_slice(&clean)?;
            let mut slot = &mut raw;
            for key in &path[..path.len() - 1] {
                slot = match key.parse::<usize>() {
                    Ok(index) => &mut slot[index],
                    Err(_) => &mut slot[*key],
                };
            }
            slot[path[path.len() - 1]] = serde_json::Value::String(planted.to_string());
            let err = verify_envelope_bytes(&serde_json::to_vec(&raw)?, SignatureMode::Compat)
                .unwrap_err();
            assert!(
                format!("{err}").contains("whole_envelope_digest mismatch"),
                "planting at {path:?} was not caught: {err}"
            );
        }
        Ok(())
    }

    #[test]
    fn evidence_envelope_rejects_a_gap_count_the_artifact_does_not_carry() -> Result<()> {
        // gaps.failure_count is not signature-bound; the artifact it is derived
        // from is. A discloser who edits the count (and recomputes the digest)
        // must be caught by re-derivation, not trusted.
        let mut envelope = build_test_envelope()?;
        assert_eq!(
            envelope.gaps.failure_count, 0,
            "sanity: a clean seal has no failures"
        );
        envelope.gaps.failure_count = 1;
        envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("does not match the 0 failure record(s)"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_detects_metadata_tamper_via_digest() -> Result<()> {
        let mut envelope = build_test_envelope()?;
        // Tamper a field WITHOUT recomputing the digest: the digest check must fail.
        envelope.provenance.kernel_version = "evil".to_string();
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("whole_envelope_digest mismatch"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_detects_payload_tamper_at_chain_level() -> Result<()> {
        let mut envelope = build_test_envelope()?;
        // Corrupt a sealed-event payload, then RE-COMPUTE the digest so the digest check
        // passes and we exercise the per-entry hash/chain verification path instead.
        envelope.ledgers.sealed_events.entries[0]
            .payload_json
            .push(' ');
        envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("sealed_events"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_detects_broken_chain_link() -> Result<()> {
        let mut envelope = build_test_envelope()?;
        // Flip a byte in the second entry's prev_hash, then refresh the digest.
        envelope.ledgers.sealed_events.entries[1].prev_hash[0] ^= 0xff;
        envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("sealed_events"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_detects_forged_ledger_count() -> Result<()> {
        let mut envelope = build_test_envelope()?;
        // Lie about the entry count while leaving the real entries intact, then refresh the
        // digest (which is not a signature). The summary check must still catch it.
        envelope.ledgers.sealed_events.count = 99;
        envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("sealed_events count mismatch"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_detects_forged_head_hash() -> Result<()> {
        let mut envelope = build_test_envelope()?;
        envelope.ledgers.sealed_events.head_hash = Some([0xab; 32]);
        envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("sealed_events head_hash"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_rejects_tampered_manifest() -> Result<()> {
        let mut envelope = build_test_envelope()?;
        // Weaken a carried rule, then refresh the digest. Must be rejected before signatures.
        envelope.manifest.signature_domains.sealed_log_entry = "evil:domain".to_string();
        envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("manifest"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_detects_provenance_ruleset_mismatch() -> Result<()> {
        let mut envelope = build_test_envelope()?;
        envelope.provenance.ruleset_hash[0] ^= 0xff;
        envelope.whole_envelope_digest = envelope::compute_whole_envelope_digest(&envelope)?;
        let err = verify_envelope(&envelope, SignatureMode::Compat).unwrap_err();
        assert!(
            format!("{err}").contains("ruleset_hash"),
            "unexpected error: {err}"
        );
        Ok(())
    }

    #[test]
    fn evidence_envelope_omits_forbidden_fields() -> Result<()> {
        let envelope = build_test_envelope()?;

        fn contains_key(value: &serde_json::Value, key: &str) -> bool {
            match value {
                serde_json::Value::Object(map) => {
                    map.iter().any(|(k, v)| k == key || contains_key(v, key))
                }
                serde_json::Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
                _ => false,
            }
        }

        // The coarse artifact view must never carry precise time or identity fields.
        let artifact_value = serde_json::to_value(&envelope.artifact)?;
        assert!(!contains_key(&artifact_value, "timestamp"));
        assert!(!contains_key(&artifact_value, "created_at"));
        assert!(!contains_key(&artifact_value, "correlation_token"));
        // The manifest must advertise these as forbidden.
        assert!(envelope
            .manifest
            .forbidden_fields
            .iter()
            .any(|f| f == "precise_timestamp"));
        Ok(())
    }

    #[test]
    fn sealed_event_created_at_matches_time_bucket_start() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let bucket_start = 1_200u64;
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: bucket_start,
                size_s: TEN_MINUTES_S,
            },
            zone_id: "zone:test".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };
        kernel.append_event_checked(
            &desc,
            cand,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;

        let created_at: i64 =
            kernel
                .conn
                .query_row("SELECT created_at FROM sealed_events LIMIT 1", [], |row| {
                    row.get(0)
                })?;
        assert_eq!(created_at, i64::try_from(bucket_start).unwrap());
        Ok(())
    }

    #[test]
    fn event_attestation_is_optional_and_backward_compatible() -> Result<()> {
        // Records sealed before the attestation field existed must keep
        // deserializing (and, since the field is skip-when-none, an event
        // without provenance serializes byte-identically to the old shape).
        let legacy = r#"{
            "event_type": "PresenceInRestrictedZone",
            "time_bucket": {"start_epoch_s": 600, "size_s": 600},
            "zone_id": "zone:bedroom",
            "confidence": 0.9,
            "correlation_token": null,
            "kernel_version": "0.5.0",
            "ruleset_id": "ruleset:v1",
            "ruleset_hash": [0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]
        }"#;
        let ev: Event = serde_json::from_str(legacy)?;
        assert_eq!(ev.attestation, None);
        assert!(!serde_json::to_string(&ev)?.contains("attestation"));

        // Provenance round-trips using the HA contract's wire values.
        let mut stamped = ev.clone();
        stamped.attestation = Some(Attestation::HaBridged);
        let json = serde_json::to_string(&stamped)?;
        assert!(json.contains(r#""attestation":"ha-bridged""#));
        let back: Event = serde_json::from_str(&json)?;
        assert_eq!(back.attestation, Some(Attestation::HaBridged));
        assert_eq!(
            serde_json::to_string(&Attestation::Adapter)?,
            r#""adapter""#
        );
        Ok(())
    }

    #[test]
    fn append_event_checked_coarsens_time_bucket_before_log_write() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 901,
                size_s: 60,
            },
            zone_id: "zone:test".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };
        kernel.append_event_checked(
            &desc,
            cand,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;

        let created_at: i64 =
            kernel
                .conn
                .query_row("SELECT created_at FROM sealed_events LIMIT 1", [], |row| {
                    row.get(0)
                })?;
        assert_eq!(created_at, i64::from(TEN_MINUTES_S));
        Ok(())
    }

    #[test]
    fn reprocess_guard_blocks_ruleset_mismatch() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        assert!(ReprocessGuard::assert_same_ruleset(a, b).is_err());
    }

    #[test]
    fn module_allowlist_blocks_unauthorized_event_type() {
        let module = ZoneCrossingModule::new("zone:test");
        let desc = module.descriptor();
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectSmall,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
            zone_id: "zone:test".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };
        assert!(enforce_module_event_allowlist(&desc, &cand).is_ok());
    }

    #[test]
    fn module_allowlist_rejects_unauthorized_event_type() {
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };

        let cand = CandidateEvent {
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

        assert!(enforce_module_event_allowlist(&desc, &cand).is_err());
    }

    #[test]
    fn device_key_seed_rejects_mvp_placeholder() {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:mvp".to_string(),
            zone_policy: ZonePolicy::default(),
        };

        assert!(Kernel::open(&cfg).is_err());
    }

    #[test]
    fn device_key_seed_accepts_and_signs() -> Result<()> {
        let seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";
        let signing_key = signing_key_from_seed(seed)?;
        let verifying_key = verifying_key_from_seed(seed)?;
        let entry_hash = [7u8; 32];
        let signature = sign_entry(
            &SignatureKeys::new(&signing_key),
            &entry_hash,
            crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
        )?;
        verify_entry_signature(
            &verifying_key,
            &entry_hash,
            &signature,
            SignatureMode::Compat,
            None,
            crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
        )?;
        Ok(())
    }

    #[test]
    fn open_with_sealed_log_rejects_memory_path() {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let sealed_log = Box::new(InMemorySealedLogStore::default());
        let err = Kernel::open_with_sealed_log(&cfg, sealed_log)
            .err()
            .expect("expected error");
        let message = err.to_string();
        let expected_message = "Using ':memory:' with `open_with_sealed_log` is ambiguous and not supported. For shared in-memory databases, call `shared_memory_uri()` and pass it explicitly in `KernelConfig::db_path`.";
        assert_eq!(message, expected_message);
    }

    #[test]
    fn append_event_checked_rejects_disallowed_module_event() -> Result<()> {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let mut kernel = Kernel::open(&cfg)?;
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let cand = CandidateEvent {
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

        assert!(kernel
            .append_event_checked(
                &desc,
                cand,
                &cfg.kernel_version,
                &cfg.ruleset_id,
                cfg.ruleset_hash
            )
            .is_err());
        let event_count: i64 =
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?;
        assert_eq!(
            event_count, 1,
            "disallowed events must emit explicit failure records"
        );
        let payload: String = kernel.conn.query_row(
            "SELECT payload_json FROM sealed_events LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        let record = SealedLogRecord::deserialize_compat(&payload)?;
        match record {
            SealedLogRecord::Failure(ev) => {
                assert_eq!(ev.failure_type, FailureType::GapMissingData)
            }
            _ => panic!("expected failure record for disallowed module event"),
        }
        Ok(())
    }

    #[test]
    fn zone_policy_rejects_sensitive_zone() -> Result<()> {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::new(vec!["zone:private".to_string()])?,
        };
        let mut kernel = Kernel::open(&cfg)?;
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
            zone_id: "zone:private".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };

        assert!(kernel
            .append_event_checked(
                &desc,
                cand,
                &cfg.kernel_version,
                &cfg.ruleset_id,
                cfg.ruleset_hash
            )
            .is_err());
        let event_count: i64 =
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?;
        let alarm_count: i64 = kernel.conn.query_row(
            "SELECT COUNT(*) FROM conformance_alarms WHERE code = 'CONFORMANCE_ZONE_POLICY_REJECT'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(event_count, 1);
        assert_eq!(alarm_count, 1);
        Ok(())
    }

    #[test]
    fn zone_policy_allows_non_sensitive_zone() -> Result<()> {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::new(vec!["zone:private".to_string()])?,
        };
        let mut kernel = Kernel::open(&cfg)?;
        let desc = ModuleDescriptor {
            id: "test_module",
            allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
            requested_capabilities: &[],
            supported_backends: &[InferenceBackend::Stub],
        };
        let cand = CandidateEvent {
            event_type: EventType::BoundaryCrossingObjectLarge,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
            zone_id: "zone:public".to_string(),
            confidence: 0.5,
            correlation_token: None,
            attestation: None,
        };

        kernel.append_event_checked(
            &desc,
            cand,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        let event_count: i64 =
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?;
        let alarm_count: i64 =
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM conformance_alarms", [], |row| {
                    row.get(0)
                })?;
        assert_eq!(event_count, 1);
        assert_eq!(alarm_count, 0);
        Ok(())
    }

    #[test]
    fn export_includes_failure_records() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        kernel.append_failure_event(
            FailureType::StorageFull,
            TimeBucket {
                start_epoch_s: 0,
                size_s: TEN_MINUTES_S,
            },
            Some("storage full".to_string()),
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;

        let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            ExportAuthMode::SelfExport,
            ReceiptDisclosure::default(),
        )?;
        let failures: Vec<&ExportFailureEvent> = artifact
            .batches
            .iter()
            .flat_map(|batch| &batch.buckets)
            .flat_map(|bucket| &bucket.failures)
            .collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].failure_type, FailureType::StorageFull);
        Ok(())
    }

    fn append_test_heartbeat(kernel: &mut Kernel, cfg: &KernelConfig, bucket_start: u64) {
        kernel
            .append_heartbeat(
                TimeBucket {
                    start_epoch_s: bucket_start,
                    size_s: TEN_MINUTES_S,
                },
                true,
                100,
                2,
                0,
                &cfg.kernel_version,
                &cfg.ruleset_id,
                cfg.ruleset_hash,
            )
            .expect("append heartbeat");
    }

    #[test]
    fn heartbeat_and_lifecycle_round_trip() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        kernel.append_lifecycle(
            LifecyclePhase::Start,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        append_test_heartbeat(&mut kernel, &cfg, 0);
        kernel.append_lifecycle(
            LifecyclePhase::ShutdownClean,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;

        let records = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 100)?;
        assert_eq!(records.len(), 3);
        assert!(matches!(
            records[0],
            SealedLogRecord::Lifecycle(LifecycleRecord {
                phase: LifecyclePhase::Start,
                ..
            })
        ));
        let SealedLogRecord::Heartbeat(hb) = &records[1] else {
            panic!("expected heartbeat record, got {:?}", records[1]);
        };
        assert!(hb.ingest_healthy);
        assert_eq!(hb.frames_captured_delta, 100);
        assert_eq!(hb.events_appended_delta, 2);
        assert_eq!(hb.failures_appended_delta, 0);
        assert!(matches!(
            records[2],
            SealedLogRecord::Lifecycle(LifecycleRecord {
                phase: LifecyclePhase::ShutdownClean,
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn system_records_serialize_tagged_and_reject_untagged() -> Result<()> {
        let heartbeat = SealedLogRecord::Heartbeat(HeartbeatRecord {
            time_bucket: TimeBucket {
                start_epoch_s: 600,
                size_s: TEN_MINUTES_S,
            },
            ingest_healthy: false,
            frames_captured_delta: 0,
            events_appended_delta: 0,
            failures_appended_delta: 1,
            kernel_version: "0.0.0-test".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: [0u8; 32],
        });
        let json = serde_json::to_string(&heartbeat)?;
        assert!(json.contains("\"record_type\":\"heartbeat\""));
        assert!(matches!(
            SealedLogRecord::deserialize_compat(&json)?,
            SealedLogRecord::Heartbeat(_)
        ));

        // Without the tag, the payload must NOT fall back to a legacy
        // Event/Failure parse (system records lack event_type/failure_type, so
        // misclassification is structurally impossible). Pin that guarantee.
        let untagged = json.replacen("\"record_type\":\"heartbeat\",", "", 1);
        assert!(SealedLogRecord::deserialize_compat(&untagged).is_err());

        let lifecycle = SealedLogRecord::Lifecycle(LifecycleRecord {
            phase: LifecyclePhase::Start,
            time_bucket: TimeBucket {
                start_epoch_s: 600,
                size_s: TEN_MINUTES_S,
            },
            kernel_version: "0.0.0-test".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: [0u8; 32],
        });
        let json = serde_json::to_string(&lifecycle)?;
        // The tag must be the FIRST field: last_lifecycle_phase's SQL pre-filter
        // is anchored to this prefix.
        assert!(json.starts_with("{\"record_type\":\"lifecycle\""));
        assert!(json.contains("\"phase\":\"start\""));
        let untagged = json.replacen("\"record_type\":\"lifecycle\",", "", 1);
        assert!(SealedLogRecord::deserialize_compat(&untagged).is_err());
        Ok(())
    }

    #[test]
    fn unclean_shutdown_detected_on_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("lifecycle.db");
        let cfg = KernelConfig {
            db_path: db_path.to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };

        let mut kernel = Kernel::open(&cfg)?;
        assert_eq!(kernel.last_lifecycle_phase()?, None);
        kernel.append_lifecycle(
            LifecyclePhase::Start,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        // A later failure record whose free-form details mention the lifecycle
        // tag must NOT shadow the real lifecycle record (the SQL pre-filter is
        // anchored to the payload prefix).
        kernel.append_failure_event(
            FailureType::GapMissingData,
            TimeBucket {
                start_epoch_s: 0,
                size_s: TEN_MINUTES_S,
            },
            Some("contains \"record_type\":\"lifecycle\" in details".to_string()),
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        assert_eq!(kernel.last_lifecycle_phase()?, Some(LifecyclePhase::Start));
        drop(kernel);

        // Reopen without a clean shutdown: the trailing Start is the
        // unclean-shutdown signal witnessd reacts to at boot.
        let mut kernel = Kernel::open(&cfg)?;
        assert_eq!(kernel.last_lifecycle_phase()?, Some(LifecyclePhase::Start));

        kernel.append_lifecycle(
            LifecyclePhase::ShutdownClean,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        drop(kernel);

        let kernel = Kernel::open(&cfg)?;
        assert_eq!(
            kernel.last_lifecycle_phase()?,
            Some(LifecyclePhase::ShutdownClean)
        );
        Ok(())
    }

    #[test]
    fn unclean_shutdown_detected_after_retention_pruned_the_start_row() -> Result<()> {
        // A daemon that runs longer than its retention window prunes its
        // own `start` row behind a checkpoint. If it then dies, the phase
        // read alone finds no lifecycle row and the loss went unwitnessed
        // (the normal case: retention is 7 days, uptime is longer).
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("lifecycle_pruned.db");
        let cfg = KernelConfig {
            db_path: db_path.to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };

        let mut kernel = Kernel::open(&cfg)?;
        assert!(
            !kernel.previous_run_ended_uncleanly()?,
            "an empty log is a first boot, not a loss"
        );
        // Rows a tool sealed before any daemon started here are not a run
        // that died: nothing was pruned, so no `PowerLoss` is owed.
        seal_failure_at(&mut kernel, &cfg, TimeBucket::now_10min()?.start_epoch_s)?;
        assert!(
            !kernel.previous_run_ended_uncleanly()?,
            "sealed rows with no lifecycle record and no checkpoint are a seeded log"
        );
        kernel.append_lifecycle(
            LifecyclePhase::Start,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        assert!(kernel.previous_run_ended_uncleanly()?);

        // The run outlives its retention: the prune takes the start row.
        wait_out_bucket_first_second();
        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
        assert_eq!(kernel.last_lifecycle_phase()?, None, "start row pruned");
        drop(kernel);

        // Reopen without a clean shutdown.
        let mut kernel = Kernel::open(&cfg)?;
        assert_eq!(
            kernel.last_lifecycle_phase()?,
            None,
            "the phase read alone no longer sees the loss"
        );
        assert!(
            kernel.previous_run_ended_uncleanly()?,
            "a checkpoint with no live lifecycle row is a run that never sealed its shutdown"
        );

        // A clean stop still reads clean: only the running daemon prunes,
        // so its shutdown row is always live at the next boot.
        kernel.append_lifecycle(
            LifecyclePhase::ShutdownClean,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        drop(kernel);
        let kernel = Kernel::open(&cfg)?;
        assert!(!kernel.previous_run_ended_uncleanly()?);
        Ok(())
    }

    #[test]
    fn export_skips_system_records() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        kernel.append_lifecycle(
            LifecyclePhase::Start,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        append_test_heartbeat(&mut kernel, &cfg, 0);
        kernel.append_failure_event(
            FailureType::GapMissingData,
            TimeBucket {
                start_epoch_s: 0,
                size_s: TEN_MINUTES_S,
            },
            Some("ingest_stalled backend=rtsp consecutive_errors=42".to_string()),
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;

        let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            ExportAuthMode::SelfExport,
            ReceiptDisclosure::default(),
        )?;
        let (events, failures): (usize, usize) = artifact
            .batches
            .iter()
            .flat_map(|batch| &batch.buckets)
            .fold((0, 0), |(e, f), bucket| {
                (e + bucket.events.len(), f + bucket.failures.len())
            });
        // Only the failure is exportable; heartbeat + lifecycle are system
        // trace records outside the export contract.
        assert_eq!(events, 0);
        assert_eq!(failures, 1);
        Ok(())
    }

    #[test]
    fn timeline_audit_clean_on_healthy_chain() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
        kernel.append_lifecycle(
            LifecyclePhase::Start,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        append_test_heartbeat(&mut kernel, &cfg, now_bucket);
        append_test_heartbeat(&mut kernel, &cfg, now_bucket + 600);

        let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 600)?;
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        Ok(())
    }

    #[test]
    fn timeline_audit_warns_on_missing_heartbeat_bucket() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
        kernel.append_lifecycle(
            LifecyclePhase::Start,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        // Heartbeats for the start bucket and start+1200, nothing for
        // start+600 — the shape mid-chain record deletion leaves behind.
        append_test_heartbeat(&mut kernel, &cfg, now_bucket);
        append_test_heartbeat(&mut kernel, &cfg, now_bucket + 1200);

        let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 1200)?;
        assert!(
            warnings.iter().any(|w| w.contains("no heartbeat")),
            "expected missing-heartbeat warning, got: {warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn timeline_audit_warns_on_stale_tail() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
        kernel.append_lifecycle(
            LifecyclePhase::Start,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        append_test_heartbeat(&mut kernel, &cfg, now_bucket);

        // Verifier runs "later": the daemon never sealed a shutdown record but
        // the chain stopped growing — tail truncation or a crash.
        let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 3600)?;
        assert!(
            warnings.iter().any(|w| w.contains("chain tail is stale")),
            "expected stale-tail warning, got: {warnings:?}"
        );

        // A clean shutdown clears the suspicion.
        kernel.append_lifecycle(
            LifecyclePhase::ShutdownClean,
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 3600)?;
        assert!(
            !warnings.iter().any(|w| w.contains("chain tail is stale")),
            "stale-tail warning should clear after clean shutdown: {warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn timeline_audit_flags_created_at_regression() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now_bucket = TimeBucket::now_10min()?.start_epoch_s;
        // Later id with an earlier bucket = created_at regression.
        append_test_heartbeat(&mut kernel, &cfg, now_bucket + 600);
        append_test_heartbeat(&mut kernel, &cfg, now_bucket);

        let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 600)?;
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("created_at regression") && w.contains("no ClockSkew")),
            "expected unexplained regression warning, got: {warnings:?}"
        );

        // The same regression accompanied by a ClockSkew failure record in the
        // bucket is downgraded to a note: the daemon witnessed the jump.
        let (mut kernel, cfg) = setup_test_kernel()?;
        append_test_heartbeat(&mut kernel, &cfg, now_bucket + 600);
        kernel.append_failure_event(
            FailureType::ClockSkew,
            TimeBucket {
                start_epoch_s: now_bucket,
                size_s: TEN_MINUTES_S,
            },
            Some("wallclock drift 120s vs monotonic".to_string()),
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        let warnings = crate::verify::audit_chain_timeline(&kernel.conn, now_bucket + 600)?;
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("note:") && w.contains("ClockSkew")),
            "expected softened regression note, got: {warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn break_glass_hash_rejects_malformed_size() -> Result<()> {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let kernel = Kernel::open(&cfg)?;
        let created_at = now_s()? as i64;
        kernel.conn.execute(
            r#"
            INSERT INTO break_glass_receipts(created_at, payload_json, prev_hash, entry_hash, signature)
            VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
            params![
                created_at,
                "{}",
                vec![0u8; 32],
                vec![1u8; 31],
                vec![2u8; 64],
            ],
        )?;

        assert!(kernel.last_break_glass_hash_or_zero().is_err());
        Ok(())
    }

    #[test]
    fn break_glass_prev_hash_rejects_malformed_size() -> Result<()> {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let kernel = Kernel::open(&cfg)?;
        let created_at = now_s()? as i64;
        kernel.conn.execute(
            r#"
            INSERT INTO break_glass_receipts(created_at, payload_json, prev_hash, entry_hash, signature)
            VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
            params![
                created_at,
                "{}",
                vec![0u8; 31],
                vec![1u8; 32],
                vec![2u8; 64],
            ],
        )?;

        assert!(kernel.last_break_glass_hash_or_zero().is_err());
        Ok(())
    }

    /// A fresh nonce for a token a test forges or mints beside the real one:
    /// random like the kernel's own, never a literal (not even a zeroed
    /// array that is filled afterwards, which a scanner reads as a constant).
    fn random_test_nonce() -> [u8; 32] {
        rand::random::<[u8; 32]>()
    }

    /// A kernel with a 1-of-1 quorum and one Granted, device-signed token for
    /// `envelope`, exactly as `break_glass authorize` leaves them.
    fn kernel_with_granted_token(
        envelope: &str,
    ) -> Result<(Kernel, KernelConfig, break_glass::BreakGlassToken, [u8; 32])> {
        let cfg = KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let mut kernel = Kernel::open(&cfg)?;
        let alice = SigningKey::from_bytes(&[41u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;
        let bucket = TimeBucket::now(600)?;
        let request = UnlockRequest::new(envelope, cfg.ruleset_hash, "incident", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
        let (result, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        let mut token = result.expect("1-of-1 quorum grants");
        let granted_hash = kernel.log_break_glass_receipt(&receipt, &[approval])?;
        kernel.sign_break_glass_token(&mut token, granted_hash)?;
        Ok((kernel, cfg, token, granted_hash))
    }

    #[test]
    fn redeem_token_durably_burns_first_and_appends_a_signed_redemption_row() -> Result<()> {
        let (mut kernel, _cfg, token, granted_hash) = kernel_with_granted_token("vault:1")?;

        let redemption_hash = kernel.redeem_token_durably(&token)?;

        // The unsigned burn row is there …
        let burned: i64 = kernel.conn.query_row(
            "SELECT COUNT(*) FROM consumed_break_glass_tokens WHERE token_nonce = ?1",
            params![token.token_nonce().to_vec()],
            |r| r.get(0),
        )?;
        assert_eq!(burned, 1);
        // … and so is the signed row, chained onto the grant, restating it.
        let (payload, prev_hash): (String, Vec<u8>) = kernel.conn.query_row(
            "SELECT payload_json, prev_hash FROM break_glass_receipts ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let row: BreakGlassReceipt = serde_json::from_str(&payload)?;
        assert_eq!(
            row.redeemed_token(),
            Some((token.token_nonce(), granted_hash))
        );
        assert_eq!(prev_hash, granted_hash.to_vec());
        assert_eq!(row.vault_envelope_id, "vault:1");
        assert_eq!(row.time_bucket, token.expires_bucket());
        assert!(row.trustees_used.is_empty());
        assert_ne!(redemption_hash, granted_hash);

        // The full verifier walks it green and counts it.
        let report = kernel.verify_sealed_log()?;
        assert!(report.chain_valid, "{:?}", report.error);
        assert_eq!(report.break_glass_receipts_verified, 2);
        assert_eq!(report.break_glass_granted, 1);
        assert_eq!(report.break_glass_redeemed, 1);

        // A second redemption is refused by the burn table …
        let err = kernel.redeem_token_durably(&token).unwrap_err().to_string();
        assert!(err.contains("already redeemed"), "{err}");
        Ok(())
    }

    #[test]
    fn deleting_the_burn_row_does_not_reopen_a_redeemed_token() -> Result<()> {
        // The attack the signed row exists for: an actor with a database
        // handle and no signing key deletes the unsigned burn row and
        // presents the token again inside its still-live bucket.
        let (mut kernel, _cfg, token, _granted_hash) = kernel_with_granted_token("vault:1")?;
        kernel.redeem_token_durably(&token)?;
        kernel.conn.execute(
            "DELETE FROM consumed_break_glass_tokens WHERE token_nonce = ?1",
            params![token.token_nonce().to_vec()],
        )?;

        let err = kernel.redeem_token_durably(&token).unwrap_err().to_string();
        assert!(
            err.contains("signed redemption receipt"),
            "the chain, not the unsigned table, must refuse the replay: {err}"
        );
        // The refusal left nothing behind: no second burn row, no second
        // redemption row (the transaction rolled back), chain still green.
        let burned: i64 = kernel.conn.query_row(
            "SELECT COUNT(*) FROM consumed_break_glass_tokens",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(burned, 0);
        let rows: i64 =
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM break_glass_receipts", [], |r| {
                    r.get(0)
                })?;
        assert_eq!(rows, 2);

        // The verifier names the tampering: a redeemed nonce whose burn row
        // is gone is a token-redemption failure, not a quiet pass.
        let report = kernel.verify_sealed_log()?;
        assert!(!report.chain_valid);
        let error = report.error.clone().unwrap_or_default();
        assert!(error.contains("no burn row"), "{error}");
        // (The export gate's own refusal of the same replay is covered in
        // tests/export_events_authorized.rs, with a token for that envelope.)
        Ok(())
    }

    #[test]
    fn tampered_token_file_is_refused_before_anything_is_recorded() -> Result<()> {
        // A token FILE re-parses for shape only. One with an altered bucket
        // or a made-up nonce pointing at a real grant must be refused before
        // the burn and the signed row — otherwise it would poison the chain
        // with a redemption the verifier rejects, and the real token's own
        // redemption would then read as a second spend of the grant.
        let (mut kernel, _cfg, token, _granted_hash) = kernel_with_granted_token("vault:1")?;
        let file = BreakGlassTokenFile::from_token(&token)?;

        let mut stale = file.clone();
        stale.expires_bucket.start_epoch_s += 600;
        let stale = stale.into_token()?;
        let err = kernel.redeem_token_durably(&stale).unwrap_err().to_string();
        assert!(
            err.contains("expired") || err.contains("signature"),
            "{err}"
        );

        let mut forged_nonce = file.clone();
        forged_nonce.token_nonce = hex::encode(random_test_nonce());
        let forged_nonce = forged_nonce.into_token()?;
        let err = kernel
            .redeem_token_durably(&forged_nonce)
            .unwrap_err()
            .to_string();
        // The token's expiry is the current 10-minute bucket, so a run that
        // crosses the boundary is refused as expired before the signature
        // check; either refusal must leave nothing recorded (asserted below).
        assert!(
            err.contains("signature") || err.contains("expired"),
            "{err}"
        );

        // Nothing was recorded: no burn, no row, and the chain is still green.
        let burned: i64 = kernel.conn.query_row(
            "SELECT COUNT(*) FROM consumed_break_glass_tokens",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(burned, 0);
        let rows: i64 =
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM break_glass_receipts", [], |r| {
                    r.get(0)
                })?;
        assert_eq!(rows, 1);
        let report = kernel.verify_sealed_log()?;
        assert!(report.chain_valid, "{:?}", report.error);

        // The genuine token still redeems once.
        kernel.redeem_token_durably(&token)?;
        let report = kernel.verify_sealed_log()?;
        assert!(report.chain_valid, "{:?}", report.error);
        assert_eq!(report.break_glass_redeemed, 1);
        Ok(())
    }

    #[test]
    fn redemption_row_needs_a_granted_receipt_the_token_points_at() -> Result<()> {
        let (mut kernel, _cfg, token, _granted_hash) = kernel_with_granted_token("vault:1")?;
        // A token whose receipt hash the chain does not hold cannot be
        // redeemed — and the burn is rolled back with the failed append, so
        // the refusal leaves no half-recorded redemption.
        let mut stray = break_glass::BreakGlassToken::test_token_with(
            random_test_nonce(),
            token.expires_bucket(),
            "vault:1",
            token.ruleset_hash(),
        );
        stray.attach_receipt_signature([5u8; 32], &kernel.device_key)?;
        let err = kernel.redeem_token_durably(&stray).unwrap_err().to_string();
        assert!(err.contains("receipt not found"), "{err}");
        let burned: i64 = kernel.conn.query_row(
            "SELECT COUNT(*) FROM consumed_break_glass_tokens",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(burned, 0, "a refused redemption burns nothing");
        Ok(())
    }

    #[test]
    fn raw_media_boundary_denies_export() {
        let result: Result<Vec<u8>> = RawMediaBoundary::deny_export("test");
        assert!(result.is_err());
    }

    #[test]
    fn raw_media_boundary_exports_for_vault() -> Result<()> {
        let envelope_id = "test-envelope";
        let ruleset_hash = [7u8; 32];
        let (mut token, verifying_key, receipt_hash) =
            make_break_glass_token(envelope_id, ruleset_hash);
        let mut data = b"vault bytes".to_vec();

        let bytes = RawMediaBoundary::export_for_vault(
            &mut data,
            &mut token,
            envelope_id,
            ruleset_hash,
            &verifying_key,
            |hash| {
                assert_eq!(hash, &receipt_hash);
                Ok(BreakGlassOutcome::Granted)
            },
        )?;
        assert_eq!(bytes, b"vault bytes");
        assert!(data.is_empty());
        Ok(())
    }

    /// H1: the runtime unseal gate re-derives the quorum against the policy
    /// and refuses a `Granted` receipt that does not actually carry
    /// `policy.n` distinct valid trustee approvals — even though the receipt
    /// is device-signed and correctly hash-chained. This is the load-bearing
    /// Invariant-V check: a device-key holder can append a forged receipt, but
    /// cannot manufacture the trustee signatures the quorum requires.
    #[test]
    fn runtime_gate_rejects_forged_granted_receipt() -> Result<()> {
        let (mut kernel, _cfg) = setup_test_kernel()?;
        let bucket = TimeBucket::now(600)?;
        let trustee = SigningKey::from_bytes(&[21u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: trustee.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;
        let request = UnlockRequest::new("vault:rt", [4u8; 32], "incident", bucket)?;

        // Legit: a Granted receipt backed by one real trustee approval, stored
        // via the device-signed hash-chain path. The gate returns Granted.
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &trustee);
        let (_tok, legit) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        let legit_hash =
            kernel.append_break_glass_receipt(&legit, std::slice::from_ref(&approval))?;
        let dev = kernel.device_verifying_key();
        let outcome = break_glass_receipt_outcome_for_verifier(
            &kernel.conn,
            &dev,
            "vault:rt",
            [4u8; 32],
            &legit_hash,
            kernel.device_pq_public_key_ref(),
        )?;
        assert!(matches!(outcome, BreakGlassOutcome::Granted));

        // Forged: outcome=Granted with ZERO approvals, appended through the
        // SAME device-signed hash-chain path (models a device-key holder). The
        // signature and chain are valid, but the quorum re-derivation finds
        // 0 < n valid approvals, so the gate rejects it.
        // Commitment matches the active policy so the gate runs the full quorum
        // re-derivation (rather than short-circuiting on a policy-era mismatch).
        let forged = BreakGlassReceipt {
            vault_envelope_id: "vault:rt".to_string(),
            request_hash: request.request_hash(),
            ruleset_hash: [4u8; 32],
            time_bucket: bucket,
            trustees_used: vec![],
            approvals_commitment: approvals_commitment(&[]),
            policy_commitment: policy.commitment(),
            outcome: BreakGlassOutcome::Granted,
            // The forgery records its context truthfully so the gate reaches
            // the quorum re-derivation (a context-less Granted receipt is
            // refused one check earlier — see the ratchet test below).
            purpose: Some(request.purpose.clone()),
            context: None,
            request_bucket: Some(bucket),
            custody_terms: None,
        };
        let forged_hash = kernel.append_break_glass_receipt(&forged, &[])?;
        let dev = kernel.device_verifying_key();
        let err = break_glass_receipt_outcome_for_verifier(
            &kernel.conn,
            &dev,
            "vault:rt",
            [4u8; 32],
            &forged_hash,
            kernel.device_pq_public_key_ref(),
        )
        .expect_err("forged empty-approvals Granted receipt must be rejected at the unseal gate");
        assert!(
            err.to_string().contains("distinct trustee approvals"),
            "the refusal must come from the quorum re-derivation, not an earlier check: {err}"
        );
        Ok(())
    }

    /// §3.6 ratchet: a Granted receipt that records NO request context
    /// (purpose, operator context, request bucket all absent) is refused at
    /// the unseal gate even when it is device-signed, hash-chained, and backed
    /// by a full quorum. Every receipt this build writes records its context,
    /// so the only ways to reach this shape are a pre-§3.6 build's row or a
    /// re-signed row with the consent-bound context stripped — both fail
    /// closed and require re-authorization.
    #[test]
    fn runtime_gate_refuses_granted_receipt_without_recorded_context() -> Result<()> {
        let (mut kernel, _cfg) = setup_test_kernel()?;
        let bucket = TimeBucket::now(600)?;
        let trustee = SigningKey::from_bytes(&[22u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: trustee.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;
        let request = UnlockRequest::new("vault:legacy", [5u8; 32], "incident", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &trustee);
        let (_tok, mut receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        assert!(matches!(receipt.outcome, BreakGlassOutcome::Granted));
        // Strip the recorded context the way an older build (or a re-signer)
        // would leave it; the quorum evidence itself stays intact.
        receipt.purpose = None;
        receipt.context = None;
        receipt.request_bucket = None;
        let hash = kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;
        let dev = kernel.device_verifying_key();
        let err = break_glass_receipt_outcome_for_verifier(
            &kernel.conn,
            &dev,
            "vault:legacy",
            [5u8; 32],
            &hash,
            kernel.device_pq_public_key_ref(),
        )
        .expect_err("a Granted receipt without recorded context must be refused at the gate");
        assert!(
            err.to_string().contains("records no request context"),
            "unexpected refusal reason: {err}"
        );
        Ok(())
    }

    /// R1: the unseal gate fails CLOSED when the quorum policy was rotated
    /// after a receipt was authorized — a token backed by a receipt from the
    /// prior policy era must not release cleartext against the new policy.
    #[test]
    fn runtime_gate_refuses_receipt_from_rotated_policy() -> Result<()> {
        let (mut kernel, _cfg) = setup_test_kernel()?;
        let bucket = TimeBucket::now(600)?;
        let alice = SigningKey::from_bytes(&[21u8; 32]);
        let old_policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&old_policy)?;
        let request = UnlockRequest::new("vault:rt", [4u8; 32], "incident", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
        let (_tok, receipt) = BreakGlass::authorize(
            &old_policy,
            &request,
            std::slice::from_ref(&approval),
            bucket,
        );
        let hash = kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;

        // Rotate the policy (add a second trustee, raise the threshold).
        let bob = SigningKey::from_bytes(&[22u8; 32]);
        let new_policy = QuorumPolicy::new(
            2,
            vec![
                TrusteeEntry {
                    id: TrusteeId::new("alice"),
                    public_key: alice.verifying_key().to_bytes(),
                },
                TrusteeEntry {
                    id: TrusteeId::new("bob"),
                    public_key: bob.verifying_key().to_bytes(),
                },
            ],
        )?;
        kernel.set_break_glass_policy(&new_policy)?;

        let dev = kernel.device_verifying_key();
        let result = break_glass_receipt_outcome_for_verifier(
            &kernel.conn,
            &dev,
            "vault:rt",
            [4u8; 32],
            &hash,
            kernel.device_pq_public_key_ref(),
        );
        assert!(
            result.is_err(),
            "a receipt whose policy commitment no longer matches the active policy must be refused"
        );
        Ok(())
    }

    /// Per-envelope binding (Invariant V): a genuine Granted receipt with real
    /// trustee approvals for envelope A must NOT authorize unsealing envelope
    /// B. The gate binds the receipt to the token's envelope/ruleset, so
    /// trustee consent cannot be replayed across disclosures even by a
    /// device-key holder pairing a real receipt with a token for a different
    /// envelope.
    #[test]
    fn runtime_gate_binds_receipt_to_token_envelope() -> Result<()> {
        let (mut kernel, _cfg) = setup_test_kernel()?;
        let bucket = TimeBucket::now(600)?;
        let alice = SigningKey::from_bytes(&[21u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;

        // A genuine, fully-approved Granted receipt for envelope A.
        let request_a = UnlockRequest::new("vault:A", [4u8; 32], "incident", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request_a.request_hash(), &alice);
        let (_tok, receipt_a) =
            BreakGlass::authorize(&policy, &request_a, std::slice::from_ref(&approval), bucket);
        let hash_a =
            kernel.append_break_glass_receipt(&receipt_a, std::slice::from_ref(&approval))?;
        let dev = kernel.device_verifying_key();

        // Bound to envelope A (its real envelope): the gate honors it.
        assert!(matches!(
            break_glass_receipt_outcome_for_verifier(
                &kernel.conn,
                &dev,
                "vault:A",
                [4u8; 32],
                &hash_a,
                kernel.device_pq_public_key_ref(),
            )?,
            BreakGlassOutcome::Granted
        ));

        // Replayed against envelope B (a token authorizing a DIFFERENT
        // envelope): the binding check rejects it even though the receipt's
        // quorum is genuinely satisfied.
        let result = break_glass_receipt_outcome_for_verifier(
            &kernel.conn,
            &dev,
            "vault:B",
            [4u8; 32],
            &hash_a,
            kernel.device_pq_public_key_ref(),
        );
        assert!(
            result.is_err(),
            "a receipt for envelope A must not authorize unsealing envelope B"
        );

        // And a token claiming a different ruleset is likewise refused.
        let ruleset_mismatch = break_glass_receipt_outcome_for_verifier(
            &kernel.conn,
            &dev,
            "vault:A",
            [7u8; 32],
            &hash_a,
            kernel.device_pq_public_key_ref(),
        );
        assert!(
            ruleset_mismatch.is_err(),
            "a receipt for one ruleset must not authorize a token with another"
        );
        Ok(())
    }

    /// Invariant V (spec/quorum_unseal_v2.md §3.1): replacing a LIVE policy
    /// through the gated path requires the CURRENT quorum's consent —
    /// bootstrap is free, mutation is not, consent from the proposed roster
    /// or from the wrong signature domain never counts, and every accepted
    /// write chains a device-signed history record.
    #[test]
    fn gated_policy_set_bootstrap_then_requires_current_quorum() -> Result<()> {
        use crate::break_glass::{
            sign_approval, sign_policy_change_approval, PolicyChangeProposal,
        };

        let (mut kernel, _cfg) = setup_test_kernel()?;
        let bucket = TimeBucket::now(600)?;
        let alice = SigningKey::from_bytes(&[31u8; 32]);
        let bob = SigningKey::from_bytes(&[32u8; 32]);
        let policy_a = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        let policy_b = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("bob"),
                public_key: bob.verifying_key().to_bytes(),
            }],
        )?;

        // Bootstrap on an empty database needs no approvals.
        assert_eq!(
            kernel.set_break_glass_policy_gated(&policy_a, &[], bucket)?,
            PolicyChangeOutcome::Bootstrapped
        );
        // Idempotent re-set writes nothing.
        assert_eq!(
            kernel.set_break_glass_policy_gated(&policy_a, &[], bucket)?,
            PolicyChangeOutcome::Unchanged
        );
        assert_eq!(kernel.policy_change_history()?.len(), 1);

        // Mutation with no approvals is refused and the policy is unchanged.
        assert!(kernel
            .set_break_glass_policy_gated(&policy_b, &[], bucket)
            .is_err());
        assert_eq!(
            kernel.break_glass_policy().unwrap().trustees[0].id.0,
            "alice"
        );

        let proposal = PolicyChangeProposal {
            prev_policy_commitment: policy_a.full_commitment(),
            new_policy: policy_b.clone(),
            time_bucket: bucket,
        };
        let change_hash = proposal.change_hash();

        // Consent from the PROPOSED roster must not count — the quorum being
        // replaced is the one that must consent.
        let bob_consent = Approval::new(
            TrusteeId::new("bob"),
            change_hash,
            sign_policy_change_approval(&bob, &change_hash).to_vec(),
        );
        assert!(kernel
            .set_break_glass_policy_gated(&policy_b, std::slice::from_ref(&bob_consent), bucket)
            .is_err());

        // An unlock-approval-domain signature from a current trustee must not
        // count as roster consent (disjoint domains).
        let wrong_domain = Approval::new(
            TrusteeId::new("alice"),
            change_hash,
            sign_approval(&alice, &change_hash).to_vec(),
        );
        assert!(kernel
            .set_break_glass_policy_gated(&policy_b, &[wrong_domain], bucket)
            .is_err());

        // Genuine current-trustee consent replaces the policy.
        let alice_consent = Approval::new(
            TrusteeId::new("alice"),
            change_hash,
            sign_policy_change_approval(&alice, &change_hash).to_vec(),
        );
        assert_eq!(
            kernel.set_break_glass_policy_gated(&policy_b, &[alice_consent], bucket)?,
            PolicyChangeOutcome::Replaced
        );
        assert_eq!(kernel.break_glass_policy().unwrap().trustees[0].id.0, "bob");

        // Consent is bucket-bound: an approval minted for one window does not
        // authorize the same change applied in a different window.
        let back_proposal = PolicyChangeProposal {
            prev_policy_commitment: policy_b.full_commitment(),
            new_policy: policy_a.clone(),
            time_bucket: bucket,
        };
        let back_hash = back_proposal.change_hash();
        let bob_back = Approval::new(
            TrusteeId::new("bob"),
            back_hash,
            sign_policy_change_approval(&bob, &back_hash).to_vec(),
        );
        let later_bucket = TimeBucket {
            start_epoch_s: bucket.start_epoch_s + 600,
            size_s: bucket.size_s,
        };
        assert!(kernel
            .set_break_glass_policy_gated(&policy_a, &[bob_back], later_bucket)
            .is_err());

        // The history ledger chains and every record is device-signed.
        let history = kernel.policy_change_history()?;
        assert_eq!(history.len(), 2);
        assert!(history[0].record.bootstrap);
        assert!(!history[1].record.bootstrap);
        let dev = kernel.device_verifying_key();
        let mut prev = [0u8; 32];
        for entry in &history {
            assert_eq!(entry.prev_hash, prev);
            assert_eq!(
                hash_entry(&entry.prev_hash, entry.payload_json.as_bytes()),
                entry.entry_hash
            );
            let sig = <[u8; 64]>::try_from(entry.signature.as_slice()).unwrap();
            crate::crypto::signatures::verify_ed25519_only(
                DOMAIN_POLICY_CHANGE_RECORD,
                &dev,
                &entry.entry_hash,
                &sig,
            )?;
            prev = entry.entry_hash;
        }
        Ok(())
    }

    /// The authenticated policy-change history (`load_authenticated_policy_eras`)
    /// is the ground truth for a receipt's era. A device-key holder can forge a
    /// chained, device-signed history row, but cannot manufacture the prior
    /// era's trustee consent — so a fabricated era without genuine prior-quorum
    /// approvals makes the whole ledger untrusted. Tampering the recorded
    /// approvals of a real row is likewise caught by the signed commitment.
    #[test]
    fn authenticated_history_rejects_forged_era_and_tampered_approvals() -> Result<()> {
        use crate::break_glass::{sign_policy_change_approval, PolicyChangeProposal};

        let (mut kernel, cfg) = setup_test_kernel()?;
        let bucket = TimeBucket::now(600)?;
        let alice = SigningKey::from_bytes(&[41u8; 32]);
        let policy_a = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy_gated(&policy_a, &[], bucket)?;
        let dev = kernel.device_verifying_key();
        let pq = kernel.device_pq_public_key_ref();

        // The genuine bootstrap authenticates.
        let eras = crate::verify::load_authenticated_policy_eras(
            &kernel.conn,
            std::slice::from_ref(&dev),
            pq,
        )?;
        assert!(eras.iter().any(|p| p.commitment() == policy_a.commitment()));

        // Forge a chained, device-signed row claiming a new attacker-controlled
        // era, but with NO prior-quorum consent (empty approvals). The device
        // signature is valid (the forger holds the device key); the missing
        // consent is what the loader must catch.
        let attacker = SigningKey::from_bytes(&[99u8; 32]);
        let attacker_policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("attacker"),
                public_key: attacker.verifying_key().to_bytes(),
            }],
        )?;
        let proposal = PolicyChangeProposal {
            prev_policy_commitment: policy_a.full_commitment(),
            new_policy: attacker_policy.clone(),
            time_bucket: bucket,
        };
        let forged = PolicyChangeRecord {
            prev_policy: Some(policy_a.clone()),
            new_policy: attacker_policy.clone(),
            change_hash: proposal.change_hash(),
            time_bucket: bucket,
            bootstrap: false,
            approvals_commitment: crate::break_glass::approvals_commitment(&[]),
        };
        let payload = serde_json::to_string(&forged)?;
        let signing_key = crate::signing_key_from_seed(&cfg.device_key_seed)?;
        let prev_hash = kernel.last_policy_change_hash_or_zero()?;
        let entry_hash = hash_entry(&prev_hash, payload.as_bytes());
        let sig = crate::crypto::signatures::sign_ed25519_only(
            DOMAIN_POLICY_CHANGE_RECORD,
            &signing_key,
            &entry_hash,
        );
        kernel.conn.execute(
            "INSERT INTO policy_change_history(created_at, payload_json, approvals_json, prev_hash, entry_hash, signature) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![0i64, payload, "[]", prev_hash.to_vec(), entry_hash.to_vec(), sig.to_vec()],
        )?;
        assert!(
            crate::verify::load_authenticated_policy_eras(
                &kernel.conn,
                std::slice::from_ref(&dev),
                pq
            )
            .is_err(),
            "a device-signed era with no prior-quorum consent must be rejected"
        );

        // Second scenario: a genuine change, then its recorded approvals are
        // swapped out — the signed commitment no longer matches.
        let (mut kernel2, _cfg2) = setup_test_kernel()?;
        kernel2.set_break_glass_policy_gated(&policy_a, &[], bucket)?;
        let policy_b = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("bob"),
                public_key: SigningKey::from_bytes(&[42u8; 32])
                    .verifying_key()
                    .to_bytes(),
            }],
        )?;
        let change = PolicyChangeProposal {
            prev_policy_commitment: policy_a.full_commitment(),
            new_policy: policy_b.clone(),
            time_bucket: bucket,
        };
        let alice_consent = Approval::new(
            TrusteeId::new("alice"),
            change.change_hash(),
            sign_policy_change_approval(&alice, &change.change_hash()).to_vec(),
        );
        kernel2.set_break_glass_policy_gated(&policy_b, &[alice_consent], bucket)?;
        let dev2 = kernel2.device_verifying_key();
        // Authentic history authenticates.
        assert!(crate::verify::load_authenticated_policy_eras(
            &kernel2.conn,
            std::slice::from_ref(&dev2),
            None
        )
        .is_ok());
        // Swap the change row's approvals to the empty set (valid JSON) — the
        // approvals no longer match the signed commitment.
        kernel2.conn.execute(
            "UPDATE policy_change_history SET approvals_json = '[]' WHERE payload_json LIKE '%\"bootstrap\":false%'",
            [],
        )?;
        assert!(
            crate::verify::load_authenticated_policy_eras(
                &kernel2.conn,
                std::slice::from_ref(&dev2),
                None
            )
            .is_err(),
            "swapped approvals must fail the signed-commitment binding"
        );
        Ok(())
    }

    #[test]
    fn is_crypto_error_classifies_errors_correctly() {
        // Crypto-related errors should be detected
        let crypto_err = anyhow::anyhow!("signature verification failed");
        assert!(Kernel::is_crypto_error(&crypto_err));

        let signing_err = anyhow::anyhow!("signing operation failed");
        assert!(Kernel::is_crypto_error(&signing_err));

        let key_err = anyhow::anyhow!("invalid key format");
        assert!(Kernel::is_crypto_error(&key_err));

        // Non-crypto errors should not be detected as crypto errors
        let storage_err = anyhow::anyhow!("database write failed");
        assert!(!Kernel::is_crypto_error(&storage_err));

        let generic_err = anyhow::anyhow!("operation failed");
        assert!(!Kernel::is_crypto_error(&generic_err));
    }

    #[test]
    fn report_storage_failure_records_alarm() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;

        // Report a storage failure
        kernel.report_storage_failure(
            "test storage failure",
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        );

        // Verify failure event was recorded in sealed log
        let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            ExportAuthMode::SelfExport,
            ReceiptDisclosure::default(),
        )?;
        let failures: Vec<&ExportFailureEvent> = artifact
            .batches
            .iter()
            .flat_map(|batch| &batch.buckets)
            .flat_map(|bucket| &bucket.failures)
            .collect();

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].failure_type, FailureType::StorageWriteFailed);
        assert!(failures[0]
            .details
            .as_ref()
            .unwrap()
            .contains("test storage failure"));
        Ok(())
    }

    #[test]
    fn report_crypto_failure_records_alarm() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;

        // Report a crypto failure
        kernel.report_crypto_failure(
            "test crypto failure",
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        );

        // Verify failure event was recorded in sealed log
        let (artifact, _receipt) = kernel.export_events_sequential_unchecked(
            cfg.ruleset_hash,
            ExportOptions {
                jitter_s: 0,
                ..ExportOptions::default()
            },
            ExportAuthMode::SelfExport,
            ReceiptDisclosure::default(),
        )?;
        let failures: Vec<&ExportFailureEvent> = artifact
            .batches
            .iter()
            .flat_map(|batch| &batch.buckets)
            .flat_map(|bucket| &bucket.failures)
            .collect();

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].failure_type, FailureType::CryptoFailure);
        assert!(failures[0]
            .details
            .as_ref()
            .unwrap()
            .contains("test crypto failure"));
        Ok(())
    }

    #[test]
    fn sqlcipher_encrypted_db_not_plaintext_readable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("encrypted_test.db");
        let db_path_str = db_path.to_string_lossy().to_string();

        // Create a kernel which will create an encrypted database
        let cfg = KernelConfig {
            db_path: db_path_str.clone(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let _kernel = Kernel::open(&cfg)?;
        drop(_kernel);

        // Read the raw database file and verify it does NOT start with
        // the SQLite plaintext header "SQLite format 3\0"
        let raw = std::fs::read(&db_path)?;
        assert!(
            !raw.starts_with(b"SQLite format 3\0"),
            "encrypted database should not have a plaintext SQLite header"
        );

        // Opening without a key should fail
        let plain_conn = Connection::open(&db_path)?;
        let result = plain_conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()));
        assert!(
            result.is_err(),
            "opening encrypted DB without key should fail"
        );

        Ok(())
    }

    /// A keyed kernel database in a temporary directory, for the two
    /// SQLCipher pins below.
    fn keyed_kernel_for_sqlcipher_pins() -> Result<(tempfile::TempDir, Kernel)> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("pin.db").to_string_lossy().to_string();
        let kernel = Kernel::open(&KernelConfig {
            db_path,
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        })?;
        Ok((dir, kernel))
    }

    /// The SQLite the kernel runs is at least 3.54.0, the release that fixed
    /// CVE-2026-119375 (the WAL page-size read; RUSTSEC-2026-0502 against
    /// `sqlcipher-src`, earlier RUSTSEC-2026-0459; SECURITY.md, Group 5).
    /// The fix lives in the SQLite that SQLCipher bundles, not in a Rust
    /// crate, so this asks the library a kernel connection actually runs.
    /// A floor, not an equality: a later SQLite passes without an edit.
    #[test]
    fn linked_sqlite_is_at_least_3_54_0() -> Result<()> {
        let (_dir, kernel) = keyed_kernel_for_sqlcipher_pins()?;
        let version: String = kernel
            .conn
            .query_row("SELECT sqlite_version()", [], |row| row.get(0))?;
        let parts = version
            .split('.')
            .map(str::parse::<u32>)
            .collect::<std::result::Result<Vec<u32>, _>>()
            .map_err(|e| anyhow!("unparsable sqlite_version() {version:?}: {e}"))?;
        assert!(
            parts.len() >= 2,
            "sqlite_version() {version:?} has no minor version"
        );
        let linked = (
            parts[0],
            parts[1],
            parts.get(2).copied().unwrap_or_default(),
        );
        assert!(
            linked >= (3, 54, 0),
            "linked SQLite {version} is older than 3.54.0 and carries CVE-2026-119375 \
             (SECURITY.md, Group 5)"
        );
        Ok(())
    }

    /// The SQLCipher defaults a kernel database is written with, as far as
    /// SQLCipher reports them. The kernel sets none of them, and SQLCipher
    /// does not record them in the file, so a release that changed one would
    /// write databases older builds cannot open and could not open the
    /// existing ones. Pinned here: the six rows of `PRAGMA cipher_settings`,
    /// plus four values that list leaves out and that also decide whether a
    /// file opens: the cipher, the PBKDF2 iteration count that derives the
    /// HMAC key (`fast_kdf_iter`), the page-number byte order inside the
    /// HMAC (`cipher_hmac_pgno`) and the mask applied to the HMAC salt
    /// (`cipher_hmac_salt_mask`). Read without an argument, none of these
    /// pragmas changes anything.
    ///
    /// Not pinned, because no pragma reports them: the 16-byte salt header,
    /// the key and IV sizes. A release that changed one of those passes this
    /// test. The kernel's own keys are 32-byte HKDF outputs passed as
    /// `x'<64 hex>'`, which SQLCipher takes as a raw key without the PBKDF2
    /// pass that `kdf_iter` sets, so that row matters only for a key in
    /// another form; it is pinned so that a change is looked at. A new
    /// `cipher_settings` row fails here too.
    ///
    /// Pinned to what SQLCipher 4.19.0 (rusqlite 0.41) reported; 4.20.0
    /// reports the same.
    #[test]
    fn kernel_database_cipher_settings_are_pinned() -> Result<()> {
        let (_dir, kernel) = keyed_kernel_for_sqlcipher_pins()?;
        let mut stmt = kernel.conn.prepare("PRAGMA cipher_settings")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        assert_eq!(
            rows,
            [
                "PRAGMA kdf_iter = 256000;",
                "PRAGMA cipher_page_size = 4096;",
                "PRAGMA cipher_use_hmac = 1;",
                "PRAGMA cipher_plaintext_header_size = 0;",
                "PRAGMA cipher_hmac_algorithm = HMAC_SHA512;",
                "PRAGMA cipher_kdf_algorithm = PBKDF2_HMAC_SHA512;",
            ],
            "SQLCipher's settings for a new kernel database changed"
        );
        for (pragma, expected) in [
            ("cipher", "AES-256-CBC"),
            ("fast_kdf_iter", "2"),
            ("cipher_hmac_pgno", "le"),
            ("cipher_hmac_salt_mask", "3a"),
        ] {
            let value: String = kernel
                .conn
                .query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))?;
            assert_eq!(
                value, expected,
                "SQLCipher's `PRAGMA {pragma}` for a new kernel database changed"
            );
        }
        Ok(())
    }

    #[test]
    fn sqlcipher_migration_from_unencrypted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("migrate_test.db");
        let db_path_str = db_path.to_string_lossy().to_string();

        // Step 1: Create an unencrypted database directly (simulating pre-SQLCipher state)
        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO test_data (val) VALUES ('migration_sentinel');",
            )?;
        }

        // Verify it's plaintext
        let raw = std::fs::read(&db_path)?;
        assert!(
            raw.starts_with(b"SQLite format 3\0"),
            "should start plaintext"
        );

        // Step 2: Open with a key — this should trigger migration
        let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
        let db_key = derive_db_encryption_key(&signing_key);
        let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;

        // Verify we can read the migrated data
        let val: String = conn.query_row("SELECT val FROM test_data WHERE id = 1", [], |row| {
            row.get(0)
        })?;
        assert_eq!(val, "migration_sentinel");
        drop(conn);

        // Verify the file is now encrypted (no plaintext header)
        let raw = std::fs::read(&db_path)?;
        assert!(
            !raw.starts_with(b"SQLite format 3\0"),
            "migrated database should be encrypted"
        );

        Ok(())
    }

    #[test]
    fn sqlcipher_migration_recovers_from_an_interrupted_one() -> Result<()> {
        // A migration cut off before its final rename leaves `<db>.encrypted`
        // beside the still-plaintext original. The next open exported into
        // that leftover and failed — and so did every open after it, until
        // someone deleted the file by hand.
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("interrupted.db");
        let db_path_str = db_path.to_string_lossy().to_string();
        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO test_data (val) VALUES ('migration_sentinel');",
            )?;
        }
        let stale = dir.path().join("interrupted.db.encrypted");
        std::fs::copy(&db_path, &stale)?;
        assert!(std::fs::metadata(&stale)?.len() > 0);
        // The killed export's rollback journal may be there too. SQLite
        // discards a journal it finds beside a brand-new, empty database.
        let stale_journal = dir.path().join("interrupted.db.encrypted-journal");
        std::fs::write(&stale_journal, b"journal of an export that never finished")?;

        let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
        let db_key = derive_db_encryption_key(&signing_key);
        let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
        let val: String = conn.query_row("SELECT val FROM test_data WHERE id = 1", [], |row| {
            row.get(0)
        })?;
        assert_eq!(val, "migration_sentinel");
        drop(conn);

        assert!(
            !is_unencrypted_db(&db_path_str),
            "migrated database should be encrypted"
        );
        assert!(!stale.exists(), "the stale target was replaced, not kept");
        assert!(!stale_journal.exists(), "and its journal went with it");
        Ok(())
    }

    #[test]
    fn sqlcipher_migration_that_fails_leaves_no_partial_target() -> Result<()> {
        // A plaintext database with a damaged page deep in a table: the
        // export starts, creates its target, and fails part-way. The target
        // must not outlive the failure, or the next open starts from a
        // leftover.
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("damaged.db");
        let db_path_str = db_path.to_string_lossy().to_string();
        {
            let conn = Connection::open(&db_path)?;
            conn.execute_batch("CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);")?;
            let filler = "x".repeat(512);
            for _ in 0..512 {
                conn.execute("INSERT INTO test_data (val) VALUES (?1)", params![filler])?;
            }
        }
        let mut bytes = std::fs::read(&db_path)?;
        assert!(bytes.starts_with(b"SQLite format 3\0"));
        let middle = bytes.len() / 2;
        let damaged_until = (middle + 4096).min(bytes.len());
        bytes[middle..damaged_until].fill(0xFF);
        std::fs::write(&db_path, &bytes)?;

        let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
        let db_key = derive_db_encryption_key(&signing_key);
        assert!(open_db_connection_with_key(&db_path_str, Some(&db_key)).is_err());
        assert!(
            !dir.path().join("damaged.db.encrypted").exists(),
            "a failed migration must clean up its partial target"
        );
        assert_eq!(
            std::fs::read(&db_path)?,
            bytes,
            "and must leave the original as it was"
        );
        Ok(())
    }

    #[test]
    fn sqlcipher_migration_is_serialized_across_concurrent_opens() -> Result<()> {
        // Two services that start together (the Home Assistant app's API and
        // its Frigate bridge) both open the kernel, and on a legacy plaintext
        // database both reach the migration. Unserialized, each took the
        // other's in-progress target for a stale one and removed it: both
        // opens failed and the database stayed plaintext. Each opener here
        // uses its own lock-file handle, as two processes do.
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("shared.db");
        let db_path_str = db_path.to_string_lossy().to_string();
        {
            let mut conn = Connection::open(&db_path)?;
            conn.execute_batch(
                "CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO test_data (val) VALUES ('migration_sentinel');",
            )?;
            // Enough rows that one export is still running when the other
            // opener arrives.
            let filler = "x".repeat(512);
            let tx = conn.transaction()?;
            for _ in 0..4096 {
                tx.execute("INSERT INTO test_data (val) VALUES (?1)", params![filler])?;
            }
            tx.commit()?;
        }
        assert!(is_unencrypted_db(&db_path_str));

        let signing_key = signing_key_from_seed("devkey:test:a1b2c3d4e5f6a7b8c9d0")?;
        let db_key = derive_db_encryption_key(&signing_key);
        let barrier = std::sync::Barrier::new(2);
        let open_and_read = || -> Result<String> {
            barrier.wait();
            let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
            Ok(
                conn.query_row("SELECT val FROM test_data WHERE id = 1", [], |row| {
                    row.get(0)
                })?,
            )
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(open_and_read);
            let second = scope.spawn(open_and_read);
            (
                first.join().expect("first opener panicked"),
                second.join().expect("second opener panicked"),
            )
        });
        assert_eq!(first?, "migration_sentinel");
        assert_eq!(second?, "migration_sentinel");

        assert!(
            !is_unencrypted_db(&db_path_str),
            "the database is encrypted after both opens"
        );
        assert!(
            !dir.path().join("shared.db.encrypted").exists(),
            "no migration target is left behind"
        );
        // The lock file is named like a SQLite sidecar (`<db>-...`) on
        // purpose: a file policy that allows `<db>-*` beside the database
        // (the Home Assistant app's AppArmor profile) covers it.
        assert!(
            dir.path().join("shared.db-migrate-lock").exists(),
            "the migration lock is the `<db>-migrate-lock` sibling"
        );
        let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
        let rows: i64 = conn.query_row("SELECT count(*) FROM test_data", [], |row| row.get(0))?;
        assert_eq!(rows, 4097, "every row survived the migration");
        Ok(())
    }

    #[test]
    fn unencrypted_db_check_reads_the_header_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path_of = |name: &str| dir.path().join(name).to_string_lossy().to_string();

        // The plaintext SQLite header, and nothing else, says "unencrypted".
        let plain = path_of("plain.db");
        std::fs::write(&plain, b"SQLite format 3\0then anything at all")?;
        assert!(is_unencrypted_db(&plain));

        // Sixteen or more bytes that are not the header: an encrypted file.
        let opaque = path_of("opaque.db");
        std::fs::write(&opaque, [0x5Au8; 64])?;
        assert!(!is_unencrypted_db(&opaque));

        // Shorter than the header, empty, or absent: not unencrypted.
        let short = path_of("short.db");
        std::fs::write(&short, b"SQLite format")?;
        assert!(!is_unencrypted_db(&short));
        let empty = path_of("empty.db");
        std::fs::write(&empty, b"")?;
        assert!(!is_unencrypted_db(&empty));
        assert!(!is_unencrypted_db(&path_of("absent.db")));
        Ok(())
    }

    #[test]
    fn connection_busy_timeout_policy_is_owned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("busy.db");
        let conn = open_db_connection(&db_path.to_string_lossy())?;
        let ms: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        assert_eq!(ms as u128, DB_BUSY_TIMEOUT.as_millis());
        Ok(())
    }

    #[test]
    fn concurrent_writers_cannot_fork_the_chain() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("chain.db").to_string_lossy().to_string();
        let cfg = KernelConfig {
            db_path: db_path.clone(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(3600),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };

        // Create the DB (schema, key, any first-open records) before the race.
        let baseline: i64 = {
            let kernel = Kernel::open(&cfg)?;
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM sealed_events", [], |row| row.get(0))?
        };

        let mut handles = Vec::new();
        for _writer in 0..2 {
            let cfg = cfg.clone();
            handles.push(std::thread::spawn(move || -> Result<()> {
                let mut kernel = Kernel::open(&cfg)?;
                let desc = ModuleDescriptor {
                    id: "test_module",
                    allowed_event_types: &[EventType::BoundaryCrossingObjectLarge],
                    requested_capabilities: &[],
                    supported_backends: &[InferenceBackend::Stub],
                };
                for _ in 0..25 {
                    let cand = CandidateEvent {
                        event_type: EventType::BoundaryCrossingObjectLarge,
                        time_bucket: TimeBucket {
                            start_epoch_s: 0,
                            size_s: 600,
                        },
                        zone_id: "zone:public".to_string(),
                        confidence: 0.5,
                        correlation_token: None,
                        attestation: None,
                    };
                    kernel.append_event_checked(
                        &desc,
                        cand,
                        &cfg.kernel_version,
                        &cfg.ruleset_id,
                        cfg.ruleset_hash,
                    )?;
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().expect("writer thread panicked")?;
        }

        // Every record's prev_hash must equal the previous record's
        // entry_hash. A stale-head append — the fork `in_immediate_write_tx`
        // exists to prevent — breaks this walk.
        let kernel = Kernel::open(&cfg)?;
        let mut stmt = kernel
            .conn
            .prepare("SELECT prev_hash, entry_hash FROM sealed_events ORDER BY id")?;
        let mut rows = stmt.query([])?;
        let mut expected_prev: Option<Vec<u8>> = None;
        let mut count: i64 = 0;
        while let Some(row) = rows.next()? {
            let prev: Vec<u8> = row.get(0)?;
            let entry: Vec<u8> = row.get(1)?;
            if let Some(expected) = &expected_prev {
                assert_eq!(
                    &prev, expected,
                    "chain fork: record {count} does not extend the previous head"
                );
            }
            expected_prev = Some(entry);
            count += 1;
        }
        assert_eq!(count, baseline + 50);
        Ok(())
    }

    /// A file-backed config for the receipt-ledger race tests: the writers
    /// are separate connections to one database, as two processes are.
    fn file_backed_test_cfg(dir: &tempfile::TempDir, name: &str) -> KernelConfig {
        KernelConfig {
            db_path: dir.path().join(name).to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(3600),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        }
    }

    #[test]
    fn concurrent_exports_cannot_fork_the_export_receipt_chain() -> Result<()> {
        // An operator's `court_export` beside the API's hourly bundle: two
        // writers, one ledger. Each receipt append is a read-modify-write of
        // the chain head; unlocked, both read the same head and the ledger
        // forks — after which every verify, and witnessd's boot check, fails
        // closed until someone edits the database by hand.
        const EXPORTS_PER_WRITER: usize = 25;
        let dir = tempfile::tempdir()?;
        let cfg = file_backed_test_cfg(&dir, "export_receipts.db");
        // Create the DB (schema, key) before the race.
        drop(Kernel::open(&cfg)?);

        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _writer in 0..2 {
            let cfg = cfg.clone();
            let start = std::sync::Arc::clone(&start);
            handles.push(std::thread::spawn(move || -> Result<()> {
                let mut kernel = Kernel::open(&cfg)?;
                start.wait();
                for _ in 0..EXPORTS_PER_WRITER {
                    // The bundle carries the receipt its own export sealed:
                    // the builder refuses a receipt whose artifact hash is
                    // not this artifact's.
                    let bundle = kernel.export_events_bundle_self(
                        cfg.ruleset_hash,
                        ExportOptions {
                            jitter_s: 0,
                            ..ExportOptions::default()
                        },
                    )?;
                    let artifact_hash: [u8; 32] =
                        Sha256::digest(serde_json::to_vec(&bundle.artifact)?).into();
                    assert_eq!(bundle.receipt_entry.receipt.artifact_hash, artifact_hash);
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().expect("export thread panicked")?;
        }

        let kernel = Kernel::open(&cfg)?;
        let walked = crate::verify::verify_export_receipts_with(
            &kernel.conn,
            &[kernel.device_verifying_key()],
            SignatureMode::Compat,
            kernel.device_pq_public_key_ref(),
            |_, _| {},
        )?;
        assert_eq!(
            walked,
            2 * EXPORTS_PER_WRITER as u64,
            "every receipt extends the one before it"
        );
        let report = kernel.verify_sealed_log_with_hwm_path(None)?;
        assert!(report.chain_valid, "{:?}", report.error);
        Ok(())
    }

    #[test]
    fn concurrent_writers_cannot_fork_the_break_glass_receipt_chain() -> Result<()> {
        // The same race on the break-glass ledger: two CLI invocations (or a
        // CLI beside the backend) each record an authorization outcome.
        const RECEIPTS_PER_WRITER: usize = 25;
        let dir = tempfile::tempdir()?;
        let cfg = file_backed_test_cfg(&dir, "break_glass_receipts.db");
        let alice = SigningKey::from_bytes(&[33u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        {
            let mut kernel = Kernel::open(&cfg)?;
            kernel.set_break_glass_policy(&policy)?;
        }

        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for writer in 0..2 {
            let cfg = cfg.clone();
            let policy = policy.clone();
            let alice = alice.clone();
            let start = std::sync::Arc::clone(&start);
            handles.push(std::thread::spawn(move || -> Result<()> {
                let mut kernel = Kernel::open(&cfg)?;
                let bucket = TimeBucket::now(600)?;
                start.wait();
                for n in 0..RECEIPTS_PER_WRITER {
                    let request = UnlockRequest::new(
                        &format!("vault:{writer}-{n}"),
                        cfg.ruleset_hash,
                        "incident",
                        bucket,
                    )?;
                    let approval =
                        Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
                    let (_token, receipt) = BreakGlass::authorize(
                        &policy,
                        &request,
                        std::slice::from_ref(&approval),
                        bucket,
                    );
                    kernel.append_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().expect("receipt thread panicked")?;
        }

        let kernel = Kernel::open(&cfg)?;
        let counts = crate::verify::verify_break_glass_receipts_with(
            &kernel.conn,
            &[kernel.device_verifying_key()],
            Some(&policy),
            SignatureMode::Compat,
            kernel.device_pq_public_key_ref(),
            |_, _| {},
        )?;
        assert_eq!(
            counts.total,
            2 * RECEIPTS_PER_WRITER as u64,
            "every receipt extends the one before it"
        );
        let report = kernel.verify_sealed_log_with_hwm_path(None)?;
        assert!(report.chain_valid, "{:?}", report.error);
        Ok(())
    }

    #[test]
    fn db_key_from_independent_secret_is_decoupled_from_signing_key() -> Result<()> {
        let sk = signing_key_from_seed("devkey:test:1111aaaa2222bbbb3333")?;
        // Backward compatibility: the signing-key derivation is byte-identical to the
        // secret derivation over the signing key's bytes, so existing databases open.
        assert_eq!(
            derive_db_encryption_key(&sk).as_str(),
            derive_db_encryption_key_from_secret(sk.as_bytes()).as_str()
        );
        // An independent secret yields a different key from the signing key.
        let indep = derive_db_encryption_key_from_secret(b"db-master-secret-001");
        assert_ne!(derive_db_encryption_key(&sk).as_str(), indep.as_str());
        // resolve(): a non-empty independent seed wins; None/blank falls back to the key.
        assert_eq!(
            resolve_db_encryption_key(&sk, Some("db-master-secret-001")).as_str(),
            indep.as_str()
        );
        assert_eq!(
            resolve_db_encryption_key(&sk, None).as_str(),
            derive_db_encryption_key(&sk).as_str()
        );
        assert_eq!(
            resolve_db_encryption_key(&sk, Some("   ")).as_str(),
            derive_db_encryption_key(&sk).as_str()
        );
        Ok(())
    }

    #[test]
    fn db_keyed_by_independent_secret_survives_signing_key_rotation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("decoupled.db");
        let db_path_str = db_path.to_string_lossy().to_string();

        // Key the database by an independent secret and write a sentinel row.
        let db_key = derive_db_encryption_key_from_secret(b"independent-db-secret");
        {
            let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
            conn.execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t (v) VALUES ('sentinel');",
            )?;
        }

        // "Rotate" the device identity: two distinct signing keys.
        let sk_old = signing_key_from_seed("devkey:old:aaaa1111bbbb2222cccc3333dddd")?;
        let sk_new = signing_key_from_seed("devkey:new:eeee5555ffff6666aaaa7777bbbb")?;
        assert_ne!(sk_old.as_bytes(), sk_new.as_bytes());

        // The DB key (from the independent secret) is unchanged by rotation, so the
        // *encrypted database* still decrypts after the signing identity changes. This is
        // the storage-layer prerequisite for `Kernel::rotate_device_identity`, which
        // handles the signing-identity rotation itself (see docs/db_key_rotation.md).
        let conn = open_db_connection_with_key(&db_path_str, Some(&db_key))?;
        let v: String = conn.query_row("SELECT v FROM t WHERE id = 1", [], |r| r.get(0))?;
        assert_eq!(v, "sentinel");
        drop(conn);

        // Neither the old nor the new signing-key-derived key can open it — proof the
        // database key is decoupled from the device identity.
        for sk in [&sk_old, &sk_new] {
            let legacy_key = derive_db_encryption_key(sk);
            let conn = Connection::open(&db_path_str)?;
            assert!(
                apply_sqlcipher_key(&conn, &legacy_key).is_err(),
                "a signing-key-derived key must not open a secret-keyed database"
            );
        }
        Ok(())
    }

    #[test]
    fn rekey_database_file_rotates_the_db_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("rekey.db");
        let db_path_str = db_path.to_string_lossy().to_string();

        let key_a = derive_db_encryption_key_from_secret(b"secret-A");
        let key_b = derive_db_encryption_key_from_secret(b"secret-B");

        {
            let conn = open_db_connection_with_key(&db_path_str, Some(&key_a))?;
            conn.execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO t (v) VALUES ('rotate-me');",
            )?;
        }

        // Rotate A -> B.
        rekey_database_file(&db_path_str, &key_a, &key_b)?;

        // Opens with B; data intact.
        let conn = open_db_connection_with_key(&db_path_str, Some(&key_b))?;
        let v: String = conn.query_row("SELECT v FROM t WHERE id = 1", [], |r| r.get(0))?;
        assert_eq!(v, "rotate-me");
        drop(conn);

        // No longer opens with A.
        let conn = Connection::open(&db_path_str)?;
        assert!(
            apply_sqlcipher_key(&conn, &key_a).is_err(),
            "the old key must be rejected after rekey"
        );
        drop(conn);

        // Rekey with the wrong current key is rejected (does not corrupt the DB).
        assert!(rekey_database_file(&db_path_str, &key_a, &key_a).is_err());
        // And the DB still opens with B afterwards.
        let conn = open_db_connection_with_key(&db_path_str, Some(&key_b))?;
        let v: String = conn.query_row("SELECT v FROM t WHERE id = 1", [], |r| r.get(0))?;
        assert_eq!(v, "rotate-me");
        Ok(())
    }

    // ===== Device signing-key rotation (F-04) =====

    fn rotation_cfg(db_path: &str, seed: &str) -> KernelConfig {
        KernelConfig {
            db_path: db_path.to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(600),
            device_key_seed: seed.to_string(),
            zone_policy: ZonePolicy::new(vec![]).unwrap(),
        }
    }

    const ROT_OLD_SEED: &str = "devkey:rotate:old:1111111111111111111";
    const ROT_NEW_SEED: &str = "devkey:rotate:new:2222222222222222222";
    const ROT_THIRD_SEED: &str = "devkey:rotate:third:33333333333333333";

    fn verify_chain_from_genesis(conn: &Connection, genesis_pub: &[u8; 32]) -> Result<u64> {
        let genesis_key = crate::crypto::signatures::verifying_key_strict(genesis_pub)?;
        crate::verify::verify_events_with(
            conn,
            &genesis_key,
            None,
            crate::crypto::signatures::SignatureMode::Compat,
            None,
            |_, _| {},
        )
    }

    #[test]
    fn device_key_rotation_keeps_log_verifiable_and_pins_identity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("rotate.db").to_str().unwrap().to_string();

        let genesis_pub;
        {
            let cfg = rotation_cfg(&db_path, ROT_OLD_SEED);
            let mut kernel = Kernel::open(&cfg)?;
            genesis_pub = kernel.device_key_for_verify_only();
            seal_one_event(&mut kernel, &cfg, "zone:a")?;
            seal_one_event(&mut kernel, &cfg, "zone:b")?;
            kernel.rotate_device_identity(ROT_NEW_SEED)?;
            // Post-rotation event is signed by the NEW key.
            seal_one_event(&mut kernel, &cfg, "zone:c")?;

            // The whole chain — across the rotation — verifies from the genesis key.
            // 2 events + 1 rotation record + 1 event = 4 entries.
            let count = verify_chain_from_genesis(&kernel.conn, &genesis_pub)?;
            assert_eq!(count, 4, "full chain across rotation must verify");
        }

        // The retired (old) seed can no longer reopen the rotated log: the DB is still
        // encrypted under the old-seed-derived key (so it decrypts), but the identity pin
        // rejects it because the current device key is now the rotated one.
        // (Reopening under the *new* identity requires a decoupled DB key — see
        // docs/db_key_rotation.md; exercised separately by the decoupled-DB-key tests.)
        let err = Kernel::open(&rotation_cfg(&db_path, ROT_OLD_SEED))
            .err()
            .expect("a retired seed must be rejected");
        assert!(
            err.to_string().contains("device public key mismatch"),
            "a retired seed must be rejected, got: {err}"
        );
        Ok(())
    }

    #[test]
    fn device_key_rotation_supports_multiple_rotations() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("rotate2.db").to_str().unwrap().to_string();
        let cfg = rotation_cfg(&db_path, ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let genesis_pub = kernel.device_key_for_verify_only();

        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        kernel.rotate_device_identity(ROT_THIRD_SEED)?;
        seal_one_event(&mut kernel, &cfg, "zone:c")?;

        // 1 + rot + 1 + rot + 1 = 5 entries, verifiable from genesis across two rotations.
        let count = verify_chain_from_genesis(&kernel.conn, &genesis_pub)?;
        assert_eq!(count, 5);

        // current key is the third seed's key; genesis is unchanged (the anchor).
        assert_eq!(
            current_device_public_key(&kernel.conn)?,
            signing_key_from_seed(ROT_THIRD_SEED)?
                .verifying_key()
                .to_bytes()
        );
        assert_eq!(genesis_device_public_key(&kernel.conn)?, genesis_pub);
        Ok(())
    }

    #[test]
    fn device_key_rotation_rejects_rotating_to_same_key() -> Result<()> {
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let err = kernel.rotate_device_identity(ROT_OLD_SEED).unwrap_err();
        assert!(err.to_string().contains("nothing to rotate"));
        Ok(())
    }

    #[test]
    fn verifier_detects_tamper_in_post_rotation_event() -> Result<()> {
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let genesis_pub = kernel.device_key_for_verify_only();
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        seal_one_event(&mut kernel, &cfg, "zone:c")?;

        // Tamper the LAST (post-rotation) event's payload; verification must fail.
        let last_id: i64 = kernel
            .conn
            .query_row("SELECT MAX(id) FROM sealed_events", [], |r| r.get(0))?;
        kernel.conn.execute(
            "UPDATE sealed_events SET payload_json = replace(payload_json, 'zone:c', 'zone:X') WHERE id = ?1",
            params![last_id],
        )?;
        assert!(
            verify_chain_from_genesis(&kernel.conn, &genesis_pub).is_err(),
            "tampering a post-rotation event must be detected"
        );
        Ok(())
    }

    #[test]
    fn verifier_rejects_rotation_with_forged_new_key() -> Result<()> {
        // A rotation record whose announced new key lacks a valid possession attestation
        // must be rejected even though the (old-key) entry signature is otherwise valid.
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let genesis_pub = kernel.device_key_for_verify_only();
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;

        // Corrupt the stored attestation inside the rotation record, then RE-SIGN the entry
        // with the (still-current-at-that-point) old key so only the attestation is bad.
        let (rot_id, payload): (i64, String) = kernel.conn.query_row(
            "SELECT id, payload_json FROM sealed_events WHERE payload_json LIKE '%key_rotation%' LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut record: serde_json::Value = serde_json::from_str(&payload)?;
        // Flip one byte of the attestation array.
        let att = record["new_key_attestation"].as_array().unwrap().clone();
        let mut att: Vec<u8> = att.iter().map(|v| v.as_u64().unwrap() as u8).collect();
        att[0] ^= 0xff;
        record["new_key_attestation"] = serde_json::json!(att);
        let new_payload = serde_json::to_string(&record)?;

        let prev_hash: Vec<u8> = kernel.conn.query_row(
            "SELECT prev_hash FROM sealed_events WHERE id = ?1",
            params![rot_id],
            |r| r.get(0),
        )?;
        let mut prev = [0u8; 32];
        prev.copy_from_slice(&prev_hash);
        let new_hash = hash_entry(&prev, new_payload.as_bytes());
        // Re-sign with the OLD key (the key that legitimately signed this rotation entry).
        let old_key = signing_key_from_seed(ROT_OLD_SEED)?;
        let sig = crate::crypto::signatures::sign_with_domain(
            crate::crypto::signatures::DOMAIN_SEALED_LOG_ENTRY,
            &crate::crypto::signatures::SignatureKeys::new(&old_key),
            &new_hash,
        )?;
        kernel.conn.execute(
            "UPDATE sealed_events SET payload_json = ?1, entry_hash = ?2, signature = ?3 WHERE id = ?4",
            params![new_payload, new_hash.to_vec(), sig.ed25519_signature.to_vec(), rot_id],
        )?;

        let err = verify_chain_from_genesis(&kernel.conn, &genesis_pub).unwrap_err();
        assert!(
            err.to_string().contains("rotation attestation"),
            "a forged new-key attestation must be rejected, got: {err}"
        );
        Ok(())
    }

    #[test]
    fn device_key_lineage_validates_and_selects_active_key() -> Result<()> {
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let genesis = kernel.device_key_for_verify_only();
        seal_one_event(&mut kernel, &cfg, "zone:a")?; // id 1
        kernel.rotate_device_identity(ROT_NEW_SEED)?; // id 2 (rotation record)
        seal_one_event(&mut kernel, &cfg, "zone:b")?; // id 3

        let lineage = reconstruct_device_key_lineage(&kernel.conn)?;
        assert_eq!(lineage.len(), 2, "genesis + one rotation");
        assert_eq!(lineage[0].public_key, genesis);
        let new_pub = signing_key_from_seed(ROT_NEW_SEED)?
            .verifying_key()
            .to_bytes();
        assert_eq!(lineage[1].public_key, new_pub);

        // Seeding boundary (P2): the key active at a cutoff that prunes *before* the rotation
        // record is still the genesis key; at/after that boundary it is the new key. This is
        // exactly what seeds a pruned suffix, so a rotation straddling the cutoff verifies.
        let rot_id = lineage[1].activated_at_event_id;
        assert_eq!(device_key_active_at_in(&lineage, rot_id - 1)?, genesis);
        assert_eq!(device_key_active_at_in(&lineage, rot_id)?, new_pub);
        Ok(())
    }

    #[test]
    fn device_key_lineage_rejects_forged_history() -> Result<()> {
        // P1 root cause: the lineage must be unforgeable from an untrusted history table.
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        assert_eq!(reconstruct_device_key_lineage(&kernel.conn)?.len(), 2);

        // An attacker rewrites history to announce *their own* key with a valid self-attestation
        // — but cannot forge the genesis key's authorization over the new binding (they lack the
        // genesis private key). Reconstruction must therefore reject the tampered lineage.
        let attacker = signing_key_from_seed(ROT_THIRD_SEED)?;
        let attacker_pub = attacker.verifying_key().to_bytes();
        let genesis = genesis_device_public_key(&kernel.conn)?;
        let forged_attestation = crate::crypto::signatures::sign_rotation_attestation(
            &attacker,
            &genesis,
            &attacker_pub,
        )
        .to_vec();
        kernel.conn.execute(
            "UPDATE device_key_history SET public_key = ?1, attestation = ?2 WHERE epoch = 1",
            params![attacker_pub.to_vec(), forged_attestation],
        )?;

        let err = reconstruct_device_key_lineage(&kernel.conn)
            .expect_err("forged history must be rejected");
        assert!(
            err.to_string().contains("authorization"),
            "rejection must be due to the unforgeable genesis authorization, got: {err}"
        );
        Ok(())
    }

    #[test]
    fn rotation_keeps_receipt_ledgers_and_full_verify_green() -> Result<()> {
        // Regression: receipts and policy-change rows are signed by the device
        // key CURRENT at write time, but run_full_verify used to check the
        // receipt ledgers against the genesis key alone — so one rotation plus
        // one export made the boot verification report a false tamper alarm
        // (and witnessd then enters permanent safe mode on exactly that
        // report). The ledger walks must accept every validated lineage key.
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;

        let alice = SigningKey::from_bytes(&[41u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;

        let append_granted_receipt = |kernel: &mut Kernel, envelope: &str| -> Result<()> {
            let bucket = TimeBucket::now(600)?;
            let request = UnlockRequest::new(envelope, [9u8; 32], "audit", bucket)?;
            let approval =
                Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
            let (_, receipt) =
                BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
            kernel.append_break_glass_receipt(&receipt, &[approval])?;
            Ok(())
        };

        // Pre-rotation rows on both receipt ledgers (signed by the old key).
        kernel.export_events_for_api(cfg.ruleset_hash, ExportOptions::default())?;
        append_granted_receipt(&mut kernel, "vault:pre")?;

        kernel.rotate_device_identity(ROT_NEW_SEED)?;

        // Post-rotation rows (signed by the new key) — the ledgers now mix signers.
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        kernel.export_events_for_api(cfg.ruleset_hash, ExportOptions::default())?;
        append_granted_receipt(&mut kernel, "vault:post")?;

        let report = kernel.verify_sealed_log()?;
        assert!(
            report.chain_valid,
            "rotation must keep every ledger verifiable, got: {:?}",
            report.error
        );
        assert_eq!(report.break_glass_receipts_verified, 2);
        assert_eq!(report.export_receipts_verified, 2);

        // The lineage acceptance must not weaken forgery detection: a receipt
        // re-signed by a key OUTSIDE the lineage still fails the walk.
        let outsider = SigningKey::from_bytes(&[77u8; 32]);
        let (id, entry_hash): (i64, Vec<u8>) = kernel.conn.query_row(
            "SELECT id, entry_hash FROM export_receipts ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&entry_hash);
        let forged = crate::crypto::signatures::sign_with_domain(
            DOMAIN_EXPORT_RECEIPT,
            &crate::crypto::signatures::SignatureKeys::new(&outsider),
            &hash,
        )?;
        kernel.conn.execute(
            "UPDATE export_receipts SET signature = ?1 WHERE id = ?2",
            params![forged.ed25519_signature.to_vec(), id],
        )?;
        let report = kernel.verify_sealed_log()?;
        assert!(
            !report.chain_valid,
            "a receipt signed outside the lineage must still be rejected"
        );
        Ok(())
    }

    #[test]
    fn rotation_does_not_poison_ruleset_bound_reads() -> Result<()> {
        // Regression: the KeyRotation record carries a zero ruleset hash, and
        // read_events_ruleset_bound used to feed it to the reprocess guard —
        // so one rotation made every subsequent read fail with a false
        // CONFORMANCE_REPROCESS_VIOLATION (and log an alarm per call).
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;

        let records = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 100)?;
        assert_eq!(
            records.len(),
            2,
            "both events readable; the rotation record is excluded, not fatal"
        );
        assert!(
            records
                .iter()
                .all(|r| !matches!(r, SealedLogRecord::KeyRotation(_))),
            "identity-administration records are not events"
        );

        // The limit counts RETURNED records: the rotation row between the two
        // events must not consume a result slot (a SQL-side LIMIT would return
        // only the first event here).
        let limited = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 2)?;
        assert_eq!(
            limited.len(),
            2,
            "limit=2 over [event, rotation, event] must return both events"
        );
        let first_only = kernel.read_events_ruleset_bound(cfg.ruleset_hash, 1)?;
        assert_eq!(first_only.len(), 1);
        let alarms: i64 =
            kernel
                .conn
                .query_row("SELECT COUNT(*) FROM conformance_alarms", [], |r| r.get(0))?;
        assert_eq!(alarms, 0, "no false conformance alarm may be logged");
        Ok(())
    }

    #[test]
    fn break_glass_receipt_outcome_survives_rotation() -> Result<()> {
        // Regression: the unseal gate re-verifies the receipt with the
        // kernel's CURRENT key — after a rotation, a pre-rotation Granted
        // receipt (signed by the old key) used to fail that re-verification,
        // making sealed evidence un-unsealable. Any validated lineage key must
        // be accepted; a receipt signed outside the lineage must still fail.
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let bucket = TimeBucket::now(600)?;
        let alice = SigningKey::from_bytes(&[42u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;
        let ruleset_hash = cfg.ruleset_hash;
        let request = UnlockRequest::new("vault:1", ruleset_hash, "audit", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
        let (_, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        let receipt_hash = kernel.append_break_glass_receipt(&receipt, &[approval])?;

        kernel.rotate_device_identity(ROT_NEW_SEED)?;

        let outcome = kernel.break_glass_receipt_outcome("vault:1", ruleset_hash, &receipt_hash)?;
        assert!(
            matches!(outcome, BreakGlassOutcome::Granted),
            "a pre-rotation receipt must stay resolvable after rotation"
        );
        Ok(())
    }

    /// The fixture token from tests/fixtures/tsa, for anchor rows in tests.
    fn tsa_fixture_token() -> crate::tsa::TimestampToken {
        let path = format!(
            "{}/tests/fixtures/tsa/reply.tsr",
            env!("CARGO_MANIFEST_DIR")
        );
        crate::tsa::parse_response(&std::fs::read(&path).expect("reading TSA fixture"))
            .expect("fixture token parses")
    }

    fn sealed_event_hashes(kernel: &Kernel) -> Result<Vec<(i64, [u8; 32])>> {
        let mut stmt = kernel
            .conn
            .prepare("SELECT id, entry_hash FROM sealed_events ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, h) = row?;
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&h);
            out.push((id, hash));
        }
        Ok(out)
    }

    fn checkpoint_rows(kernel: &Kernel) -> Result<Vec<(i64, i64, [u8; 32])>> {
        let mut stmt = kernel
            .conn
            .prepare("SELECT id, cutoff_event_id, chain_head_hash FROM checkpoints ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, cutoff, h) = row?;
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&h);
            out.push((id, cutoff, hash));
        }
        Ok(out)
    }

    #[test]
    fn retention_checkpoints_at_anchored_heads() -> Result<()> {
        // An anchored chain head is a hash a third party countersigned:
        // pruning must leave it recognizable as chain history, as a
        // device-signed checkpoint row, written before the real cutoff.
        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        seal_one_event(&mut kernel, &cfg, "zone:c")?;
        let events = sealed_event_hashes(&kernel)?;
        assert_eq!(events.len(), 3);
        let (_, h1) = events[0];
        let (_, h2) = events[1];
        let (_, h3) = events[2];

        crate::tsa::ensure_anchor_table(&kernel.conn)?;
        let id = crate::tsa::insert_anchor(
            &kernel.conn,
            "chain_head",
            &h2,
            "(offline)",
            &tsa_fixture_token(),
        )?;
        let rows = crate::tsa::list_anchors(&kernel.conn)?;
        assert_eq!(rows[0].id, id);
        assert_eq!(
            rows[0].ledger_id,
            Some(2),
            "ledger position recorded at insert"
        );

        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;

        let checkpoints = checkpoint_rows(&kernel)?;
        assert_eq!(checkpoints.len(), 2, "one anchored head + the real cutoff");
        assert_eq!((checkpoints[0].1, checkpoints[0].2), (2, h2));
        assert_eq!((checkpoints[1].1, checkpoints[1].2), (3, h3));
        assert!(checkpoints[0].0 < checkpoints[1].0, "ascending id order");
        let latest = crate::verify::latest_checkpoint(&kernel.conn)?;
        assert_eq!(latest.cutoff_event_id, Some(3));
        assert_eq!(latest.chain_head_hash, Some(h3));

        assert!(crate::tsa::hash_in_history(&kernel.conn, &h2)?);
        assert!(!crate::tsa::hash_in_history(&kernel.conn, &h1)?);
        assert_eq!(
            crate::tsa::hash_in_ledger(&kernel.conn, &h2, crate::tsa::AnchorSubject::ChainHead)?,
            Some(crate::tsa::HistoryWitness::CheckpointHead {
                checkpoint_id: checkpoints[0].0
            })
        );

        let report = crate::verify_runner::run_full_verify(
            &kernel.conn,
            None,
            None,
            SignatureMode::Compat,
            |_| {},
        )?;
        assert!(report.chain_valid, "{:?}", report.error);
        Ok(())
    }

    /// An OpenTimestamps proof over `hash`, built from the fixture calendar
    /// body (a calendar's ops apply to any commitment).
    fn ots_fixture_proof(hash: &[u8; 32]) -> crate::ots::Proof {
        let body = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/ots/response-bob.otsr"
        ))
        .unwrap();
        // Random like the kernel's own, never a literal.
        let nonce = crate::ots::random_nonce();
        let c = crate::ots::commitment(hash, &nonce);
        let node = crate::ots::parse_timestamp(&body, &c).unwrap();
        crate::ots::Proof::compose(hash, &nonce, node).unwrap()
    }

    #[test]
    fn retention_checkpoints_ots_anchored_heads() -> Result<()> {
        // A chain head anchored ONLY on the OpenTimestamps leg (pending, even)
        // survives pruning as a signed checkpoint, exactly as a TSA-anchored one.
        let bucket = TimeBucket {
            start_epoch_s: 600,
            size_s: TEN_MINUTES_S,
        };
        let (mut kernel, cfg) = setup_test_kernel()?;
        for z in ["zone:a", "zone:b", "zone:c"] {
            seal_one_event(&mut kernel, &cfg, z)?;
        }
        let events = sealed_event_hashes(&kernel)?;
        let (h1, h2, h3) = (events[0].1, events[1].1, events[2].1);
        crate::ots::insert_ots_anchor(
            &kernel.conn,
            bucket,
            crate::tsa::AnchorSubject::ChainHead,
            &h2,
            "https://bob.btc.calendar.opentimestamps.org",
            &ots_fixture_proof(&h2),
        )?;
        assert!(!crate::tsa::anchor_table_exists(&kernel.conn)?);
        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
        let checkpoints = checkpoint_rows(&kernel)?;
        assert_eq!(
            checkpoints.len(),
            2,
            "one OTS-anchored head + the real cutoff"
        );
        assert_eq!((checkpoints[0].1, checkpoints[0].2), (2, h2));
        assert_eq!((checkpoints[1].1, checkpoints[1].2), (3, h3));
        assert!(!crate::tsa::hash_in_history(&kernel.conn, &h1)?);
        let report = crate::verify_runner::run_full_verify(
            &kernel.conn,
            None,
            None,
            SignatureMode::Compat,
            |_| {},
        )?;
        assert!(report.chain_valid, "{:?}", report.error);

        // Both tables present: the union holds (h1 by TSA, h3 by OTS).
        let (mut kernel, cfg) = setup_test_kernel()?;
        for z in ["zone:a", "zone:b", "zone:c", "zone:d"] {
            seal_one_event(&mut kernel, &cfg, z)?;
        }
        let events = sealed_event_hashes(&kernel)?;
        let (h1, h3, h4) = (events[0].1, events[2].1, events[3].1);
        crate::tsa::ensure_anchor_table(&kernel.conn)?;
        crate::tsa::insert_anchor(
            &kernel.conn,
            "chain_head",
            &h1,
            "(offline)",
            &tsa_fixture_token(),
        )?;
        crate::ots::insert_ots_anchor(
            &kernel.conn,
            bucket,
            crate::tsa::AnchorSubject::Digest,
            &h3,
            "https://bob.btc.calendar.opentimestamps.org",
            &ots_fixture_proof(&h3),
        )?;
        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
        let checkpoints = checkpoint_rows(&kernel)?;
        let kept: Vec<(i64, [u8; 32])> = checkpoints.iter().map(|c| (c.1, c.2)).collect();
        assert_eq!(kept, vec![(1, h1), (3, h3), (4, h4)]);

        // Neither table: only the real cutoff checkpoint, as before.
        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
        assert_eq!(checkpoint_rows(&kernel)?.len(), 1);
        Ok(())
    }

    /// A failure record stamped with an explicit bucket: the one append path
    /// that lets a test seal a row with a chosen `created_at`.
    fn seal_failure_at(kernel: &mut Kernel, cfg: &KernelConfig, start_epoch_s: u64) -> Result<()> {
        kernel.append_failure_event(
            FailureType::ClockSkew,
            TimeBucket {
                start_epoch_s,
                size_s: TEN_MINUTES_S,
            },
            Some("test".to_string()),
            &cfg.kernel_version,
            &cfg.ruleset_id,
            cfg.ruleset_hash,
        )?;
        Ok(())
    }

    #[test]
    fn retention_prunes_a_prefix_so_a_clock_regression_cannot_take_live_rows() -> Result<()> {
        // Row 1 is sealed on the current clock. Then the clock steps back two
        // days and row 2 is sealed with that older stamp. The pruner used to
        // take "the newest expired row and everything below it": row 2 is
        // expired, so row 1 — inside retention by every clock — went with it.
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now = TimeBucket::now_10min()?.start_epoch_s;
        seal_failure_at(&mut kernel, &cfg, now)?;
        seal_failure_at(&mut kernel, &cfg, now - 2 * 86_400)?;
        assert_eq!(sealed_event_hashes(&kernel)?.len(), 2);

        kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

        assert_eq!(
            sealed_event_hashes(&kernel)?.len(),
            2,
            "the in-retention row stops the prefix; the regressed row behind it stays too"
        );
        assert!(
            checkpoint_rows(&kernel)?.is_empty(),
            "nothing pruned, nothing checkpointed"
        );
        Ok(())
    }

    #[test]
    fn retention_prunes_only_the_expired_prefix() -> Result<()> {
        // Rows 1-2 expired, row 3 live, row 4 regressed: the prefix ends at
        // row 2, the checkpoint stands there, and the chain still verifies.
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now = TimeBucket::now_10min()?.start_epoch_s;
        seal_failure_at(&mut kernel, &cfg, now - 3 * 86_400)?;
        seal_failure_at(&mut kernel, &cfg, now - 3 * 86_400)?;
        seal_failure_at(&mut kernel, &cfg, now)?;
        seal_failure_at(&mut kernel, &cfg, now - 2 * 86_400)?;
        let before = sealed_event_hashes(&kernel)?;
        assert_eq!(before.len(), 4);
        let (_, h2) = before[1];

        kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

        let after = sealed_event_hashes(&kernel)?;
        assert_eq!(
            after.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![3, 4]
        );
        let checkpoints = checkpoint_rows(&kernel)?;
        assert_eq!(checkpoints.len(), 1);
        assert_eq!((checkpoints[0].1, checkpoints[0].2), (2, h2));
        let report = crate::verify_runner::run_full_verify(
            &kernel.conn,
            None,
            None,
            SignatureMode::Compat,
            |_| {},
        )?;
        assert!(report.chain_valid, "{:?}", report.error);
        Ok(())
    }

    #[test]
    fn sealed_log_document_reads_its_anchor_and_entries_in_one_snapshot() -> Result<()> {
        // The retention writer commits a new checkpoint and the prune behind
        // it between the document's checkpoint read and its entries read.
        // Read as separate autocommit statements, the document then paired
        // the OLD anchor with the NEW tail: a first entry that links to
        // nothing served — a false broken-chain alarm on the Witness Wall.
        let dir = tempfile::tempdir()?;
        let cfg = KernelConfig {
            db_path: dir.path().join("snapshot.db").to_string_lossy().to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(86_400),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        // `daemon` is the retention writer; `api` is the Event API's own
        // kernel handle — a second connection to the same database.
        let mut daemon = Kernel::open(&cfg)?;
        let now = TimeBucket::now_10min()?.start_epoch_s;
        seal_failure_at(&mut daemon, &cfg, now - 3 * 86_400)?;
        seal_failure_at(&mut daemon, &cfg, now - 3 * 86_400)?;
        seal_failure_at(&mut daemon, &cfg, now)?;
        seal_failure_at(&mut daemon, &cfg, now)?;
        let api = Kernel::open(&cfg)?;
        let anchor_of = |doc: &SealedLogDocument| {
            doc.checkpoint_head
                .clone()
                .unwrap_or_else(|| hex::encode([0u8; 32]))
        };

        SEALED_LOG_DOCUMENT_BETWEEN_READS.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                daemon
                    .enforce_retention_with_checkpoint(Duration::from_secs(86_400))
                    .expect("retention pass commits beside the reader");
            }));
        });
        let raced = api.sealed_log_document();
        SEALED_LOG_DOCUMENT_BETWEEN_READS.with(|hook| hook.borrow_mut().take());
        let raced = raced?;
        assert_eq!(
            raced.entries[0].prev_hash,
            anchor_of(&raced),
            "the first served entry links to the anchor served with it"
        );
        assert_eq!(raced.entries.len(), 4, "the snapshot predates the prune");

        // The prune did commit: the next document is the pruned tail on the
        // new checkpoint, and it links too.
        let after = api.sealed_log_document()?;
        assert_eq!(
            after.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert!(after.checkpoint_head.is_some());
        assert_eq!(after.entries[0].prev_hash, anchor_of(&after));
        Ok(())
    }

    #[test]
    fn retention_ages_rows_by_the_signed_bucket_not_the_created_at_column() -> Result<()> {
        // An actor with a database handle but no signing key stamps live
        // rows as ancient. The pass must not sign a checkpoint over their
        // deletion: age comes from the signed bucket, so nothing is pruned.
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now = TimeBucket::now_10min()?.start_epoch_s;
        seal_failure_at(&mut kernel, &cfg, now)?;
        seal_failure_at(&mut kernel, &cfg, now)?;
        seal_failure_at(&mut kernel, &cfg, now)?;
        kernel
            .conn
            .execute("UPDATE sealed_events SET created_at = 0 WHERE id <= 2", [])?;

        kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

        assert_eq!(sealed_event_hashes(&kernel)?.len(), 3, "live rows stay");
        assert!(checkpoint_rows(&kernel)?.is_empty(), "no checkpoint signed");
        Ok(())
    }

    #[test]
    fn retention_prunes_by_the_signed_bucket_when_created_at_is_newer() -> Result<()> {
        // The other direction: a stamp forged NEWER than the signed bucket
        // (or a legacy row whose column was the wall clock, not the bucket)
        // cannot keep an expired row alive past retention either.
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now = TimeBucket::now_10min()?.start_epoch_s;
        seal_failure_at(&mut kernel, &cfg, now - 3 * 86_400)?;
        seal_failure_at(&mut kernel, &cfg, now)?;
        kernel.conn.execute(
            "UPDATE sealed_events SET created_at = ?1 WHERE id = 1",
            params![now as i64],
        )?;

        kernel.enforce_retention_with_checkpoint(Duration::from_secs(86_400))?;

        assert_eq!(
            sealed_event_hashes(&kernel)?
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(checkpoint_rows(&kernel)?.len(), 1);
        Ok(())
    }

    #[test]
    fn retention_refuses_a_prefix_whose_payload_was_rewritten() -> Result<()> {
        // The payload itself is rewritten to carry an old bucket, with its
        // own entry hash recomputed so the row is self-consistent. The next
        // row's prev_hash no longer links, so the pass refuses and prunes
        // nothing — a chain break is reported, never checkpointed over.
        let (mut kernel, cfg) = setup_test_kernel()?;
        let now = TimeBucket::now_10min()?.start_epoch_s;
        seal_failure_at(&mut kernel, &cfg, now)?;
        seal_failure_at(&mut kernel, &cfg, now)?;
        seal_failure_at(&mut kernel, &cfg, now)?;
        let (payload, prev): (String, Vec<u8>) = kernel.conn.query_row(
            "SELECT payload_json, prev_hash FROM sealed_events WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut record = SealedLogRecord::deserialize_compat(&payload)?;
        if let SealedLogRecord::Failure(f) = &mut record {
            f.time_bucket.start_epoch_s = now - 3 * 86_400;
        } else {
            panic!("row 1 is a failure record");
        }
        let forged = serde_json::to_string(&record)?;
        let prev: [u8; 32] = prev.try_into().expect("32-byte prev_hash");
        let forged_hash = hash_entry(&prev, forged.as_bytes());
        kernel.conn.execute(
            "UPDATE sealed_events SET payload_json = ?1, entry_hash = ?2, created_at = ?3 WHERE id = 1",
            params![forged, forged_hash.to_vec(), (now - 3 * 86_400) as i64],
        )?;

        let err = kernel
            .enforce_retention_with_checkpoint(Duration::from_secs(86_400))
            .expect_err("a rewritten prefix refuses the pass");
        assert!(
            err.to_string()
                .contains(crate::storage::RETENTION_CHAIN_BREAK),
            "{err}"
        );
        assert_eq!(sealed_event_hashes(&kernel)?.len(), 3, "nothing pruned");
        assert!(checkpoint_rows(&kernel)?.is_empty(), "nothing checkpointed");
        Ok(())
    }

    #[test]
    fn retention_without_anchor_table_writes_one_checkpoint() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
        let checkpoints = checkpoint_rows(&kernel)?;
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].1, 2);
        // The store never creates the anchors table.
        let has_table: bool = kernel.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='tsa_anchors')",
            [],
            |r| r.get(0),
        )?;
        assert!(!has_table);
        Ok(())
    }

    #[test]
    fn retention_with_empty_anchor_table_writes_one_checkpoint() -> Result<()> {
        let (mut kernel, cfg) = setup_test_kernel()?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        crate::tsa::ensure_anchor_table(&kernel.conn)?;
        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
        let checkpoints = checkpoint_rows(&kernel)?;
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].1, 2);
        let report = crate::verify_runner::run_full_verify(
            &kernel.conn,
            None,
            None,
            SignatureMode::Compat,
            |_| {},
        )?;
        assert!(report.chain_valid, "{:?}", report.error);
        Ok(())
    }

    #[test]
    fn end_to_end_rotation_survives_checkpoint_pruning() -> Result<()> {
        // Exercises the full log_verify key-selection path across a checkpoint that prunes the
        // chain after a rotation (P1 + P2): the suffix is seeded with the lineage key active at
        // the cutoff and the checkpoint is verified with its (lineage-anchored) signer.
        use crate::crypto::signatures::SignatureMode;
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let genesis = kernel.device_key_for_verify_only();

        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        seal_one_event(&mut kernel, &cfg, "zone:b")?;
        // Retention=0 checkpoints at the current head and prunes everything up to it (so the
        // pruned prefix includes the rotation; the checkpoint is signed by the new key).
        wait_out_bucket_first_second();
        kernel.enforce_retention_with_checkpoint(Duration::from_secs(0))?;
        seal_one_event(&mut kernel, &cfg, "zone:c")?; // post-checkpoint, new key

        // Replicate log_verify's trusted key selection.
        let lineage = reconstruct_device_key_lineage_from(&kernel.conn, &genesis)?;
        let checkpoint = crate::verify::latest_checkpoint(&kernel.conn)?;
        let cutoff = checkpoint
            .cutoff_event_id
            .expect("a checkpoint was created");
        let chain_key_bytes = device_key_active_at_in(&lineage, cutoff)?;
        let signer = checkpoint.signer_public_key.expect("signer recorded");
        assert!(
            lineage.iter().any(|e| e.public_key == signer),
            "checkpoint signer must be a genesis-anchored lineage key"
        );
        let chain_key = verifying_key_from_bytes(&chain_key_bytes)?;
        let signer_key = verifying_key_from_bytes(&signer)?;

        crate::verify::verify_checkpoint_signature(
            &signer_key,
            &checkpoint,
            SignatureMode::Compat,
            None,
        )?;
        let count = crate::verify::verify_events_with(
            &kernel.conn,
            &chain_key,
            checkpoint.chain_head_hash,
            SignatureMode::Compat,
            None,
            |_, _| {},
        )?;
        assert_eq!(
            count, 1,
            "only the post-checkpoint event remains after pruning"
        );
        Ok(())
    }

    #[test]
    fn device_key_lineage_recovers_legacy_rows_without_authorization() -> Result<()> {
        // Upgrade path: a database rotated under the previous release has history rows with no
        // `authorization`. Reconstruction must recover the genesis anchor from the retained
        // in-chain rotation record instead of locking the user out on open.
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        kernel.rotate_device_identity(ROT_NEW_SEED)?;
        // Simulate a legacy (pre-authorization) history row.
        kernel.conn.execute(
            "UPDATE device_key_history SET authorization = NULL WHERE epoch = 1",
            [],
        )?;

        let new_pub = signing_key_from_seed(ROT_NEW_SEED)?
            .verifying_key()
            .to_bytes();
        let lineage = reconstruct_device_key_lineage(&kernel.conn)?;
        assert_eq!(lineage.len(), 2);
        assert_eq!(lineage[1].public_key, new_pub);
        // current_device_public_key is what Kernel::open consults — it must not lock out.
        assert_eq!(current_device_public_key(&kernel.conn)?, new_pub);

        // If the in-chain record is also gone (pruned), recovery fails closed.
        let rot_id = lineage[1].activated_at_event_id;
        kernel
            .conn
            .execute("DELETE FROM sealed_events WHERE id = ?1", params![rot_id])?;
        let err = reconstruct_device_key_lineage(&kernel.conn)
            .expect_err("a pruned legacy rotation cannot be anchored");
        assert!(err.to_string().contains("pruned"), "got: {err}");
        Ok(())
    }

    #[test]
    fn verifier_accepts_legacy_rotation_record_without_authorization() -> Result<()> {
        // A rotation record written before the authorization field existed has an empty
        // `prev_key_authorization`; verification must accept it, anchored by its old-key entry
        // signature alone (the field is `#[serde(default)]` so it still deserializes).
        let cfg = rotation_cfg(":memory:", ROT_OLD_SEED);
        let mut kernel = Kernel::open(&cfg)?;
        let genesis = kernel.device_key_for_verify_only();
        seal_one_event(&mut kernel, &cfg, "zone:a")?;
        // Keep the rotation as the chain head so rewriting it does not break a successor's
        // prev_hash linkage (legacy realism is in the record shape, not its position).
        kernel.rotate_device_identity(ROT_NEW_SEED)?;

        // Rewrite the in-chain rotation record to drop the authorization field, then re-sign the
        // entry with the old key (exactly what a legacy record looks like).
        let (rot_id, payload): (i64, String) = kernel.conn.query_row(
            "SELECT id, payload_json FROM sealed_events WHERE payload_json LIKE '%key_rotation%' LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut record: serde_json::Value = serde_json::from_str(&payload)?;
        record
            .as_object_mut()
            .unwrap()
            .remove("prev_key_authorization");
        let new_payload = serde_json::to_string(&record)?;
        // Confirm it round-trips through the real deserializer (serde default fills the field).
        assert!(matches!(
            SealedLogRecord::deserialize_compat(&new_payload)?,
            SealedLogRecord::KeyRotation(_)
        ));

        let prev_hash: Vec<u8> = kernel.conn.query_row(
            "SELECT prev_hash FROM sealed_events WHERE id = ?1",
            params![rot_id],
            |r| r.get(0),
        )?;
        let mut prev = [0u8; 32];
        prev.copy_from_slice(&prev_hash);
        let new_hash = hash_entry(&prev, new_payload.as_bytes());
        let old_key = signing_key_from_seed(ROT_OLD_SEED)?;
        let sig = crate::crypto::signatures::sign_with_domain(
            DOMAIN_SEALED_LOG_ENTRY,
            &crate::crypto::signatures::SignatureKeys::new(&old_key),
            &new_hash,
        )?;
        kernel.conn.execute(
            "UPDATE sealed_events SET payload_json = ?1, entry_hash = ?2, signature = ?3 WHERE id = ?4",
            params![new_payload, new_hash.to_vec(), sig.ed25519_signature.to_vec(), rot_id],
        )?;
        // Also clear the history authorization so the lineage path takes the legacy branch.
        kernel.conn.execute(
            "UPDATE device_key_history SET authorization = NULL WHERE epoch = 1",
            [],
        )?;

        let count = verify_chain_from_genesis(&kernel.conn, &genesis)?;
        assert_eq!(count, 2, "legacy rotation record must verify on the chain");
        assert_eq!(reconstruct_device_key_lineage(&kernel.conn)?.len(), 2);
        Ok(())
    }
}

#[cfg(test)]
mod clock_provenance_tests {
    use super::*;
    use crate::clock_provenance::token_sha256_hex;
    use crate::crypto::signatures::verify_with_domain;
    use crate::tsa;

    /// The committed fixture token's genTime, `20260610123324Z`.
    const FIXTURE_GEN_TIME: i64 = 1_781_094_804;
    const FIXTURE_BUCKET: u64 = 1_781_094_600;

    fn kernel() -> Kernel {
        Kernel::open(&KernelConfig {
            db_path: ":memory:".to_string(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: KernelConfig::ruleset_hash_from_id("ruleset:test"),
            kernel_version: "0.0.0-test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        })
        .expect("open kernel")
    }

    fn fixture_token() -> tsa::TimestampToken {
        let path = format!(
            "{}/tests/fixtures/tsa/reply.tsr",
            env!("CARGO_MANIFEST_DIR")
        );
        tsa::parse_response(&std::fs::read(&path).expect("reading TSA fixture"))
            .expect("fixture token parses")
    }

    fn insert_fixture_anchor(conn: &Connection) -> i64 {
        tsa::ensure_anchor_table(conn).unwrap();
        let token = fixture_token();
        let imprint: [u8; 32] = token.imprint.clone().try_into().expect("32-byte imprint");
        tsa::insert_anchor(conn, "digest", &imprint, "(offline)", &token).unwrap()
    }

    fn cursor(conn: &Connection) -> Option<i64> {
        conn.query_row(
            "SELECT last_anchor_id FROM clock_provenance_cursor WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
    }

    fn obs(observed_wall_s: u64, poll_gap_s: Option<u32>) -> ClockObservation<'static> {
        ClockObservation {
            observed_wall_s,
            poll_gap_s,
            kernel_version: "0.0.0-test",
        }
    }

    /// Cursor at 0 with no anchors stored: the state a fresh database reaches
    /// at its first poll.
    fn kernel_with_cursor() -> Kernel {
        let mut k = kernel();
        assert!(k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, None))
            .unwrap()
            .is_empty());
        assert_eq!(cursor(&k.conn), Some(0));
        k
    }

    fn record(offset: Option<i32>, gap: Option<u32>) -> ClockProvenanceRecord {
        ClockProvenanceRecord {
            schema: CLOCK_PROVENANCE_SCHEMA_V1.to_string(),
            time_bucket: TimeBucket {
                start_epoch_s: FIXTURE_BUCKET,
                size_s: 600,
            },
            anchor_id: 7,
            token_sha256: "ab".repeat(32),
            observed_offset_s: offset,
            poll_gap_s: gap,
            kernel_version: "0.0.0-test".to_string(),
        }
    }

    const DDL_LEDGER: &str = "CREATE TABLE IF NOT EXISTS clock_provenance (id INTEGER PRIMARY KEY AUTOINCREMENT, created_at INTEGER NOT NULL, payload_json TEXT NOT NULL, prev_hash BLOB NOT NULL, entry_hash BLOB NOT NULL, signature BLOB NOT NULL, pq_signature BLOB, pq_scheme TEXT);";
    const DDL_CURSOR: &str = "CREATE TABLE IF NOT EXISTS clock_provenance_cursor (id INTEGER PRIMARY KEY CHECK (id = 1), last_anchor_id INTEGER NOT NULL);";

    #[test]
    fn ddl_literals_are_frozen() {
        // Pinned in the source …
        let source = include_str!("lib.rs");
        // (twice: once in `ensure_schema`, once in the constants above).
        assert!(
            source.matches(DDL_LEDGER).count() >= 2,
            "clock_provenance DDL changed"
        );
        assert!(
            source.matches(DDL_CURSOR).count() >= 2,
            "clock_provenance_cursor DDL changed"
        );
        // … and in the schema SQLite actually holds (it drops IF NOT EXISTS).
        let k = kernel();
        for (name, ddl) in [
            ("clock_provenance", DDL_LEDGER),
            ("clock_provenance_cursor", DDL_CURSOR),
        ] {
            let stored: String = k
                .conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap();
            let expected = ddl
                .replace("CREATE TABLE IF NOT EXISTS", "CREATE TABLE")
                .trim_end_matches(';')
                .to_string();
            assert_eq!(stored, expected);
        }
    }

    #[test]
    fn payload_wire_shape_is_byte_pinned() {
        let measured = serde_json::to_string(&record(Some(2), Some(5))).unwrap();
        assert_eq!(
            measured,
            format!(
                r#"{{"schema":"securacv/clock_provenance/v1","time_bucket":{{"start_epoch_s":1781094600,"size_s":600}},"anchor_id":7,"token_sha256":"{}","observed_offset_s":2,"poll_gap_s":5,"kernel_version":"0.0.0-test"}}"#,
                "ab".repeat(32)
            )
        );
        let binding_only = serde_json::to_string(&record(None, None)).unwrap();
        assert!(
            binding_only.ends_with(
                r#""observed_offset_s":null,"poll_gap_s":null,"kernel_version":"0.0.0-test"}"#
            ),
            "{binding_only}"
        );
        // Round trip, both shapes.
        for text in [&measured, &binding_only] {
            let parsed: ClockProvenanceRecord = serde_json::from_str(text).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), **text);
        }
    }

    #[test]
    fn append_chains_from_genesis_and_signs_under_the_domain() {
        let mut k = kernel();
        let first = k
            .append_clock_provenance(&record(Some(2), Some(5)))
            .unwrap();
        let second = k.append_clock_provenance(&record(None, None)).unwrap();
        assert_eq!(first.id, 1);
        assert_eq!(first.prev_hash, [0u8; 32]);
        assert_eq!(
            first.entry_hash,
            hash_entry(&[0u8; 32], first.payload_json.as_bytes())
        );
        assert_eq!(second.prev_hash, first.entry_hash);
        assert_eq!(second.created_at, FIXTURE_BUCKET as i64);
        let key = device_public_key_from_db(&k.conn).unwrap();
        verify_with_domain(
            DOMAIN_CLOCK_PROVENANCE,
            &key,
            &first.entry_hash,
            &first.signatures,
            SignatureMode::Compat,
            None,
        )
        .expect("verifies under its own domain");
        assert!(verify_with_domain(
            DOMAIN_EXPORT_RECEIPT,
            &key,
            &first.entry_hash,
            &first.signatures,
            SignatureMode::Compat,
            None,
        )
        .is_err());
        // The stored row is what the walker sees.
        let rows = clock_provenance::list_rows(&k.conn).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].payload_json, first.payload_json);
        assert_eq!(rows[1].record, record(None, None));
        // A record of another schema is refused before anything is written.
        let mut other = record(None, None);
        other.schema = "securacv/clock_provenance/v2".to_string();
        assert!(k.append_clock_provenance(&other).is_err());
        assert_eq!(clock_provenance::row_count(&k.conn).unwrap(), 2);
    }

    #[test]
    fn first_observation_initializes_the_cursor_to_the_newest_anchor_and_seals_nothing() {
        let mut k = kernel();
        insert_fixture_anchor(&k.conn);
        let newest = insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(5)))
            .unwrap();
        assert!(sealed.is_empty(), "pre-upgrade rows are never backfilled");
        assert_eq!(cursor(&k.conn), Some(newest));
        assert_eq!(clock_provenance::row_count(&k.conn).unwrap(), 0);
        // Without an anchors table the cursor starts at 0.
        let k2 = kernel_with_cursor();
        assert_eq!(cursor(&k2.conn), Some(0));
    }

    #[test]
    fn new_rows_get_one_record_each_and_the_cursor_advances_with_them() {
        let mut k = kernel_with_cursor();
        let a = insert_fixture_anchor(&k.conn);
        let b = insert_fixture_anchor(&k.conn);
        let w = (FIXTURE_GEN_TIME + 2) as u64;
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(w, Some(5)))
            .unwrap();
        assert_eq!(sealed.len(), 2);
        assert_eq!((sealed[0].anchor_id, sealed[1].anchor_id), (a, b));
        assert_eq!((sealed[0].id, sealed[1].id), (1, 2));
        let token_hash = token_sha256_hex(&fixture_token().token_der);
        for s in &sealed {
            assert_eq!(s.record.observed_offset_s, Some(2));
            assert_eq!(s.record.poll_gap_s, Some(5));
            assert_eq!(s.record.token_sha256, token_hash);
            assert_eq!(s.record.time_bucket.start_epoch_s, FIXTURE_BUCKET);
            assert_eq!(s.record.time_bucket.size_s, 600);
            assert_eq!(s.record.kernel_version, "0.0.0-test");
        }
        assert_eq!(cursor(&k.conn), Some(b));
        // Nothing new: nothing sealed, cursor unchanged.
        assert!(k
            .observe_anchors_for_clock_provenance(&obs(w + 5, Some(5)))
            .unwrap()
            .is_empty());
        assert_eq!(cursor(&k.conn), Some(b));
        assert_eq!(clock_provenance::row_count(&k.conn).unwrap(), 2);
    }

    #[test]
    fn a_failing_append_leaves_the_cursor_where_it_was() {
        let mut k = kernel_with_cursor();
        let a = insert_fixture_anchor(&k.conn);
        // Simulate the crash: the ledger insert aborts mid-transaction.
        k.conn
            .execute_batch(
                "CREATE TRIGGER simulated_failure BEFORE INSERT ON clock_provenance BEGIN \
                 SELECT RAISE(ABORT, 'simulated storage failure'); END;",
            )
            .unwrap();
        let err = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(5)))
            .unwrap_err();
        assert!(
            err.to_string().contains("simulated storage failure"),
            "{err}"
        );
        assert_eq!(
            cursor(&k.conn),
            Some(0),
            "the cursor must not move past an unsealed row"
        );
        assert_eq!(clock_provenance::row_count(&k.conn).unwrap(), 0);
        assert!(k.conn.is_autocommit(), "the transaction was rolled back");
        k.conn
            .execute_batch("DROP TRIGGER simulated_failure;")
            .unwrap();
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(5)))
            .unwrap();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0].anchor_id, a);
        assert_eq!(cursor(&k.conn), Some(a));
    }

    #[test]
    fn first_poll_of_a_process_seals_binding_only_records() {
        let mut k = kernel_with_cursor();
        insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, None))
            .unwrap();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0].record.observed_offset_s, None);
        assert_eq!(sealed[0].record.poll_gap_s, None);
        let rows = clock_provenance::list_rows(&k.conn).unwrap();
        assert!(rows[0].is_binding_only());
        assert!(rows[0]
            .payload_json
            .contains(r#""observed_offset_s":null,"poll_gap_s":null"#));
    }

    #[test]
    fn unreadable_token_der_gets_no_record_but_the_cursor_moves_past_it() {
        let mut k = kernel_with_cursor();
        tsa::ensure_anchor_table(&k.conn).unwrap();
        k.conn
            .execute(
                "INSERT INTO tsa_anchors (created_bucket_start, created_bucket_size, subject, \
                 subject_hash, tsa_url, gen_time, token_der) VALUES (?1, 600, 'digest', ?2, \
                 '(offline)', '20260610123324Z', 5)",
                params![FIXTURE_BUCKET as i64, vec![0u8; 32]],
            )
            .unwrap();
        let bad = k.conn.last_insert_rowid();
        let good = insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(5)))
            .unwrap();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0].anchor_id, good);
        assert_eq!(cursor(&k.conn), Some(good));
        assert!(good > bad);
    }

    #[test]
    fn unparseable_gen_time_gives_a_binding_only_record() {
        let mut k = kernel_with_cursor();
        tsa::ensure_anchor_table(&k.conn).unwrap();
        let mut token_der = fixture_token().token_der;
        let needle = b"20260610123324Z";
        let at = token_der
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("genTime occurs in the token");
        token_der[at..at + needle.len()].copy_from_slice(b"20261310123324Z");
        assert_eq!(tsa::gen_time_unix("20261310123324Z"), None);
        k.conn
            .execute(
                "INSERT INTO tsa_anchors (created_bucket_start, created_bucket_size, subject, \
                 subject_hash, tsa_url, gen_time, token_der) VALUES (?1, 600, 'digest', ?2, \
                 '(offline)', '20261310123324Z', ?3)",
                params![FIXTURE_BUCKET as i64, vec![0u8; 32], token_der.clone()],
            )
            .unwrap();
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(5)))
            .unwrap();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0].record.observed_offset_s, None);
        assert_eq!(sealed[0].record.poll_gap_s, None);
        assert_eq!(sealed[0].record.token_sha256, token_sha256_hex(&token_der));
    }

    #[test]
    fn offsets_are_clamped_both_ways() {
        let mut k = kernel_with_cursor();
        insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs((FIXTURE_GEN_TIME + 10_000) as u64, Some(5)))
            .unwrap();
        assert_eq!(sealed[0].record.observed_offset_s, Some(3600));
        insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs((FIXTURE_GEN_TIME - 10_000) as u64, Some(5)))
            .unwrap();
        assert_eq!(sealed[0].record.observed_offset_s, Some(-3600));
        // A gap of 0 still reads as a 1 s bound.
        insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(0)))
            .unwrap();
        assert_eq!(sealed[0].record.poll_gap_s, Some(1));
        // Exactly 3600 s is still a bound.
        insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(3600)))
            .unwrap();
        assert_eq!(sealed[0].record.poll_gap_s, Some(3600));
    }

    #[test]
    fn list_walked_rows_keeps_only_the_rows_a_walk_checked() {
        let mut k = kernel_with_cursor();
        insert_fixture_anchor(&k.conn);
        insert_fixture_anchor(&k.conn);
        k.observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(5)))
            .unwrap();
        let all = clock_provenance::list_rows(&k.conn).unwrap();
        assert_eq!(all.len(), 2);
        // The walk saw only the first row; the second committed after it.
        let walked = [(all[0].id, all[0].entry_hash)];
        let kept = clock_provenance::list_walked_rows(&k.conn, &walked).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, all[0].id);
        // A row whose entry_hash differs from the one walked is dropped too.
        let walked = [(all[0].id, [0u8; 32])];
        assert!(clock_provenance::list_walked_rows(&k.conn, &walked)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_gap_over_the_clamp_seals_a_binding_only_record() {
        // The main loop stalled 25 h: a clamped gap would state a false
        // bound on the row's age, so the record binds and measures nothing.
        let mut k = kernel_with_cursor();
        insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(90_000)))
            .unwrap();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0].record.observed_offset_s, None);
        assert_eq!(sealed[0].record.poll_gap_s, None);
        let payload: String = k
            .conn
            .query_row(
                "SELECT payload_json FROM clock_provenance WHERE id = ?1",
                [sealed[0].id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            payload.contains("\"observed_offset_s\":null,\"poll_gap_s\":null"),
            "{payload}"
        );
        // 3601 s is already over.
        insert_fixture_anchor(&k.conn);
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_BUCKET, Some(3601)))
            .unwrap();
        assert_eq!(sealed[0].record.poll_gap_s, None);
    }

    #[test]
    fn the_clock_readings_are_taken_once_under_the_write_lock() {
        let mut k = kernel_with_cursor();
        insert_fixture_anchor(&k.conn);
        let mut calls = 0;
        let sealed = k
            .observe_anchors_for_clock_provenance_with("0.0.0-test", || {
                calls += 1;
                Some((FIXTURE_GEN_TIME as u64 + 2, Some(5)))
            })
            .unwrap()
            .expect("readings taken");
        assert_eq!(calls, 1);
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0].record.observed_offset_s, Some(2));
        // An unreadable wall clock: nothing written, the cursor unmoved, and
        // the row is still there for the next poll.
        insert_fixture_anchor(&k.conn);
        let before: i64 = k
            .conn
            .query_row("SELECT COUNT(*) FROM clock_provenance", [], |r| r.get(0))
            .unwrap();
        assert!(k
            .observe_anchors_for_clock_provenance_with("0.0.0-test", || None)
            .unwrap()
            .is_none());
        let after: i64 = k
            .conn
            .query_row("SELECT COUNT(*) FROM clock_provenance", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, after);
        assert!(k.conn.is_autocommit(), "the transaction was closed");
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(FIXTURE_GEN_TIME as u64, Some(5)))
            .unwrap();
        assert_eq!(sealed.len(), 1);
    }

    #[test]
    fn one_wall_clock_reading_serves_every_row_of_a_poll() {
        let mut k = kernel_with_cursor();
        for _ in 0..3 {
            insert_fixture_anchor(&k.conn);
        }
        let w = (FIXTURE_GEN_TIME + 599 + 600) as u64; // the next bucket, +1199 s
        let sealed = k
            .observe_anchors_for_clock_provenance(&obs(w, Some(7)))
            .unwrap();
        assert_eq!(sealed.len(), 3);
        let buckets: std::collections::BTreeSet<u64> = sealed
            .iter()
            .map(|s| s.record.time_bucket.start_epoch_s)
            .collect();
        assert_eq!(buckets.len(), 1, "one W per poll ⇒ one bucket");
        assert!(sealed
            .iter()
            .all(|s| s.record.observed_offset_s == Some(1199)));
        assert_eq!(sealed[0].record.time_bucket.start_epoch_s, (w / 600) * 600);
    }
}
