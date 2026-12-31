//! Device-key seeds: the legacy derivation, the Argon2id one, and what
//! provisioning refuses.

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
