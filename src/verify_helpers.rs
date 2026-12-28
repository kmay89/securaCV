use anyhow::{anyhow, Result};
use ed25519_dalek::VerifyingKey;
use rusqlite::Connection;

use crate::crypto::signatures::PqPublicKey;
use crate::device_public_key_from_db;
use rusqlite::OptionalExtension;

pub fn load_verifying_key(
    conn: &Connection,
    public_key_hex: Option<&str>,
    public_key_file: Option<&str>,
) -> Result<VerifyingKey> {
    if let Some(hex) = public_key_hex {
        return verifying_key_from_hex(hex);
    }
    if let Some(path) = public_key_file {
        let key_hex = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("failed to read public key file {}: {}", path, e))?;
        return verifying_key_from_hex(key_hex.trim());
    }
    device_public_key_from_db(conn).map_err(|e| {
        anyhow!(
            "{} (provide --public-key or --public-key-file if the database has no key)",
            e
        )
    })
}

pub fn verifying_key_from_hex(hex_str: &str) -> Result<VerifyingKey> {
    let bytes = hex::decode(hex_str.trim()).map_err(|e| anyhow!("invalid hex: {}", e))?;
    let mut key_bytes = [0u8; 32];
    if bytes.len() != 32 {
        return Err(anyhow!(
            "invalid public key length: expected 32 bytes, got {}",
            bytes.len()
        ));
    }
    key_bytes.copy_from_slice(&bytes);
    crate::crypto::signatures::verifying_key_strict(&key_bytes)
        .map_err(|e| anyhow!("invalid public key bytes: {}", e))
}

#[cfg(feature = "pqc-signatures")]
pub fn load_pq_verifying_key(
    conn: &Connection,
    public_key_hex: Option<&str>,
    public_key_file: Option<&str>,
) -> Result<Option<PqPublicKey>> {
    if let Some(hex) = public_key_hex {
        return pq_verifying_key_from_hex(hex).map(Some);
    }
    if let Some(path) = public_key_file {
        let key_hex = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("failed to read pq public key file {}: {}", path, e))?;
        return pq_verifying_key_from_hex(key_hex.trim()).map(Some);
    }
    load_pq_key_from_db_optional(conn)
}

#[cfg(not(feature = "pqc-signatures"))]
pub fn load_pq_verifying_key(
    _conn: &Connection,
    public_key_hex: Option<&str>,
    public_key_file: Option<&str>,
) -> Result<Option<PqPublicKey>> {
    if public_key_hex.is_some() || public_key_file.is_some() {
        return Err(anyhow!(
            "pq signatures not supported (pqc-signatures feature disabled)"
        ));
    }
    Ok(None)
}

#[cfg(feature = "pqc-signatures")]
fn pq_verifying_key_from_hex(hex_str: &str) -> Result<PqPublicKey> {
    let bytes = hex::decode(hex_str.trim()).map_err(|e| anyhow!("invalid hex: {}", e))?;
    PqPublicKey::from_bytes(&bytes).map_err(|e| anyhow!("invalid pq public key bytes: {}", e))
}

#[cfg(feature = "pqc-signatures")]
fn load_pq_key_from_db_optional(conn: &Connection) -> Result<Option<PqPublicKey>> {
    let bytes: Option<Vec<u8>> = conn
        .query_row(
            "SELECT pq_public_key FROM device_metadata WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    PqPublicKey::from_bytes(&bytes)
        .map(Some)
        .map_err(|e| anyhow!("invalid pq public key bytes: {}", e))
}

/// The device keys that may legitimately sign receipt-ledger and policy-change
/// rows: the genesis-anchored key lineage, genesis first.
///
/// Receipts and policy-change records are signed by the device key **current at
/// write time**, so after a `rotate_device_identity` the ledgers legitimately
/// carry rows signed by different lineage keys. Verifying them all against the
/// genesis key alone raises a false tamper alarm on every post-rotation row.
/// The lineage reconstruction cryptographically validates every epoch
/// (possession attestation + predecessor authorization anchored at genesis), so
/// any key it returns is trustworthy.
///
/// A database with no `device_key_history` table (pre-rotation vintage, or a
/// bare export inspected by an external verifier) has a genesis-only lineage.
pub fn lineage_verifying_keys(
    conn: &Connection,
    genesis: &VerifyingKey,
) -> Result<Vec<VerifyingKey>> {
    let has_history: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='device_key_history' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_history {
        return Ok(vec![*genesis]);
    }
    let lineage = crate::reconstruct_device_key_lineage_from(conn, &genesis.to_bytes())?;
    lineage
        .iter()
        .map(|epoch| {
            crate::crypto::signatures::verifying_key_strict(&epoch.public_key)
                .map_err(|e| anyhow!("invalid lineage verifying key: {}", e))
        })
        .collect()
}

/// Open a kernel database READ-ONLY for an offline tool (`court_export`,
/// `handoff_sidecar`): explicit `db_key` wins; otherwise the database key is
/// derived from `device_key_seed` exactly as the kernel does; otherwise the
/// seed file beside the database is tried; otherwise the database is opened
/// unkeyed. Never creates a database or a table, so a typo'd path fails
/// cleanly and a forensic copy on read-only media works. `tool` names the
/// caller in the one line it may print.
pub fn open_db_read_only(
    db: &str,
    device_key_seed: Option<&str>,
    db_key: Option<&str>,
    tool: &str,
) -> Result<Connection> {
    let seed_for_db_key: Option<String> = match (db_key, device_key_seed) {
        (Some(_), _) => None,
        (None, Some(seed)) => Some(seed.to_string()),
        (None, None) => crate::crypto::find_device_seed(db, None)?.map(|found| {
            eprintln!("{}: database key from the {}", tool, found.source);
            found.seed.to_string()
        }),
    };
    let db_key: Option<String> = match (db_key, seed_for_db_key.as_deref()) {
        (Some(key), _) => Some(key.to_string()),
        (None, Some(seed)) => {
            let signing_key = crate::signing_key_from_seed(seed)?;
            let seed_env = crate::db_key_seed_from_env();
            Some(
                crate::resolve_db_encryption_key(
                    &signing_key,
                    seed_env.as_ref().map(|s| s.as_str()),
                )
                .to_string(),
            )
        }
        (None, None) => None,
    };
    let conn = open_keyed_read_only(db, db_key.as_deref())?;
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .map_err(|_| {
            anyhow!(
                "could not read the kernel database — if it is encrypted, pass \
                 --device-key-seed (or --db-key)"
            )
        })?;
    Ok(conn)
}

/// Open the database a verifier is asked to check, with the key the caller
/// resolved (hex, as `PRAGMA key` takes it) or none: read-only, and never
/// created.
///
/// A verifier changes nothing in what it checks, and SQLite makes that a
/// matter of how the file is opened. A read-write connection folds a
/// write-ahead log into the database file when the last one closes and
/// deletes the log, so verifying a copy taken from a running device changed
/// the copy's bytes; and the default open creates a missing file, so a
/// mistyped path left an empty database behind and a report about a table
/// that is not there. Nothing is read here: a wrong key, or a file that is
/// not a database, is the first query's to report.
pub fn open_keyed_read_only(db: &str, db_key: Option<&str>) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| anyhow!("could not open database {}: {}", db, e))?;
    if let Some(key) = db_key {
        conn.pragma_update(None, "key", format!("x'{}'", key))?;
    }
    Ok(conn)
}

pub fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// Display prefix (up to 16 chars) of a key string that may be short or
/// garbage. Diagnostic printers (`log_verify --lineage`/`--checkpoints`)
/// format keys reconstructed from possibly-tampered database rows — the tools
/// exist to inspect exactly that data, so truncation must never panic, and it
/// must stay safe on non-ASCII bytes that survived a lossy decode.
pub fn key_prefix(s: &str) -> &str {
    match s.char_indices().nth(16) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::key_prefix;

    #[test]
    fn key_prefix_never_panics_and_clamps() {
        assert_eq!(key_prefix(""), "");
        assert_eq!(key_prefix("aabb"), "aabb"); // short tampered key
        assert_eq!(key_prefix("0123456789abcdef"), "0123456789abcdef");
        assert_eq!(key_prefix("0123456789abcdef0123"), "0123456789abcdef");
        assert_eq!(key_prefix("not hex at all — garbage"), "not hex at all —");
        // Multibyte chars straddling the cut must not split a boundary.
        let s = "ééééééééééééééééé";
        assert_eq!(key_prefix(s), &s[..key_prefix(s).len()]);
        assert_eq!(key_prefix(s).chars().count(), 16);
    }
}
