//! break_glass - CLI for quorum-gated evidence access
//!
//! Implements Invariant V (Break-Glass by Quorum).
//!
//! Notes:
//! - Trustee approvals are signed with local Ed25519 keys.
//! - This CLI demonstrates authorization + receipt logging.
//! - Vault unsealing is implemented via `break_glass unseal` and writes a clear
//!   envelope to the specified output directory.

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::TryRng;
use std::io::IsTerminal;
use std::io::Write;
use zeroize::Zeroize;

use crate::break_glass::trustee_key::{
    check_trustee_key_id, load_trustee_signer, open_wrapped, parse_trustee_key_file_text,
    plaintext_key_warning, read_trustee_key_file, tkg1_seal, trustee_key_file_text, TrusteeKeyFile,
};
use crate::crypto::passphrase::{PassphraseError, PassphraseInput};
use crate::crypto::signatures::{
    SignatureMode, SignatureSet, DOMAIN_BREAK_GLASS_RECEIPT, DOMAIN_POLICY_CHANGE_APPROVAL,
    DOMAIN_TRUSTEE_APPROVAL,
};
use crate::{
    approvals_commitment, break_glass::BreakGlassTokenFile, device_public_key_from_db, hash_entry,
    verify_entry_signature, Approval, BreakGlass, BreakGlassOutcome, BreakGlassToken, Kernel,
    KernelConfig, TimeBucket, TrusteeId, UnlockRequest, Vault, VaultConfig, ZonePolicy,
};

#[path = "../ui.rs"]
mod ui;

#[derive(Parser, Debug)]
#[command(
    name = "break_glass",
    about = "Quorum-gated evidence access (Invariant V)"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
    /// UI mode for stderr progress (auto|plain|pretty)
    #[arg(long, default_value = "auto", value_name = "MODE")]
    ui: String,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Create an unlock request for a vault envelope (prints request hash)
    Request {
        #[arg(long)]
        envelope: String,
        /// Free-text narrative of why this disclosure is needed
        #[arg(long)]
        purpose: String,
        /// Printed name of the person making this request. Bound into the
        /// request hash (trustees consent to it) and recorded in the signed
        /// receipt (spec/quorum_unseal_v2.md §3.6).
        #[arg(long, value_name = "NAME")]
        requested_by: String,
        /// Structured reason code from the closed vocabulary (run with an
        /// invalid value to see the list). Free text belongs in --purpose.
        #[arg(long, value_name = "CODE")]
        reason: String,
        /// Case / ticket / matter reference, if one exists
        #[arg(long, value_name = "REF")]
        case_ref: Option<String>,
        /// Hex-encoded Ed25519 public key the requester claims (consent-bound;
        /// recorded, not verified against a registry)
        #[arg(long, value_name = "HEX")]
        requester_key: Option<String>,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Also write the full request context to a file trustees can approve
        /// from (`approve --request`), so they sign what they can SEE — not a
        /// bare hash someone read to them.
        #[arg(long, value_name = "PATH")]
        output_request: Option<String>,
        /// Ask for the policy's emergency profile: no cooling-off, under the
        /// policy's higher emergency threshold and a distinctly labeled
        /// receipt. Needs the database key (to read the policy).
        #[arg(long)]
        emergency: bool,
        /// Device key seed — used only to derive the database key, so this
        /// command can read the stored policy: under a policy with a custody
        /// epoch the request binds its not-before time (or the emergency
        /// profile) into the hash the trustees sign.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: Option<String>,
        /// Explicit SQLCipher key (hex), overriding the seed derivation.
        #[arg(
            long,
            env = "SECURACV_DB_KEY",
            hide_env_values = true,
            conflicts_with = "device_key_seed",
            value_name = "HEX"
        )]
        db_key: Option<String>,
    },

    /// Create an approval file for an unlock request (Ed25519 signature).
    /// Prefer `--request <file>`: your own tool recomputes the hash from the
    /// displayed fields, so you sign what you see. `--request-hash` alone is
    /// blind signing and prints a warning.
    Approve {
        /// Request-context file written by `request --output-request`.
        /// The hash is recomputed locally from its fields before signing.
        #[arg(long, value_name = "PATH", conflicts_with = "request_hash")]
        request: Option<String>,
        /// Bare request hash (blind signing — you cannot verify what this
        /// authorizes; prefer --request)
        #[arg(long, value_name = "HEX")]
        request_hash: Option<String>,
        #[arg(long)]
        trustee: String,
        /// Trustee key file: a wrapped key (`trustee keygen`, `trustee wrap`)
        /// or a plaintext 64-hex seed, which still works with a warning
        #[arg(long)]
        signing_key: String,
        /// Read a wrapped key's passphrase from this file descriptor (one
        /// line) instead of the terminal. A passphrase is never taken from
        /// argv or the environment.
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<i32>,
        #[arg(long)]
        output: String,
    },

    /// Authorize unlock using collected approval files (token output is sensitive)
    Authorize {
        /// Request-context file written by `request --output-request` — the
        /// preferred input: every field (operator context included) comes from
        /// the file and is re-verified, so this command reproduces the exact
        /// hash the trustees consented to.
        #[arg(long, value_name = "PATH")]
        request: Option<String>,
        #[arg(long, required_unless_present = "request", conflicts_with = "request")]
        envelope: Option<String>,
        #[arg(long, required_unless_present = "request", conflicts_with = "request")]
        purpose: Option<String>,
        /// Printed name of the requester — must match the value used at
        /// `request` time, or the approvals will not match (prefer --request)
        #[arg(long, value_name = "NAME", conflicts_with = "request")]
        requested_by: Option<String>,
        /// Structured reason code — must match the value used at `request` time
        #[arg(long, value_name = "CODE", conflicts_with = "request")]
        reason: Option<String>,
        #[arg(long, value_name = "REF", conflicts_with = "request")]
        case_ref: Option<String>,
        #[arg(long, value_name = "HEX", conflicts_with = "request")]
        requester_key: Option<String>,
        /// Field path only: the request was opened with `--emergency` (the
        /// policy's emergency profile). With --request the file says so.
        #[arg(long, conflicts_with = "request")]
        emergency: bool,
        #[arg(long)]
        approvals: String,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Device key seed (must match witnessd)
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
        #[arg(
            long,
            help = "Write token nonce to a file (0600). Handle securely; token output is sensitive."
        )]
        output_token: Option<String>,
    },

    /// List break-glass receipts
    Receipts {
        #[arg(long, default_value = "witness.db")]
        db: String,
        /// Device public key (hex-encoded Ed25519 verifying key)
        #[arg(long, value_name = "HEX", conflicts_with = "public_key_file")]
        public_key: Option<String>,
        /// Path to file containing hex-encoded device public key
        #[arg(long, value_name = "PATH", conflicts_with = "public_key")]
        public_key_file: Option<String>,
        /// Device key seed — used only to derive the database encryption key
        /// (like log_verify). Every kernel-created database is encrypted, so
        /// this (or --db-key) is needed to read a real deployment's ledger.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: Option<String>,
        /// Explicit SQLCipher key (hex), overriding the seed derivation.
        #[arg(
            long,
            env = "SECURACV_DB_KEY",
            hide_env_values = true,
            conflicts_with = "device_key_seed",
            value_name = "HEX"
        )]
        db_key: Option<String>,
        #[arg(short, long)]
        verbose: bool,
    },

    /// Unseal a vault envelope using a valid break-glass token
    Unseal {
        #[arg(long)]
        envelope: String,
        #[arg(long)]
        token: String,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        #[arg(long, default_value = "vault/envelopes")]
        vault_path: String,
        #[arg(long, default_value = "vault/unsealed")]
        output_dir: String,
        /// Device key seed (must match witnessd). Redeeming a token appends a
        /// device-signed redemption receipt to the chain, so unseal needs the
        /// signing seed, not only the database key.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
        /// Who receives the unsealed file (declared; committed, salted, into
        /// the signed unseal record and named only in the handoff sidecar).
        #[command(flatten)]
        recipient: crate::handoff::RecipientArgs,
        /// Also write `<envelope>.png`: the released bytes, read as a
        /// tightly packed RGB24 frame of the size you name, as a lossless
        /// PNG carrying a device-signed C2PA frame manifest that names this
        /// unseal's signed record by its hash (profile v1 revision 2;
        /// docs/design/c2pa_export.md §2.9). The vault stores no frame size
        /// and no pixel format, so --frame-width and --frame-height name the
        /// size. Before the token is spent they are held to what the
        /// renderer takes and to the number of bytes the envelope holds; the
        /// released file's length is held to them again after.
        #[cfg(feature = "c2pa-media")]
        #[arg(long, requires_all = ["frame_width", "frame_height"])]
        c2pa_png: bool,
        /// With --c2pa-png: the frame's width in pixels.
        #[cfg(feature = "c2pa-media")]
        #[arg(long, requires = "c2pa_png", value_name = "PIXELS")]
        frame_width: Option<u32>,
        /// With --c2pa-png: the frame's height in pixels.
        #[cfg(feature = "c2pa-media")]
        #[arg(long, requires = "c2pa_png", value_name = "PIXELS")]
        frame_height: Option<u32>,
    },

    /// Run by a TRUSTEE: sign a veto of a granted unseal (custody epoch).
    /// One trustee suffices to stop a grant, signer or not; the operator
    /// records the file with `record-veto`, after which the grant's token is
    /// refused at the unseal gate for good. A veto of a grant already
    /// redeemed is recorded and changes nothing.
    Veto {
        /// Entry hash of the Granted receipt to stop (hex), as `pending`
        /// prints it
        #[arg(long, value_name = "HEX")]
        grant: String,
        #[arg(long)]
        trustee: String,
        /// Trustee key file: a wrapped key (`trustee keygen`) or a plaintext
        /// 64-hex seed, which still works with a warning
        #[arg(long)]
        signing_key: String,
        /// Read a wrapped key's passphrase from this file descriptor (one
        /// line) instead of the terminal. Never from argv or the environment.
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<i32>,
        #[arg(long)]
        output: String,
    },

    /// Record a trustee's veto file in the receipt chain: the kernel verifies
    /// the signature against that trustee's pinned key and appends a
    /// device-signed veto row
    RecordVeto {
        /// Veto file written by `break_glass veto`
        #[arg(long, value_name = "PATH")]
        veto: String,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Device key seed (must match witnessd): the veto row is device-signed
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
    },

    /// List grants in their cooling-off or redemption window (custody epoch):
    /// each one's not-before, the trustees to notify, and whether it is
    /// vetoed. Read-only. The device sends no notification; this list is the
    /// operator's duty to deliver.
    Pending {
        #[arg(long, default_value = "witness.db")]
        db: String,
        /// Device key seed — used only to derive the database encryption key.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: Option<String>,
        /// Explicit SQLCipher key (hex), overriding the seed derivation.
        #[arg(
            long,
            env = "SECURACV_DB_KEY",
            hide_env_values = true,
            conflicts_with = "device_key_seed",
            value_name = "HEX"
        )]
        db_key: Option<String>,
    },

    /// Manage break-glass quorum policy stored in the kernel database
    Policy {
        #[command(subcommand)]
        command: PolicyCommand,
    },

    /// Print the SQLCipher key this device seed derives for the kernel
    /// database — the credential a read-only verifier needs (`--db-key` /
    /// `SECURACV_DB_KEY` on `receipts`, `policy history`, `log_verify`,
    /// `log_anchor`, `court_export`) so that an observer or relying party is
    /// never handed the signing seed itself. Honors `SECURACV_DB_KEY_SEED`
    /// when the database is keyed by an independent secret.
    DbKey {
        /// Device key seed (must match witnessd)
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
    },

    /// Health-check the break-glass setup: quorum policy, device identity, and
    /// vault key material. Exits non-zero if anything is missing or invalid, so
    /// it can gate a deploy. Read-only.
    Doctor {
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(
            long,
            default_value = "vault/envelopes",
            help = "Vault directory (where master.key lives)"
        )]
        vault_path: String,
        /// Device key seed (must match witnessd) — needed to open the encrypted
        /// kernel database.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
    },

    /// Rotate the device signing identity (ceremony C7 in
    /// docs/security/CEREMONY_RUNBOOK.md): appends a KeyRotation record
    /// signed by the retiring key, records the successor in the
    /// genesis-anchored lineage, and replaces the seed file so witnessd
    /// restarts under the new identity. Prints public keys only — a seed is
    /// never printed. Stop every process that opens the database first.
    /// Prerequisite: the database key must be independent of the signing key
    /// (SECURACV_DB_KEY_SEED set, after `rekey-db`), or pass --rekey-db-to.
    RotateIdentity {
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Current device key seed (must match witnessd). When absent,
        /// --seed-file, else the seed file beside the database
        /// (`<db>.ed25519.seed`), is read.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: Option<String>,
        /// Mint the successor seed from the OS RNG and write it to the seed
        /// file (recommended — the seed never crosses a shell or a terminal).
        #[arg(long, conflicts_with = "new_seed")]
        generate: bool,
        /// Use this successor seed instead of minting one. The seed file(s)
        /// are replaced when one exists (or --seed-file is given); otherwise
        /// set the new value as DEVICE_KEY_SEED where the kernel runs.
        #[arg(
            long,
            env = "NEW_DEVICE_KEY_SEED",
            hide_env_values = true,
            value_name = "SEED",
            required_unless_present = "generate"
        )]
        new_seed: Option<String>,
        /// A seed file kept somewhere other than beside the database (an
        /// add-on or sidecar key file): read for the current seed when no
        /// seed is passed, and replaced with the successor. The seed file
        /// beside the database is replaced too whenever it exists.
        #[arg(long, value_name = "PATH")]
        seed_file: Option<String>,
        /// When the database key is still derived from the signing key
        /// (SECURACV_DB_KEY_SEED unset), re-key the database to this
        /// independent secret first — exactly what `rekey-db` does. Start
        /// every process with SECURACV_DB_KEY_SEED set to it afterwards.
        #[arg(
            long,
            env = "SECURACV_NEW_DB_KEY_SEED",
            hide_env_values = true,
            value_name = "SECRET"
        )]
        rekey_db_to: Option<String>,
    },

    /// Re-encrypt the kernel database under a key derived from an independent
    /// secret — the value SECURACV_DB_KEY_SEED will carry from then on. This
    /// is the storage prerequisite for `rotate-identity` (docs/db_key_rotation.md),
    /// and also how the independent secret itself is rotated. Offline: stop
    /// every process that opens the database first. Prints no key material.
    RekeyDb {
        #[arg(long, default_value = "witness.db")]
        db: String,
        /// Device key seed the current database key derives from (honors
        /// SECURACV_DB_KEY_SEED when set, exactly as `db-key` does). When
        /// absent and --old-db-key is not given, the seed file beside the
        /// database is used.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        old_device_key_seed: Option<String>,
        /// The current SQLCipher key (hex), as `db-key` prints it. Takes
        /// precedence over --old-device-key-seed.
        #[arg(
            long,
            env = "SECURACV_DB_KEY",
            hide_env_values = true,
            value_name = "HEX"
        )]
        old_db_key: Option<String>,
        /// The new independent DB-key secret (what SECURACV_DB_KEY_SEED will be).
        #[arg(
            long,
            env = "SECURACV_NEW_DB_KEY_SEED",
            hide_env_values = true,
            value_name = "SECRET"
        )]
        new_db_key_seed: String,
    },

    /// Rehearse a full break-glass (request → approve → authorize → seal →
    /// unseal) in a throwaway sandbox — temp database, temp vault, and ephemeral
    /// trustee keys, all discarded afterward. Proves the machinery works on this
    /// build before you need it in a real incident. Touches nothing real.
    Drill {
        /// Quorum threshold to rehearse (n)
        #[arg(long, default_value_t = 2)]
        threshold: u8,
        /// Number of trustees in the rehearsed quorum (m)
        #[arg(long, default_value_t = 3)]
        trustees: u8,
    },

    /// Start a guided break-glass setup: pin the device identity and open a
    /// draft for an n-of-m quorum. Enroll trustees with `trustee enroll`; the
    /// quorum policy commits automatically once ALL m are enrolled (changing a
    /// live policy afterwards needs current-quorum approvals). Idempotent.
    Init {
        /// Quorum threshold (n) — how many trustees must approve
        #[arg(long)]
        threshold: u8,
        /// Target number of trustees (m) you plan to enroll
        #[arg(long)]
        trustees: u8,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Device key seed (must match witnessd)
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
        /// Setup-draft file (defaults to `<db>.setup-draft.json`)
        #[arg(long)]
        draft: Option<String>,
    },

    /// Trustee keys (`keygen`, `wrap`, `pubkey`, run by the trustee) and
    /// enrollment during setup (`enroll`, run by the operator)
    Trustee {
        #[command(subcommand)]
        command: TrusteeCommand,
    },

    /// Threshold custody, holder side (`recipient keygen`, `rehearse`). No
    /// command here puts a vault under custody.
    Custody {
        #[command(subcommand)]
        command: super::custody_cli::CustodyCommand,
    },

    /// A custody holder's share file (`inspect`, `verify`, `protect`), on
    /// the holder's own machine
    Share {
        #[command(subcommand)]
        command: super::custody_cli::ShareCommand,
    },
}

#[derive(Subcommand, Debug)]
enum TrusteeCommand {
    /// Run by the TRUSTEE on their own machine: mint a signing key, wrap it
    /// under a passphrase (TKG1: Argon2id, ChaCha20-Poly1305, bound to the
    /// trustee id and public key) and write it mode 0600. Prints the public
    /// key and fingerprint for the operator, never the secret.
    Keygen {
        /// Trustee id (bound into the wrapped file)
        #[arg(long)]
        id: String,
        /// Where to write the wrapped key; never overwritten
        #[arg(long, value_name = "PATH")]
        output: String,
        /// Read the new passphrase from this file descriptor (one line)
        /// instead of the terminal. Never from argv or the environment.
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<i32>,
    },

    /// Wrap an existing plaintext (64-hex) trustee key under a passphrase,
    /// writing a new file. The plaintext file is left in place: destroy it
    /// yourself once the wrapped one works.
    Wrap {
        /// The plaintext key file to wrap
        #[arg(long, value_name = "PATH")]
        signing_key: String,
        /// Trustee id (bound into the wrapped file)
        #[arg(long)]
        id: String,
        /// Where to write the wrapped key; never overwritten
        #[arg(long, value_name = "PATH")]
        output: String,
        /// Read the new passphrase from this file descriptor (one line)
        /// instead of the terminal
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<i32>,
    },

    /// Print the public key and fingerprint of a trustee key file. A wrapped
    /// file is opened with its passphrase, so the key printed is the one the
    /// file actually signs with.
    Pubkey {
        /// The trustee key file (wrapped or plaintext)
        #[arg(long, value_name = "PATH")]
        signing_key: String,
        /// Read the passphrase from this file descriptor (one line) instead
        /// of the terminal
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<i32>,
    },

    /// Enroll one trustee into the setup draft. Import the public key the
    /// trustee made with `trustee keygen` (`--public-key`). `--generate
    /// --output` (operator-minted) is deprecated: it leaves the operator
    /// holding the trustee's secret. The quorum policy commits automatically
    /// once the roster is complete.
    Enroll {
        /// Trustee id (a short human label, unique within the quorum)
        #[arg(long)]
        id: String,
        /// DEPRECATED: mint a fresh Ed25519 keypair for this trustee (writes
        /// the plaintext signing key to --output). Prefer `trustee keygen`,
        /// run by the trustee. Mutually exclusive with --public-key.
        #[arg(long, conflicts_with = "public_key")]
        generate: bool,
        /// Where to write the newly-minted signing key (required with --generate)
        #[arg(long)]
        output: Option<String>,
        /// Import an existing 32-byte Ed25519 public key (hex)
        #[arg(long, value_name = "HEX")]
        public_key: Option<String>,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Device key seed (must match witnessd)
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
        /// Setup-draft file (defaults to `<db>.setup-draft.json`)
        #[arg(long)]
        draft: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum PolicyCommand {
    /// Store a quorum policy in the kernel database. On an empty database
    /// this is the bootstrap and needs no approvals; when a policy already
    /// exists, changing it requires current-quorum approvals (collect them
    /// with `policy propose` + `policy approve`, then pass --approvals).
    Set {
        /// Quorum threshold (n)
        #[arg(long)]
        threshold: u8,
        /// Trustee entry in the format "id:HEX_PUBLIC_KEY"
        #[arg(long = "trustee", value_name = "ID:HEX", action = clap::ArgAction::Append)]
        trustees: Vec<String>,
        /// Vault crypto mode (classical|pq|hybrid). Defaults to the stored
        /// policy's mode when one exists, else classical — so a roster change
        /// can never silently downgrade the vault crypto.
        #[arg(long, value_name = "MODE")]
        crypto_mode: Option<String>,
        /// Custody epoch cooling-off between authorization and unseal:
        /// `default` (24h), a duration in whole 10-minute steps (`90m`,
        /// `24h`, `2d`), or `off` to remove the epoch. Omitted: the stored
        /// policy's terms are kept, so a roster change never silently drops
        /// the delay.
        #[arg(long, value_name = "DURATION")]
        cooling_off: Option<String>,
        /// Emergency profile threshold (needs a cooling-off): distinct
        /// approvals that skip the delay, greater than --threshold and at
        /// most the trustee count. `none` removes the profile. Omitted: the
        /// stored policy's value is kept.
        #[arg(long, value_name = "N|none")]
        emergency_threshold: Option<String>,
        /// Comma-separated policy-change approval files from CURRENT trustees
        /// (required when replacing an existing policy)
        #[arg(long, value_name = "FILES")]
        approvals: Option<String>,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Device key seed (must match witnessd)
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
    },

    /// Propose a change to the stored quorum policy: writes a proposal file
    /// carrying the FULL current and proposed policies, for trustees to
    /// review and approve with `policy approve`.
    Propose {
        /// Proposed quorum threshold (n)
        #[arg(long)]
        threshold: u8,
        /// Proposed trustee entry in the format "id:HEX_PUBLIC_KEY"
        #[arg(long = "trustee", value_name = "ID:HEX", action = clap::ArgAction::Append)]
        trustees: Vec<String>,
        /// Proposed vault crypto mode (classical|pq|hybrid); defaults to the
        /// stored policy's mode
        #[arg(long, value_name = "MODE")]
        crypto_mode: Option<String>,
        /// Custody epoch cooling-off between authorization and unseal:
        /// `default` (24h), a duration in whole 10-minute steps (`90m`,
        /// `24h`, `2d`), or `off` to remove the epoch. Omitted: the stored
        /// policy's terms are kept, so a roster change never silently drops
        /// the delay.
        #[arg(long, value_name = "DURATION")]
        cooling_off: Option<String>,
        /// Emergency profile threshold (needs a cooling-off): distinct
        /// approvals that skip the delay, greater than --threshold and at
        /// most the trustee count. `none` removes the profile. Omitted: the
        /// stored policy's value is kept.
        #[arg(long, value_name = "N|none")]
        emergency_threshold: Option<String>,
        /// Where to write the proposal file
        #[arg(long, value_name = "PATH")]
        output: String,
        #[arg(long, default_value = "witness.db")]
        db: String,
        #[arg(long, default_value = "ruleset:v0.3.0")]
        ruleset_id: String,
        /// Device key seed (must match witnessd)
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: String,
    },

    /// Approve a proposed policy change as a CURRENT trustee. Recomputes the
    /// change hash locally from the proposal's full contents and displays
    /// exactly what is changing before signing — you sign what you see.
    Approve {
        /// Proposal file written by `policy propose`
        #[arg(long, value_name = "PATH")]
        proposal: String,
        #[arg(long)]
        trustee: String,
        /// Trustee key file: a wrapped key or a plaintext 64-hex seed
        #[arg(long)]
        signing_key: String,
        /// Read a wrapped key's passphrase from this file descriptor (one
        /// line) instead of the terminal
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<i32>,
        #[arg(long)]
        output: String,
    },

    /// Print the stored quorum policy
    Show {
        #[arg(long, default_value = "witness.db")]
        db: String,
        /// Device key seed — used only to derive the database encryption key.
        /// An observer holding only the database key passes --db-key instead.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: Option<String>,
        /// Explicit SQLCipher key (hex), overriding the seed derivation.
        #[arg(
            long,
            env = "SECURACV_DB_KEY",
            hide_env_values = true,
            conflicts_with = "device_key_seed",
            value_name = "HEX"
        )]
        db_key: Option<String>,
    },

    /// Verify and print the policy-change history ledger (chained,
    /// device-signed under the genesis-anchored key lineage). Read-only: an
    /// observer needs the database key and, for a pinned verdict, the
    /// device's public key — never the signing seed.
    History {
        #[arg(long, default_value = "witness.db")]
        db: String,
        /// Device public key (hex-encoded Ed25519 verifying key), pinned out
        /// of band. Without it the key is read from the audited database and
        /// the verdict is labeled self-consistent; identity unverified.
        #[arg(long, value_name = "HEX", conflicts_with = "public_key_file")]
        public_key: Option<String>,
        /// Path to file containing the hex-encoded device public key
        #[arg(long, value_name = "PATH", conflicts_with = "public_key")]
        public_key_file: Option<String>,
        /// Device key seed — used only to derive the database encryption key.
        #[arg(long, env = "DEVICE_KEY_SEED", hide_env_values = true)]
        device_key_seed: Option<String>,
        /// Explicit SQLCipher key (hex), overriding the seed derivation.
        #[arg(
            long,
            env = "SECURACV_DB_KEY",
            hide_env_values = true,
            conflicts_with = "device_key_seed",
            value_name = "HEX"
        )]
        db_key: Option<String>,
    },
}

/// The `--ui` mode a command's stage runs in. `approve` and `policy
/// approve` (and `veto`) may ask for a trustee-key passphrase on the
/// terminal; a spinner redrawing its line every 120 ms would erase that
/// prompt, so those always run their stage plain, whatever `--ui` says.
fn stage_ui_flag<'a>(command: &Command, ui: &'a str) -> &'a str {
    if matches!(
        command,
        Command::Approve { .. }
            | Command::Veto { .. }
            | Command::Policy {
                command: PolicyCommand::Approve { .. }
            }
    ) {
        "plain"
    } else {
        ui
    }
}

/// Printed after each "each trustee runs" line: where the passphrase of a
/// wrapped key comes from.
const TRUSTEE_PASSPHRASE_NOTE: &str =
    "  (a wrapped key's passphrase is read from the terminal, or from --passphrase-fd N)";

pub fn run() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    let is_tty = std::io::stderr().is_terminal();
    let stdout_is_tty = std::io::stdout().is_terminal();
    let disable_pretty = !stdout_is_tty
        || matches!(
            args.command,
            Command::Policy {
                command: PolicyCommand::Show { .. }
            }
        );
    let ui = ui::Ui::from_args(
        Some(stage_ui_flag(&args.command, &args.ui)),
        is_tty,
        disable_pretty,
    );

    match args.command {
        Command::Request {
            envelope,
            purpose,
            requested_by,
            reason,
            case_ref,
            requester_key,
            db,
            ruleset_id,
            output_request,
            emergency,
            device_key_seed,
            db_key,
        } => {
            let stage = ui.stage("Create unlock request");
            let context = crate::break_glass::OperatorContext::new(
                &requested_by,
                &reason,
                case_ref.as_deref(),
                requester_key.as_deref(),
            )?;
            let policy = RequestPolicy {
                db_path: db,
                key_source: DbKeySource::from_args(device_key_seed.as_deref(), db_key.as_deref()),
                emergency,
            };
            stage.end(cmd_request(
                &envelope,
                &purpose,
                context,
                &ruleset_id,
                output_request.as_deref(),
                &policy,
            ))
        }
        Command::Approve {
            request,
            request_hash,
            trustee,
            signing_key,
            passphrase_fd,
            output,
        } => {
            let stage = ui.stage("Sign approval");
            stage.end(cmd_approve(
                request.as_deref(),
                request_hash.as_deref(),
                &trustee,
                &signing_key,
                passphrase_fd,
                &output,
            ))
        }
        Command::Authorize {
            request,
            envelope,
            purpose,
            requested_by,
            reason,
            case_ref,
            requester_key,
            emergency,
            approvals,
            db,
            ruleset_id,
            device_key_seed,
            output_token,
        } => {
            let stage = ui.stage("Authorize break-glass");
            let source = match request {
                Some(path) => AuthorizeRequestSource::File(path),
                None => AuthorizeRequestSource::Fields {
                    // clap enforces presence when --request is absent
                    envelope: envelope.expect("clap: --envelope required"),
                    purpose: purpose.expect("clap: --purpose required"),
                    requested_by,
                    reason,
                    case_ref,
                    requester_key,
                    emergency,
                },
            };
            stage.end(cmd_authorize(
                source,
                &approvals,
                &db,
                &ruleset_id,
                &device_key_seed,
                output_token.as_deref(),
            ))
        }
        Command::Receipts {
            db,
            public_key,
            public_key_file,
            device_key_seed,
            db_key,
            verbose,
        } => {
            let stage = ui.stage("Verify receipts");
            stage.end(cmd_receipts(
                &db,
                public_key.as_deref(),
                public_key_file.as_deref(),
                DbKeySource::from_args(device_key_seed.as_deref(), db_key.as_deref()),
                verbose,
            ))
        }
        Command::Unseal {
            envelope,
            token,
            db,
            ruleset_id,
            vault_path,
            output_dir,
            device_key_seed,
            recipient,
            #[cfg(feature = "c2pa-media")]
            c2pa_png,
            #[cfg(feature = "c2pa-media")]
            frame_width,
            #[cfg(feature = "c2pa-media")]
            frame_height,
        } => {
            #[cfg(feature = "c2pa-media")]
            let frame = match (c2pa_png, frame_width, frame_height) {
                (true, Some(width), Some(height)) => Some(FramePng { width, height }),
                _ => None,
            };
            #[cfg(not(feature = "c2pa-media"))]
            let frame: Option<FramePng> = None;
            let stage = ui.stage("Unseal envelope");
            let frame_job = stage.end(cmd_unseal(
                &envelope,
                &token,
                &db,
                &device_key_seed,
                &ruleset_id,
                &vault_path,
                &output_dir,
                &recipient,
                frame,
            ))?;
            // The release is done and its stage has closed as done. The PNG
            // is a step of its own, so one that fails does not read as an
            // unseal that failed.
            #[cfg(feature = "c2pa-media")]
            if let Some(job) = frame_job {
                let stage = ui.stage("Write frame PNG");
                print!("{}", stage.end(job.write())?);
            }
            #[cfg(not(feature = "c2pa-media"))]
            let _ = frame_job;
            Ok(())
        }
        Command::Veto {
            grant,
            trustee,
            signing_key,
            passphrase_fd,
            output,
        } => {
            let stage = ui.stage("Sign veto");
            stage.end(cmd_veto(
                &grant,
                &trustee,
                &signing_key,
                passphrase_fd,
                &output,
            ))
        }
        Command::RecordVeto {
            veto,
            db,
            ruleset_id,
            device_key_seed,
        } => {
            let stage = ui.stage("Record veto");
            stage.end(cmd_record_veto(&veto, &db, &ruleset_id, &device_key_seed))
        }
        Command::Pending {
            db,
            device_key_seed,
            db_key,
        } => {
            let stage = ui.stage("Pending unseals");
            stage.end(cmd_pending(
                &db,
                DbKeySource::from_args(device_key_seed.as_deref(), db_key.as_deref()),
            ))
        }
        Command::Policy { command } => match command {
            PolicyCommand::Set {
                threshold,
                trustees,
                crypto_mode,
                cooling_off,
                emergency_threshold,
                approvals,
                db,
                ruleset_id,
                device_key_seed,
            } => {
                let stage = ui.stage("Set quorum policy");
                stage.end(cmd_policy_set(
                    threshold,
                    &trustees,
                    PolicyTerms {
                        crypto_mode: crypto_mode.as_deref(),
                        cooling_off: cooling_off.as_deref(),
                        emergency_threshold: emergency_threshold.as_deref(),
                    },
                    approvals.as_deref(),
                    &db,
                    &ruleset_id,
                    &device_key_seed,
                ))
            }
            PolicyCommand::Propose {
                threshold,
                trustees,
                crypto_mode,
                cooling_off,
                emergency_threshold,
                output,
                db,
                ruleset_id,
                device_key_seed,
            } => {
                let stage = ui.stage("Propose policy change");
                stage.end(cmd_policy_propose(
                    threshold,
                    &trustees,
                    PolicyTerms {
                        crypto_mode: crypto_mode.as_deref(),
                        cooling_off: cooling_off.as_deref(),
                        emergency_threshold: emergency_threshold.as_deref(),
                    },
                    &output,
                    &db,
                    &ruleset_id,
                    &device_key_seed,
                ))
            }
            PolicyCommand::Approve {
                proposal,
                trustee,
                signing_key,
                passphrase_fd,
                output,
            } => {
                let stage = ui.stage("Approve policy change");
                stage.end(cmd_policy_change_approve(
                    &proposal,
                    &trustee,
                    &signing_key,
                    passphrase_fd,
                    &output,
                ))
            }
            PolicyCommand::Show {
                db,
                device_key_seed,
                db_key,
            } => {
                let stage = ui.stage("Show quorum policy");
                stage.end(cmd_policy_show(
                    &db,
                    DbKeySource::from_args(device_key_seed.as_deref(), db_key.as_deref()),
                ))
            }
            PolicyCommand::History {
                db,
                public_key,
                public_key_file,
                device_key_seed,
                db_key,
            } => {
                let stage = ui.stage("Policy-change history");
                stage.end(cmd_policy_history(
                    &db,
                    public_key.as_deref(),
                    public_key_file.as_deref(),
                    DbKeySource::from_args(device_key_seed.as_deref(), db_key.as_deref()),
                ))
            }
        },
        Command::DbKey { device_key_seed } => cmd_db_key(&device_key_seed),
        Command::Doctor {
            db,
            vault_path,
            device_key_seed,
        } => {
            let stage = ui.stage("Vault doctor");
            stage.end(cmd_doctor(&db, &vault_path, &device_key_seed))
        }
        Command::RotateIdentity {
            db,
            ruleset_id,
            device_key_seed,
            generate,
            new_seed,
            seed_file,
            rekey_db_to,
        } => {
            let stage = ui.stage("Rotate device identity");
            stage.end(cmd_rotate_identity(
                &db,
                &ruleset_id,
                device_key_seed.as_deref(),
                generate,
                new_seed.as_deref(),
                seed_file.as_deref(),
                rekey_db_to.as_deref(),
            ))
        }
        Command::RekeyDb {
            db,
            old_device_key_seed,
            old_db_key,
            new_db_key_seed,
        } => {
            let stage = ui.stage("Re-key database");
            stage.end(cmd_rekey_db(
                &db,
                old_device_key_seed.as_deref(),
                old_db_key.as_deref(),
                &new_db_key_seed,
            ))
        }
        Command::Drill {
            threshold,
            trustees,
        } => {
            let stage = ui.stage("Break-glass drill");
            stage.end(cmd_drill(threshold, trustees))
        }
        Command::Init {
            threshold,
            trustees,
            db,
            ruleset_id,
            device_key_seed,
            draft,
        } => {
            let stage = ui.stage("Break-glass init");
            stage.end(cmd_init(
                threshold,
                trustees,
                &db,
                &ruleset_id,
                &device_key_seed,
                draft.as_deref(),
            ))
        }
        Command::Custody { command } => super::custody_cli::run_custody(command),
        Command::Share { command } => super::custody_cli::run_share(command),
        Command::Trustee { command } => match command {
            TrusteeCommand::Keygen {
                id,
                output,
                passphrase_fd,
            } => cmd_trustee_keygen(&id, &output, passphrase_fd),
            TrusteeCommand::Wrap {
                signing_key,
                id,
                output,
                passphrase_fd,
            } => cmd_trustee_wrap(&signing_key, &id, &output, passphrase_fd),
            TrusteeCommand::Pubkey {
                signing_key,
                passphrase_fd,
            } => cmd_trustee_pubkey(&signing_key, passphrase_fd),
            TrusteeCommand::Enroll {
                id,
                generate,
                output,
                public_key,
                db,
                ruleset_id,
                device_key_seed,
                draft,
            } => {
                let stage = ui.stage("Enroll trustee");
                stage.end(cmd_trustee_enroll(
                    &id,
                    generate,
                    output.as_deref(),
                    public_key.as_deref(),
                    &db,
                    &ruleset_id,
                    &device_key_seed,
                    draft.as_deref(),
                ))
            }
        },
    }
}

/// The portable request-context file `request --output-request` writes and
/// `approve --request` consumes. Carries every field the request hash binds,
/// so a trustee's own tool can recompute the hash and display the decoded
/// request before signing (WYSIWYS — spec/quorum_unseal_v2.md §3.2). v2 adds
/// the §3.6 operator-context fields; v1 files (no context) are still
/// accepted, with a loud notice that no operator context was recorded.
#[derive(serde::Serialize, serde::Deserialize)]
struct UnlockRequestFile {
    format: String,
    envelope: String,
    purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    case_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requester_key: Option<String>,
    ruleset_id: String,
    ruleset_hash: String,
    time_bucket: TimeBucket,
    /// v3 only: the custody-epoch schedule the hash binds — exactly one of
    /// `not_before_s` (the delayed profile) or `emergency_threshold`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    not_before_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    emergency_threshold: Option<u8>,
    request_hash: String,
}

const UNLOCK_REQUEST_FILE_FORMAT_V1: &str = "securacv-unlock-request:v1";
const UNLOCK_REQUEST_FILE_FORMAT: &str = "securacv-unlock-request:v2";
/// A v2 file plus the custody-epoch schedule (spec/quorum_unseal_v2.md §3.5).
/// Written only for a request that carries one, so every request under a
/// policy without a custody epoch keeps the v2 shape byte for byte. A tool
/// that predates v3 refuses the file as an unknown format — fail-closed:
/// it cannot show (or hash) the schedule.
const UNLOCK_REQUEST_FILE_FORMAT_V3: &str = "securacv-unlock-request:v3";

impl UnlockRequestFile {
    /// The schedule the file's fields name (shape checked by the loader).
    fn schedule(&self) -> Option<crate::break_glass::UnsealSchedule> {
        match (self.not_before_s, self.emergency_threshold) {
            (Some(not_before_s), None) => {
                Some(crate::break_glass::UnsealSchedule::Delayed { not_before_s })
            }
            (None, Some(threshold)) => {
                Some(crate::break_glass::UnsealSchedule::Emergency { threshold })
            }
            _ => None,
        }
    }
}

/// Load a request-context file and rebuild the request STRICTLY from its
/// fields: ruleset hash re-derived from the ruleset id, operator context
/// re-validated, request hash recomputed and cross-checked against the
/// file's claimed hash. The file's own hashes are never trusted — the caller
/// signs (or authorizes) what this tool derived from what it displays.
/// A request file is a few hundred bytes of JSON; refuse anything that is
/// not, before parsing it (mirrors the served wire's request-body cap).
const MAX_REQUEST_FILE_BYTES: u64 = 64 * 1024;

fn load_unlock_request_file(path: &str) -> Result<(UnlockRequestFile, UnlockRequest)> {
    let size = std::fs::metadata(path)
        .map_err(|e| anyhow!("failed to read request file {}: {}", path, e))?
        .len();
    if size > MAX_REQUEST_FILE_BYTES {
        return Err(anyhow!(
            "request file {} is {} bytes — larger than any request context ({} max); refusing",
            path,
            size,
            MAX_REQUEST_FILE_BYTES
        ));
    }
    let json = std::fs::read_to_string(path)
        .map_err(|e| anyhow!("failed to read request file {}: {}", path, e))?;
    let file: UnlockRequestFile =
        serde_json::from_str(&json).map_err(|e| anyhow!("invalid request file {}: {}", path, e))?;
    let schedule_fields = file.not_before_s.is_some() || file.emergency_threshold.is_some();
    match file.format.as_str() {
        f if f == UNLOCK_REQUEST_FILE_FORMAT_V3 => {
            if file.requested_by.is_none() || file.reason.is_none() {
                return Err(anyhow!(
                    "request file {} is v3 but is missing the operator-context fields \
                     (requested_by, reason) — refusing",
                    path
                ));
            }
            if file.schedule().is_none() {
                return Err(anyhow!(
                    "request file {} is v3 but does not carry exactly one schedule \
                     (not_before_s or emergency_threshold) — refusing",
                    path
                ));
            }
        }
        f if f == UNLOCK_REQUEST_FILE_FORMAT => {
            if file.requested_by.is_none() || file.reason.is_none() {
                return Err(anyhow!(
                    "request file {} is v2 but is missing the operator-context fields \
                     (requested_by, reason) — refusing",
                    path
                ));
            }
            if schedule_fields {
                return Err(anyhow!(
                    "request file {} claims format v2 but carries a custody-epoch schedule — \
                     refusing (only v3 binds one)",
                    path
                ));
            }
        }
        f if f == UNLOCK_REQUEST_FILE_FORMAT_V1 => {
            if file.requested_by.is_some()
                || file.reason.is_some()
                || file.case_ref.is_some()
                || file.requester_key.is_some()
                || schedule_fields
            {
                return Err(anyhow!(
                    "request file {} claims format v1 but carries v2 operator-context \
                     fields — refusing (the v1 hash cannot bind them)",
                    path
                ));
            }
            eprintln!(
                "NOTICE: {} carries no operator context (requested-by, reason code) — it was \
                 created by a tool predating spec/quorum_unseal_v2.md §3.6. The receipt will \
                 record the disclosure without a named requester.",
                path
            );
        }
        other => {
            return Err(anyhow!(
                "unrecognized request file format '{}' (expected {}, {} or {})",
                other,
                UNLOCK_REQUEST_FILE_FORMAT_V3,
                UNLOCK_REQUEST_FILE_FORMAT,
                UNLOCK_REQUEST_FILE_FORMAT_V1
            ));
        }
    }
    let derived_ruleset = KernelConfig::ruleset_hash_from_id(&file.ruleset_id);
    let claimed_ruleset = parse_hex32(&file.ruleset_hash)?;
    if derived_ruleset != claimed_ruleset {
        return Err(anyhow!(
            "request file inconsistent: ruleset_hash does not match ruleset_id '{}' — refusing",
            file.ruleset_id
        ));
    }
    let mut request = UnlockRequest::new(
        &file.envelope,
        derived_ruleset,
        &file.purpose,
        file.time_bucket,
    )?;
    if let Some(requested_by) = &file.requested_by {
        let context = crate::break_glass::OperatorContext::new(
            requested_by,
            file.reason.as_deref().unwrap_or_default(),
            file.case_ref.as_deref(),
            file.requester_key.as_deref(),
        )?;
        request = request.with_context(context)?;
    }
    if let Some(schedule) = file.schedule() {
        request = request.with_schedule(schedule);
    }
    let recomputed = request.request_hash();
    let claimed = parse_hex32(&file.request_hash)?;
    if recomputed != claimed {
        return Err(anyhow!(
            "request file inconsistent: recomputed request hash {} does not match its \
             claimed hash {} — refusing",
            hex32(&recomputed),
            hex32(&claimed)
        ));
    }
    Ok((file, request))
}

/// Print the reviewable fields of a request — the WYSIWYS display both
/// `approve --request` and `authorize --request` show before acting.
fn print_request_fields(file: &UnlockRequestFile, recomputed_hash: &[u8; 32]) {
    // This is the screen a trustee relies on before signing: every
    // operator-supplied string is display_safe'd so no field can forge a
    // line or hide a character (construction already refuses them; a file
    // is not trusted to have gone through construction).
    use crate::break_glass::display_safe;
    println!("Envelope:     {}", display_safe(&file.envelope));
    println!("Purpose:      {}", display_safe(&file.purpose));
    match (&file.requested_by, &file.reason) {
        (Some(name), Some(reason)) => {
            println!("Requested by: {}", display_safe(name));
            println!("Reason code:  {}", display_safe(reason));
            if let Some(case_ref) = &file.case_ref {
                println!("Case ref:     {}", display_safe(case_ref));
            }
            if let Some(key) = &file.requester_key {
                println!("Requester key (claimed): {}", display_safe(key));
            }
        }
        _ => println!("Requested by: (not recorded — pre-§3.6 request)"),
    }
    println!("Ruleset:      {}", file.ruleset_id);
    println!("Valid window: {}", bucket_window(&file.time_bucket));
    if let Some(schedule) = file.schedule() {
        for line in schedule_lines(&schedule, file.time_bucket.size_s) {
            println!("{line}");
        }
    }
    println!(
        "Request hash: {} (recomputed locally)",
        hex32(recomputed_hash)
    );
}

/// The custody-epoch lines every review screen prints for a schedule
/// (request, approve, authorize): what the trustee is consenting to about
/// WHEN, in words. Display only.
fn schedule_lines(schedule: &crate::break_glass::UnsealSchedule, size_s: u32) -> Vec<String> {
    match schedule {
        crate::break_glass::UnsealSchedule::Delayed { not_before_s } => vec![
            format!(
                "Not before:   {} — custody-epoch cooling-off; the unseal is possible only in \
                 the window {}",
                utc_string(*not_before_s),
                bucket_window(&TimeBucket {
                    start_epoch_s: *not_before_s,
                    size_s,
                })
            ),
            "              Any one trustee may veto it until then (`break_glass veto`)."
                .to_string(),
        ],
        crate::break_glass::UnsealSchedule::Emergency { threshold } => vec![format!(
            "Profile:      EMERGENCY — no cooling-off; needs {} distinct trustee approvals (the \
             policy's emergency threshold) and is labeled as such on the receipt",
            threshold
        )],
    }
}

/// The portable policy-change proposal file `policy propose` writes and
/// `policy approve` consumes. Carries the FULL current and proposed policies
/// so a trustee reviews the actual rosters, not a summary someone narrated.
#[derive(serde::Serialize, serde::Deserialize)]
struct PolicyChangeProposalFile {
    format: String,
    prev_policy: Option<crate::break_glass::QuorumPolicy>,
    new_policy: crate::break_glass::QuorumPolicy,
    time_bucket: TimeBucket,
    change_hash: String,
}

const POLICY_CHANGE_PROPOSAL_FORMAT: &str = "securacv-policy-change-proposal:v1";

/// Render an epoch-seconds instant as a UTC timestamp for human review
/// (display only — never part of any hashed or signed material).
fn utc_string(epoch_s: u64) -> String {
    let (y, m, d, hh, mm, ss) = crate::epoch_civil_utc(epoch_s);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        y, m, d, hh, mm, ss
    )
}

fn bucket_window(bucket: &TimeBucket) -> String {
    format!(
        "{} .. {} (bucket start {}, size {}s)",
        utc_string(bucket.start_epoch_s),
        utc_string(bucket.start_epoch_s + bucket.size_s as u64),
        bucket.start_epoch_s,
        bucket.size_s
    )
}

/// Where `request` reads the stored policy from, to bind a custody-epoch
/// schedule, and whether the emergency profile was asked for.
struct RequestPolicy {
    db_path: String,
    key_source: DbKeySource,
    emergency: bool,
}

impl RequestPolicy {
    /// No database key: the request binds no schedule (tests, and the
    /// pre-epoch call shape).
    #[cfg(test)]
    fn none() -> Self {
        Self {
            db_path: String::new(),
            key_source: DbKeySource::None,
            emergency: false,
        }
    }

    /// The schedule a request opened in `bucket` binds: read from the stored
    /// policy when a database key was given and the database exists. With no
    /// key the request carries none — right for a policy without a custody
    /// epoch, and denied (receipted) at authorize for one with it.
    fn schedule(&self, bucket: TimeBucket) -> Result<Option<crate::break_glass::UnsealSchedule>> {
        let readable = !matches!(self.key_source, DbKeySource::None)
            && std::path::Path::new(&self.db_path).exists();
        if !readable {
            if self.emergency {
                return Err(anyhow!(
                    "--emergency needs the database key (DEVICE_KEY_SEED or --db-key) and an \
                     existing --db, so the tool can read the policy's emergency threshold"
                ));
            }
            return Ok(None);
        }
        let conn = open_kernel_db(&self.db_path, &self.key_source, OpenMode::ReadOnly)?;
        let policy = load_break_glass_policy(&conn)?;
        match policy.as_ref().and_then(|p| p.custody_epoch.as_ref()) {
            Some(epoch) => Ok(Some(crate::break_glass::UnsealSchedule::for_request(
                epoch,
                bucket,
                self.emergency,
            )?)),
            None if self.emergency => Err(anyhow!(
                "--emergency: the stored policy has no custody epoch, so there is no delay to \
                 skip and no emergency profile"
            )),
            None => Ok(None),
        }
    }
}

fn cmd_request(
    envelope: &str,
    purpose: &str,
    context: crate::break_glass::OperatorContext,
    ruleset_id: &str,
    output_request: Option<&str>,
    policy: &RequestPolicy,
) -> Result<()> {
    let bucket = TimeBucket::now_10min()?;
    let ruleset_hash = KernelConfig::ruleset_hash_from_id(ruleset_id);
    let mut request =
        UnlockRequest::new(envelope, ruleset_hash, purpose, bucket)?.with_context(context)?;
    let schedule = policy.schedule(bucket)?;
    if let Some(schedule) = schedule {
        request = request.with_schedule(schedule);
    }
    let context = request
        .context
        .clone()
        .expect("with_context always sets context");
    let request_hash = request.request_hash();

    // Echo the NORMALIZED fields (what the hash covers), not the raw
    // arguments: a trailing space or stray control character the admission
    // policy trimmed or refused must never show up as if it were signed.
    println!("=== Unlock Request ===");
    println!("Envelope:     {}", request.vault_envelope_id);
    println!("Purpose:      {}", request.purpose);
    println!("Requested by: {}", context.requester_name);
    println!("Reason code:  {}", context.reason_code);
    if let Some(case_ref) = &context.case_ref {
        println!("Case ref:     {}", case_ref);
    }
    if let Some(key) = &context.requester_key {
        println!("Requester key (claimed): {}", key);
    }
    println!("Ruleset:      {}", ruleset_id);
    println!("Valid window: {}", bucket_window(&bucket));
    if let Some(schedule) = &schedule {
        for line in schedule_lines(schedule, bucket.size_s) {
            println!("{line}");
        }
    }
    println!("Request hash: {}", hex32(&request_hash));
    println!();
    if let Some(path) = output_request {
        let (not_before_s, emergency_threshold) = match schedule {
            Some(crate::break_glass::UnsealSchedule::Delayed { not_before_s }) => {
                (Some(not_before_s), None)
            }
            Some(crate::break_glass::UnsealSchedule::Emergency { threshold }) => {
                (None, Some(threshold))
            }
            None => (None, None),
        };
        let file = UnlockRequestFile {
            format: if schedule.is_some() {
                UNLOCK_REQUEST_FILE_FORMAT_V3
            } else {
                UNLOCK_REQUEST_FILE_FORMAT
            }
            .to_string(),
            envelope: request.vault_envelope_id.clone(),
            purpose: request.purpose.clone(),
            requested_by: Some(context.requester_name.clone()),
            reason: Some(context.reason_code.clone()),
            case_ref: context.case_ref.clone(),
            requester_key: context.requester_key.clone(),
            ruleset_id: ruleset_id.to_string(),
            ruleset_hash: hex32(&ruleset_hash),
            time_bucket: bucket,
            not_before_s,
            emergency_threshold,
            request_hash: hex32(&request_hash),
        };
        std::fs::write(path, format!("{}\n", serde_json::to_string_pretty(&file)?))?;
        println!("Request context written to: {}", path);
        println!(
            "Send the FILE to each trustee (full context, never a bare hash). Each trustee runs:"
        );
        println!(
            "  break_glass approve --request {} --trustee <name> --signing-key <name>.tkey --output <name>.approval",
            path
        );
        println!("{TRUSTEE_PASSPHRASE_NOTE}");
    } else {
        println!("Share the request hash with trustees. Each trustee runs:");
        println!(
            "  break_glass approve --request-hash {} --trustee <name> --signing-key <name>.tkey --output <name>.approval",
            hex32(&request_hash)
        );
        println!("{TRUSTEE_PASSPHRASE_NOTE}");
        println!(
            "Better: re-run with --output-request <file> and send trustees the full context \
             file instead, so their tool can show them what they are signing."
        );
    }
    println!("Trustee roster is loaded from the canonical policy in the kernel database.");
    Ok(())
}

/// The passphrase source for one trustee command: `--passphrase-fd`, else
/// the terminal.
fn passphrase_input(passphrase_fd: Option<i32>) -> Result<PassphraseInput> {
    PassphraseInput::new(passphrase_fd).map_err(|e| anyhow!("{e}"))
}

fn cmd_approve(
    request_file: Option<&str>,
    request_hash_hex: Option<&str>,
    trustee: &str,
    signing_key_path: &str,
    passphrase_fd: Option<i32>,
    output: &str,
) -> Result<()> {
    let mut passphrase = passphrase_input(passphrase_fd)?;
    let request_hash = match (request_file, request_hash_hex) {
        (Some(path), _) => {
            // Recompute everything locally from the request's FIELDS. The
            // file's own claimed hashes are cross-checked, never trusted:
            // the signature is over what this tool derived from what it is
            // about to display.
            let (file, request) = load_unlock_request_file(path)?;
            let recomputed = request.request_hash();

            println!("=== Unlock request — review before signing ===");
            print_request_fields(&file, &recomputed);
            if let Ok(now) = TimeBucket::now_10min() {
                if now.start_epoch_s != file.time_bucket.start_epoch_s {
                    println!(
                        "WARNING: this request's time window is not the current one — \
                         authorization only succeeds inside the request's own window."
                    );
                }
            }
            println!();
            recomputed
        }
        (None, Some(hex_str)) => {
            eprintln!(
                "WARNING: signing a bare request hash is BLIND SIGNING — this tool cannot \
                 show you what it authorizes. Ask the operator for the request context file \
                 (`request --output-request`) and use --request instead."
            );
            parse_hex32(hex_str)?
        }
        (None, None) => {
            return Err(anyhow!(
                "provide --request <file> (preferred) or --request-hash <hex>"
            ))
        }
    };

    let signer = load_trustee_signer(signing_key_path, &mut passphrase)?;
    // Domain-separated to DOMAIN_TRUSTEE_APPROVAL so this consent cannot be
    // replayed as (or from) any other signature context.
    let signature = signer.sign(DOMAIN_TRUSTEE_APPROVAL, &request_hash)?;
    let approval = Approval::new(TrusteeId::new(trustee), request_hash, signature);
    let json = serde_json::to_string_pretty(&approval)?;
    std::fs::write(output, json)?;

    println!("Approval written to: {}", output);
    println!("Trustee public key: {}", hex32(&signer.public_key()));
    Ok(())
}

/// Where `authorize` gets the request it re-derives: the portable request
/// file (preferred — reproduces the consented hash exactly, §3.6 context
/// included) or re-supplied field flags.
enum AuthorizeRequestSource {
    File(String),
    Fields {
        envelope: String,
        purpose: String,
        requested_by: Option<String>,
        reason: Option<String>,
        case_ref: Option<String>,
        requester_key: Option<String>,
        emergency: bool,
    },
}

struct AuthorizeArgs<'a> {
    source: AuthorizeRequestSource,
    approvals_arg: &'a str,
    db_path: &'a str,
    ruleset_id: &'a str,
    device_key_seed: &'a str,
    output_token: Option<&'a str>,
    bucket: TimeBucket,
}

fn cmd_authorize(
    source: AuthorizeRequestSource,
    approvals_arg: &str,
    db_path: &str,
    ruleset_id: &str,
    device_key_seed: &str,
    output_token: Option<&str>,
) -> Result<()> {
    let bucket = TimeBucket::now_10min()?;
    let args = AuthorizeArgs {
        source,
        approvals_arg,
        db_path,
        ruleset_id,
        device_key_seed,
        output_token,
        bucket,
    };
    cmd_authorize_with_bucket(args)
}

fn cmd_authorize_with_bucket(args: AuthorizeArgs<'_>) -> Result<()> {
    let cfg = kernel_config(args.db_path, args.ruleset_id, args.device_key_seed);
    let mut kernel = Kernel::open(&cfg)?;
    let policy = kernel
        .break_glass_policy_checked()?
        .ok_or_else(|| anyhow!("break-glass quorum policy is not configured"))?
        .clone();

    let request = match &args.source {
        AuthorizeRequestSource::File(path) => {
            let (file, request) = load_unlock_request_file(path)?;
            if file.ruleset_id != args.ruleset_id {
                return Err(anyhow!(
                    "request file was created for ruleset '{}' but authorize is running with \
                     '{}' — pass the matching --ruleset-id",
                    file.ruleset_id,
                    args.ruleset_id
                ));
            }
            // authorize() enforces the same-bucket redemption rule with a
            // RECEIPTED denial (spec/break_glass.md: every attempt, granted
            // or denied, leaves a receipt). Explain the coming denial here,
            // then fall through so the attempt is on the record.
            if request.time_bucket != args.bucket {
                eprintln!(
                    "NOTICE: request file window {} has rolled over — approvals redeem only in \
                     the bucket the request was opened in. This attempt will be DENIED and \
                     receipted; open a fresh request.",
                    bucket_window(&request.time_bucket)
                );
            }
            print_request_fields(&file, &request.request_hash());
            request
        }
        AuthorizeRequestSource::Fields {
            envelope,
            purpose,
            requested_by,
            reason,
            case_ref,
            requester_key,
            emergency,
        } => {
            let mut request = UnlockRequest::new(envelope, cfg.ruleset_hash, purpose, args.bucket)?;
            // The schedule is a pure function of the policy and the bucket,
            // so the field path re-derives what `request` bound.
            match &policy.custody_epoch {
                Some(epoch) => {
                    request =
                        request.with_schedule(crate::break_glass::UnsealSchedule::for_request(
                            epoch,
                            args.bucket,
                            *emergency,
                        )?);
                }
                None if *emergency => {
                    return Err(anyhow!(
                        "--emergency: the stored policy has no custody epoch, so it has no \
                         emergency profile"
                    ))
                }
                None => {}
            }
            match (requested_by, reason) {
                (Some(requested_by), Some(reason)) => {
                    let context = crate::break_glass::OperatorContext::new(
                        requested_by,
                        reason,
                        case_ref.as_deref(),
                        requester_key.as_deref(),
                    )?;
                    request.with_context(context)?
                }
                (None, None) => {
                    if case_ref.is_some() || requester_key.is_some() {
                        return Err(anyhow!(
                            "--case-ref/--requester-key bind into the operator context and need \
                             --requested-by and --reason — without them they cannot be \
                             recorded; pass all of them, or prefer `authorize --request <file>`"
                        ));
                    }
                    eprintln!(
                        "NOTICE: authorizing without operator context (--requested-by/--reason). \
                         If the request was created WITH context, these approvals will not \
                         match — prefer `authorize --request <file>`."
                    );
                    request
                }
                _ => {
                    return Err(anyhow!(
                        "--requested-by and --reason travel together (both bind into the \
                         request hash the trustees signed)"
                    ))
                }
            }
        }
    };

    let mut approvals: Vec<Approval> = Vec::new();
    for file in args
        .approvals_arg
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let json =
            std::fs::read_to_string(file).map_err(|e| anyhow!("failed to read {}: {}", file, e))?;
        let a: Approval =
            serde_json::from_str(&json).map_err(|e| anyhow!("failed to parse {}: {}", file, e))?;
        approvals.push(a);
    }

    println!("=== Break-Glass Authorization ===");
    println!("Envelope:  {}", request.vault_envelope_id);
    println!("Policy:    {}-of-{}", policy.n, policy.m);
    println!("Approvals: {}", approvals.len());
    let request_hash = request.request_hash();
    if !approvals.is_empty() && approvals.iter().all(|a| a.request_hash != request_hash) {
        eprintln!(
            "NOTICE: none of the supplied approvals match this request's hash. If the request \
             was opened with (or without) operator context, authorize must reproduce the same \
             fields — prefer `authorize --request <file>`."
        );
    }

    let (result, receipt) = BreakGlass::authorize(&policy, &request, &approvals, args.bucket);

    // Log receipt regardless of outcome
    let receipt_entry_hash = kernel.log_break_glass_receipt(&receipt, &approvals)?;

    match result {
        Ok(mut token) => {
            kernel.sign_break_glass_token(&mut token, receipt_entry_hash)?;
            for line in granted_lines(&receipt, &token) {
                println!("{line}");
            }
            for line in custody_followup_lines(&receipt, &receipt_entry_hash, args.db_path) {
                println!("{line}");
            }
            if let Some(path) = args.output_token {
                write_token_to_file(path, &token)?;
                eprintln!(
                    "WARNING: Token nonce written to {}. Treat this file as highly sensitive.",
                    path
                );
            }
            Ok(())
        }
        Err(e) => {
            println!("DENIED: {}", e);
            if let BreakGlassOutcome::Denied { reason } = &receipt.outcome {
                println!("Reason: {}", reason);
            }
            Err(e)
        }
    }
}

/// Read a comma-separated list of approval files (the same format
/// `authorize --approvals` consumes).
fn read_approval_files(arg: &str) -> Result<Vec<Approval>> {
    let mut approvals: Vec<Approval> = Vec::new();
    for file in arg.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let json =
            std::fs::read_to_string(file).map_err(|e| anyhow!("failed to read {}: {}", file, e))?;
        let a: Approval =
            serde_json::from_str(&json).map_err(|e| anyhow!("failed to parse {}: {}", file, e))?;
        approvals.push(a);
    }
    Ok(approvals)
}

/// The non-roster terms `policy set` / `policy propose` take: vault crypto
/// mode and the custody epoch (`--cooling-off`, `--emergency-threshold`).
/// `None` keeps the stored policy's value.
struct PolicyTerms<'a> {
    crypto_mode: Option<&'a str>,
    cooling_off: Option<&'a str>,
    emergency_threshold: Option<&'a str>,
}

impl<'a> From<Option<&'a str>> for PolicyTerms<'a> {
    /// Only a crypto mode; the stored custody epoch is kept.
    fn from(crypto_mode: Option<&'a str>) -> Self {
        Self {
            crypto_mode,
            cooling_off: None,
            emergency_threshold: None,
        }
    }
}

/// Parse a `--cooling-off` value: `default` (24h), `off` (no custody epoch),
/// or a duration — bare seconds or a number with `s`, `m`, `h` or `d`. The
/// whole-bucket rule is the policy's (`QuorumPolicy::validate`).
fn parse_cooling_off(value: &str) -> Result<Option<u64>> {
    let v = value.trim().to_ascii_lowercase();
    match v.as_str() {
        "default" => return Ok(Some(crate::break_glass::DEFAULT_COOLING_OFF_S)),
        "off" | "none" => return Ok(None),
        _ => {}
    }
    let (digits, unit) = match v.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => v.split_at(i),
        None => (v.as_str(), "s"),
    };
    let n: u64 = digits.parse().map_err(|_| {
        anyhow!(
            "invalid --cooling-off '{}': expected default, off, or e.g. 24h",
            value
        )
    })?;
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => {
            return Err(anyhow!(
                "invalid --cooling-off unit in '{}': use s, m, h or d",
                value
            ))
        }
    };
    n.checked_mul(scale)
        .map(Some)
        .ok_or_else(|| anyhow!("--cooling-off '{}' is out of range", value))
}

/// Build the proposed policy for `policy set` / `policy propose`: parse the
/// roster, then resolve the vault crypto mode — explicit flag wins, else the
/// STORED policy's mode is preserved (a roster change must never silently
/// downgrade the vault crypto), else the default. The custody epoch follows
/// the same rule: flags win, else the stored terms are kept, so a roster
/// change never silently drops the cooling-off.
fn build_proposed_policy(
    threshold: u8,
    trustees: &[String],
    terms: &PolicyTerms<'_>,
    current: Option<&crate::break_glass::QuorumPolicy>,
) -> Result<crate::break_glass::QuorumPolicy> {
    let entries = trustees
        .iter()
        .map(|entry| parse_trustee_entry(entry))
        .collect::<Result<Vec<_>>>()?;
    let mut policy = crate::break_glass::QuorumPolicy::new(threshold, entries)?;
    policy.vault.crypto_mode = match terms.crypto_mode {
        Some(mode) => mode.parse()?,
        None => match current {
            Some(cur) => cur.vault.crypto_mode,
            None => Default::default(),
        },
    };
    let stored = current.and_then(|c| c.custody_epoch.clone());
    let delay_s = match terms.cooling_off {
        Some(value) => parse_cooling_off(value)?,
        None => stored.as_ref().map(|e| e.delay_s),
    };
    let emergency_threshold =
        match terms.emergency_threshold {
            Some(v) if matches!(v.trim().to_ascii_lowercase().as_str(), "none" | "off") => None,
            Some(v) => Some(v.trim().parse::<u8>().map_err(|_| {
                anyhow!("invalid --emergency-threshold '{}': a number, or none", v)
            })?),
            None => stored.as_ref().and_then(|e| e.emergency_threshold),
        };
    policy.custody_epoch = match delay_s {
        Some(delay_s) => Some(crate::break_glass::CustodyEpoch::new(
            delay_s,
            emergency_threshold,
        )),
        None if terms.emergency_threshold.is_some() && emergency_threshold.is_some() => {
            return Err(anyhow!(
                "--emergency-threshold needs a custody epoch: pass --cooling-off too (the \
                 emergency profile exists only to skip a delay)"
            ))
        }
        None => None,
    };
    policy.validate()?;
    Ok(policy)
}

/// One line describing a policy's custody epoch, for review screens.
fn custody_epoch_line(policy: &crate::break_glass::QuorumPolicy) -> String {
    match &policy.custody_epoch {
        None => "custody epoch: none (no cooling-off, no veto window)".to_string(),
        Some(epoch) => format!(
            "custody epoch v{}: cooling-off {} after the request window; single-trustee veto; {}",
            epoch.version,
            duration_label(epoch.delay_s),
            match epoch.emergency_threshold {
                Some(e) => format!("emergency profile at {e}-of-{} (skips the delay)", policy.m),
                None => "no emergency profile".to_string(),
            }
        ),
    }
}

/// A delay in the largest whole unit that names it exactly.
fn duration_label(seconds: u64) -> String {
    if seconds.is_multiple_of(86_400) {
        format!("{}d", seconds / 86_400)
    } else if seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{}s", seconds)
    }
}

fn print_policy_roster(label: &str, policy: &crate::break_glass::QuorumPolicy) {
    println!(
        "{}: {}-of-{} (crypto mode: {})",
        label, policy.n, policy.m, policy.vault.crypto_mode
    );
    for trustee in &policy.trustees {
        println!(
            "  trustee {} {}",
            trustee.id.0,
            hex_vec(&trustee.public_key)
        );
    }
    if policy.custody_epoch.is_some() {
        println!("  {}", custody_epoch_line(policy));
    }
}

fn cmd_policy_set<'t>(
    threshold: u8,
    trustees: &[String],
    terms: impl Into<PolicyTerms<'t>>,
    approvals_arg: Option<&str>,
    db_path: &str,
    ruleset_id: &str,
    device_key_seed: &str,
) -> Result<()> {
    let cfg = kernel_config(db_path, ruleset_id, device_key_seed);
    let mut kernel = Kernel::open(&cfg)?;
    let current = kernel.break_glass_policy_checked()?.cloned();
    let policy = build_proposed_policy(threshold, trustees, &terms.into(), current.as_ref())?;

    let approvals = match approvals_arg {
        Some(arg) => read_approval_files(arg)?,
        None => Vec::new(),
    };
    let bucket = TimeBucket::now_10min()?;

    // Quorum-gated (Invariant V): replacing a live policy needs the CURRENT
    // quorum's consent; only the bootstrap on an empty database does not.
    let outcome = kernel.set_break_glass_policy_gated(&policy, &approvals, bucket)?;
    match outcome {
        crate::PolicyChangeOutcome::Bootstrapped => {
            println!("Stored break-glass policy (bootstrap — no prior policy existed):");
        }
        crate::PolicyChangeOutcome::Replaced => {
            println!("Replaced break-glass policy with current-quorum consent:");
        }
        crate::PolicyChangeOutcome::Unchanged => {
            println!("Stored policy is identical — nothing changed.");
            return Ok(());
        }
    }
    print_policy_roster("Policy", &policy);
    Ok(())
}

fn cmd_policy_propose<'t>(
    threshold: u8,
    trustees: &[String],
    terms: impl Into<PolicyTerms<'t>>,
    output: &str,
    db_path: &str,
    ruleset_id: &str,
    device_key_seed: &str,
) -> Result<()> {
    let cfg = kernel_config(db_path, ruleset_id, device_key_seed);
    let kernel = Kernel::open(&cfg)?;
    let Some(current) = kernel.break_glass_policy_checked()?.cloned() else {
        return Err(anyhow!(
            "no policy is stored yet — the first policy is a bootstrap and needs no proposal; \
             run `break_glass policy set` directly"
        ));
    };
    let new_policy = build_proposed_policy(threshold, trustees, &terms.into(), Some(&current))?;
    if current.full_commitment() == new_policy.full_commitment() {
        return Err(anyhow!(
            "the proposed policy is identical to the stored policy — nothing to change"
        ));
    }

    let bucket = TimeBucket::now_10min()?;
    let proposal = crate::break_glass::PolicyChangeProposal {
        prev_policy_commitment: current.full_commitment(),
        new_policy: new_policy.clone(),
        time_bucket: bucket,
    };
    let change_hash = proposal.change_hash();
    let file = PolicyChangeProposalFile {
        format: POLICY_CHANGE_PROPOSAL_FORMAT.to_string(),
        prev_policy: Some(current.clone()),
        new_policy: new_policy.clone(),
        time_bucket: bucket,
        change_hash: hex32(&change_hash),
    };
    std::fs::write(
        output,
        format!("{}\n", serde_json::to_string_pretty(&file)?),
    )?;

    println!("=== Policy change proposal ===");
    print_policy_roster("Current", &current);
    print_policy_roster("Proposed", &new_policy);
    println!("Valid window: {}", bucket_window(&bucket));
    println!("Change hash:  {}", hex32(&change_hash));
    println!("Proposal written to: {}", output);
    println!();
    println!(
        "Send the FILE to {} current trustee(s). Each runs:",
        current.n
    );
    println!(
        "  break_glass policy approve --proposal {} --trustee <name> --signing-key <name>.tkey --output <name>.policy-approval",
        output
    );
    println!("{TRUSTEE_PASSPHRASE_NOTE}");
    println!("Then apply within the window: break_glass policy set … --approvals <files>");
    Ok(())
}

fn cmd_policy_change_approve(
    proposal_path: &str,
    trustee: &str,
    signing_key_path: &str,
    passphrase_fd: Option<i32>,
    output: &str,
) -> Result<()> {
    let mut passphrase = passphrase_input(passphrase_fd)?;
    let json = std::fs::read_to_string(proposal_path)
        .map_err(|e| anyhow!("failed to read proposal {}: {}", proposal_path, e))?;
    let file: PolicyChangeProposalFile = serde_json::from_str(&json)
        .map_err(|e| anyhow!("invalid proposal file {}: {}", proposal_path, e))?;
    if file.format != POLICY_CHANGE_PROPOSAL_FORMAT {
        return Err(anyhow!(
            "unrecognized proposal format '{}' (expected {})",
            file.format,
            POLICY_CHANGE_PROPOSAL_FORMAT
        ));
    }
    let Some(prev_policy) = &file.prev_policy else {
        return Err(anyhow!(
            "proposal carries no current policy — a bootstrap needs no approvals"
        ));
    };
    prev_policy.validate()?;
    file.new_policy.validate()?;

    // Recompute the change hash from the proposal's FULL contents; the file's
    // claimed hash is cross-checked, never trusted. What is displayed below
    // is exactly what the recomputed hash commits to.
    let proposal = crate::break_glass::PolicyChangeProposal {
        prev_policy_commitment: prev_policy.full_commitment(),
        new_policy: file.new_policy.clone(),
        time_bucket: file.time_bucket,
    };
    let recomputed = proposal.change_hash();
    let claimed = parse_hex32(&file.change_hash)?;
    if recomputed != claimed {
        return Err(anyhow!(
            "proposal inconsistent: recomputed change hash {} does not match its claimed hash {} — refusing to sign",
            hex32(&recomputed),
            hex32(&claimed)
        ));
    }

    println!("=== Policy change — review before signing ===");
    print_policy_roster("Current", prev_policy);
    print_policy_roster("Proposed", &file.new_policy);
    let removed: Vec<&str> = prev_policy
        .trustees
        .iter()
        .filter(|t| {
            !file
                .new_policy
                .trustees
                .iter()
                .any(|n| n.public_key == t.public_key)
        })
        .map(|t| t.id.0.as_str())
        .collect();
    let added: Vec<&str> = file
        .new_policy
        .trustees
        .iter()
        .filter(|t| {
            !prev_policy
                .trustees
                .iter()
                .any(|p| p.public_key == t.public_key)
        })
        .map(|t| t.id.0.as_str())
        .collect();
    if !removed.is_empty() {
        println!("Removes trustee key(s): {}", removed.join(", "));
    }
    if !added.is_empty() {
        println!("Adds trustee key(s):    {}", added.join(", "));
    }
    if prev_policy.vault.crypto_mode != file.new_policy.vault.crypto_mode {
        println!(
            "Changes vault crypto mode: {} -> {}",
            prev_policy.vault.crypto_mode, file.new_policy.vault.crypto_mode
        );
    }
    if prev_policy.custody_epoch != file.new_policy.custody_epoch {
        println!(
            "Changes the custody epoch: {} -> {}",
            custody_epoch_line(prev_policy),
            custody_epoch_line(&file.new_policy)
        );
    }
    println!("Valid window: {}", bucket_window(&file.time_bucket));
    println!("Change hash:  {} (recomputed locally)", hex32(&recomputed));
    println!(
        "Verify the CURRENT-policy fingerprint out of band with the operator: {}",
        hex32(&prev_policy.full_commitment())
    );
    println!();

    let signer = load_trustee_signer(signing_key_path, &mut passphrase)?;
    // Signed under DOMAIN_POLICY_CHANGE_APPROVAL — disjoint from unlock
    // approvals, so this consent authorizes exactly one thing.
    let signature = signer.sign(DOMAIN_POLICY_CHANGE_APPROVAL, &recomputed)?;
    let approval = Approval::new(TrusteeId::new(trustee), recomputed, signature);
    std::fs::write(output, serde_json::to_string_pretty(&approval)?)?;

    println!("Policy-change approval written to: {}", output);
    println!("Trustee public key: {}", hex32(&signer.public_key()));
    Ok(())
}

fn cmd_policy_history(
    db_path: &str,
    public_key_hex: Option<&str>,
    public_key_file: Option<&str>,
    key_source: DbKeySource,
) -> Result<()> {
    // Read-only, key-only: no `Kernel::open` (which needs the signing seed,
    // refuses a seed that is not the current identity, and writes schema
    // and backfill rows). An observer opens the database with its key and
    // verifies under the genesis-anchored lineage exactly like `receipts`,
    // so rows signed by an earlier device key stay VALID after a rotation.
    let conn = open_kernel_db(db_path, &key_source, OpenMode::ReadOnly)?;
    let (genesis, provenance) =
        load_verifying_key_with_source(&conn, public_key_hex, public_key_file)?;
    let lineage = crate::verify_helpers::lineage_verifying_keys(&conn, &genesis)?;
    let entries = crate::read_policy_change_history(&conn)?;
    println!("=== Policy-change history ===");
    println!("{}", provenance.describe(&genesis, lineage.len()));
    if entries.is_empty() {
        println!("(no policy changes recorded)");
        return Ok(());
    }
    let mut expected_prev = [0u8; 32];
    let mut prev_new_commitment: Option<[u8; 32]> = None;
    let mut invalid = 0usize;
    for (i, entry) in entries.iter().enumerate() {
        let mut issues = Vec::new();
        if entry.prev_hash != expected_prev {
            issues.push("prev_hash mismatch".to_string());
        }
        let computed = hash_entry(&expected_prev, entry.payload_json.as_bytes());
        if computed != entry.entry_hash {
            issues.push("entry_hash mismatch".to_string());
        }
        // Signed by whichever lineage key was current at write time.
        let sig_ok = <[u8; 64]>::try_from(entry.signature.as_slice())
            .ok()
            .map(|sig| {
                lineage.iter().any(|device_vk| {
                    crate::crypto::signatures::verify_ed25519_only(
                        crate::crypto::signatures::DOMAIN_POLICY_CHANGE_RECORD,
                        device_vk,
                        &entry.entry_hash,
                        &sig,
                    )
                    .is_ok()
                })
            })
            .unwrap_or(false);
        if !sig_ok {
            issues.push("device signature invalid (under every lineage key)".to_string());
        }
        // Approvals binding: the stored approvals must match the commitment
        // inside the signed payload.
        if approvals_commitment(&entry.approvals) != entry.record.approvals_commitment {
            issues.push("approvals do not match the signed commitment".to_string());
        }
        // Per-transition quorum consent: a non-bootstrap change must carry the
        // prior era's N-of-M consent, chain from the prior era, and commit to
        // the right change hash. Only the first row may be a bootstrap.
        if entry.record.bootstrap {
            if i != 0 {
                issues.push("bootstrap after the first entry".to_string());
            }
        } else if let Some(prev) = &entry.record.prev_policy {
            if let Some(prev_commitment) = prev_new_commitment {
                if prev.full_commitment() != prev_commitment {
                    issues.push("prev_policy is not the prior era".to_string());
                }
            }
            let expected_change_hash = crate::break_glass::PolicyChangeProposal {
                prev_policy_commitment: prev.full_commitment(),
                new_policy: entry.record.new_policy.clone(),
                time_bucket: entry.record.time_bucket,
            }
            .change_hash();
            if expected_change_hash != entry.record.change_hash {
                issues.push("change_hash does not match its policies".to_string());
            }
            let valid = crate::break_glass::count_valid_distinct_policy_change_approvals(
                prev,
                &entry.record.change_hash,
                &entry.approvals,
            );
            if valid < prev.n as usize {
                issues.push(format!(
                    "only {} of {} required prior-quorum approvals valid",
                    valid, prev.n
                ));
            }
        } else {
            issues.push("non-bootstrap change without a prev_policy".to_string());
        }
        let status = if issues.is_empty() {
            "VALID"
        } else {
            "INVALID"
        };
        if !issues.is_empty() {
            invalid += 1;
        }
        let kind = if entry.record.bootstrap {
            "bootstrap"
        } else {
            "change"
        };
        println!(
            "[{}] {} {} — {}-of-{} (crypto mode: {}), {} approval(s), window {}{}",
            i + 1,
            status,
            kind,
            entry.record.new_policy.n,
            entry.record.new_policy.m,
            entry.record.new_policy.vault.crypto_mode,
            entry.approvals.len(),
            bucket_window(&entry.record.time_bucket),
            if issues.is_empty() {
                String::new()
            } else {
                format!(" [{}]", issues.join("; "))
            }
        );
        expected_prev = entry.entry_hash;
        prev_new_commitment = Some(entry.record.new_policy.full_commitment());
    }
    if invalid > 0 {
        return Err(anyhow!(
            "policy-change history INVALID: {} of {} entries failed verification",
            invalid,
            entries.len()
        ));
    }
    println!(
        "History chain VALID ({} entries){}.",
        entries.len(),
        provenance.verdict_suffix()
    );
    Ok(())
}

fn cmd_policy_show(db_path: &str, key_source: DbKeySource) -> Result<()> {
    let conn = open_kernel_db(db_path, &key_source, OpenMode::ReadOnly)?;
    let policy = load_break_glass_policy(&conn)?
        .ok_or_else(|| anyhow!("break-glass quorum policy is not configured"))?;
    println!("{}", serde_json::to_string_pretty(&policy)?);
    Ok(())
}

/// Derive the SQLCipher key the kernel uses for a database keyed by this
/// seed (or by `SECURACV_DB_KEY_SEED` when that independent secret is set),
/// so an operator can hand a verifier the database key alone. The key reads
/// (and could rewrite) every table, but it signs nothing: a holder cannot
/// mint a receipt, a history row, or a high-water-mark. Printed to stdout
/// so it can be piped into a secrets store; the caution goes to stderr.
fn derive_db_key_hex(device_key_seed: &str) -> Result<zeroize::Zeroizing<String>> {
    let signing_key = crate::signing_key_from_seed(device_key_seed)?;
    let seed_env = crate::db_key_seed_from_env();
    Ok(crate::resolve_db_encryption_key(
        &signing_key,
        seed_env.as_ref().map(|s| s.as_str()),
    ))
}

fn cmd_db_key(device_key_seed: &str) -> Result<()> {
    let key = derive_db_key_hex(device_key_seed)?;
    eprintln!(
        "CAUTION: this key opens the kernel database for reading and writing (it cannot sign \
         anything). Hand it only to a verifier you would hand the database file to, over the \
         same channel; never paste it into a shared chat. Pass it as --db-key or SECURACV_DB_KEY."
    );
    println!("{}", key.as_str());
    Ok(())
}

/// Re-encrypt the database at `db_path` from the key `source` derives to the
/// key derived from `new_secret` (the value `SECURACV_DB_KEY_SEED` carries
/// afterwards). Refuses a missing database, an empty secret, and a no-op.
fn rekey_database(db_path: &str, source: &DbKeySource, new_secret: &str) -> Result<()> {
    let new_secret = new_secret.trim();
    if new_secret.is_empty() {
        return Err(anyhow!("the new DB-key secret is empty"));
    }
    if !std::path::Path::new(db_path).is_file() {
        return Err(anyhow!("no kernel database at {}", db_path));
    }
    let old = match source {
        DbKeySource::Seed(seed) => derive_db_key_hex(seed)?,
        DbKeySource::Hex(key) => zeroize::Zeroizing::new(key.trim().to_string()),
        DbKeySource::None => {
            return Err(anyhow!(
                "no current database key: pass --old-device-key-seed (or DEVICE_KEY_SEED), \
                 --old-db-key, or keep the seed file beside the database"
            ))
        }
    };
    let new = crate::derive_db_encryption_key_from_secret(new_secret.as_bytes());
    if old.as_str() == new.as_str() {
        return Err(anyhow!(
            "the current key source already derives the key this secret would (is \
             SECURACV_DB_KEY_SEED already set to the new secret? unset it for this command) — \
             nothing to do"
        ));
    }
    crate::rekey_database_file(db_path, &old, &new)
}

fn cmd_rekey_db(
    db_path: &str,
    old_device_key_seed: Option<&str>,
    old_db_key: Option<&str>,
    new_db_key_seed: &str,
) -> Result<()> {
    let source = match (old_db_key, old_device_key_seed) {
        (Some(key), _) => DbKeySource::Hex(key.to_string()),
        (None, Some(seed)) => DbKeySource::Seed(seed.to_string()),
        (None, None) => match crate::crypto::find_device_seed(db_path, None)? {
            Some(found) => {
                eprintln!("current database key derived from the {}", found.source);
                DbKeySource::Seed(found.seed.to_string())
            }
            None => DbKeySource::None,
        },
    };
    rekey_database(db_path, &source, new_db_key_seed)?;
    println!(
        "Re-keyed {} under the key derived from the new independent secret.",
        db_path
    );
    println!(
        "Next: start every process that opens this database with SECURACV_DB_KEY_SEED set to \
         that secret. Verifiers keep taking the derived key from `break_glass db-key` as \
         --db-key; the signing seed is unchanged."
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_rotate_identity(
    db_path: &str,
    ruleset_id: &str,
    device_key_seed: Option<&str>,
    generate: bool,
    new_seed: Option<&str>,
    seed_file: Option<&str>,
    rekey_db_to: Option<&str>,
) -> Result<()> {
    use crate::crypto;
    use std::path::{Path, PathBuf};

    let default_seed_path = crypto::device_key_path_for_db(db_path).ok();

    // The retiring identity: the flag / DEVICE_KEY_SEED, else --seed-file,
    // else the seed file beside the database. Never generated — a rotation
    // needs the key that signs today.
    let current: zeroize::Zeroizing<String> =
        match device_key_seed.map(str::trim).filter(|s| !s.is_empty()) {
            Some(seed) => zeroize::Zeroizing::new(seed.to_string()),
            None => {
                let from_file = match seed_file {
                    Some(path) => crypto::read_device_seed_file(std::path::Path::new(path))?,
                    None => {
                        crypto::find_device_seed(db_path, None)?.map(|found| found.seed.to_string())
                    }
                };
                zeroize::Zeroizing::new(from_file.ok_or_else(|| {
                    anyhow!(
                        "no current device key seed: pass --device-key-seed (or DEVICE_KEY_SEED), \
                     or keep the seed file at {}",
                        seed_file
                            .map(str::to_string)
                            .unwrap_or_else(|| default_seed_path
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "<db>.ed25519.seed".to_string()))
                    )
                })?)
            }
        };
    if !std::path::Path::new(db_path).is_file() {
        return Err(anyhow!(
            "no kernel database at {} — a rotation needs an existing log (opening a fresh one \
             would provision it under the retiring seed)",
            db_path
        ));
    }

    // The successor, validated the way the kernel validates a seed (placeholder
    // and length rules) before anything is written — including a re-key.
    let successor = if generate {
        crypto::generate_device_seed()
    } else {
        zeroize::Zeroizing::new(
            new_seed
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("pass --generate or --new-seed"))?
                .to_string(),
        )
    };
    let successor_public = crate::signing_key_from_seed(&successor)
        .map_err(|err| anyhow!("successor seed rejected: {err}"))?
        .verifying_key();
    if successor_public == crate::signing_key_from_seed(&current)?.verifying_key() {
        return Err(anyhow!(
            "the successor seed derives the current device key — nothing to rotate"
        ));
    }

    // Storage prerequisite (docs/db_key_rotation.md): the database key must not
    // follow the signing key, or the rotated identity could not open the log.
    // The kernel is opened with the secret passed explicitly (never by
    // rewriting this process's environment).
    let env_db_secret = crate::db_key_seed_from_env();
    if env_db_secret.is_none() && rekey_db_to.is_none() {
        return Err(anyhow!(
            "the database key is still derived from the signing key (SECURACV_DB_KEY_SEED is \
             unset), so a rotated identity could not open it. Run `break_glass rekey-db` and \
             start every process with SECURACV_DB_KEY_SEED set — or pass --rekey-db-to <secret> \
             to do that step now (docs/db_key_rotation.md)"
        ));
    }
    let cfg = kernel_config(db_path, ruleset_id, &current);

    // Preflight: the current seed must open the log (a retired seed is refused
    // here, before a re-key or a staged file can happen).
    // A --seed-file kept away from the database has its own `.new`; the
    // kernel's error names only the one beside the database.
    drop(
        Kernel::open_with_db_key_seed(&cfg, env_db_secret.as_ref().map(|s| s.as_str())).map_err(
            |err| match seed_file.and_then(|p| crypto::staged_successor_for(Path::new(p))) {
                Some(staged) if !err.to_string().contains(&staged.display().to_string()) => {
                    anyhow!(
                        "{err}. A staged successor seed exists at {} — an interrupted rotation \
                         may have left the latest seed there (docs/db_key_rotation.md)",
                        staged.display()
                    )
                }
                _ => err,
            },
        )?,
    );

    // Every seed file that must follow the identity: --seed-file, and the seed
    // file beside the database whenever one exists (witnessd reads it and
    // refuses a DEVICE_KEY_SEED that disagrees with it). --generate always
    // writes one, since the successor exists nowhere else.
    // Two spellings of one file (`--seed-file ./witness.ed25519.seed` beside
    // `--db witness.db`) are one target, compared by canonical directory.
    let mut targets: Vec<PathBuf> = Vec::new();
    if let Some(path) = seed_file {
        targets.push(PathBuf::from(path));
    }
    if let Some(default) = &default_seed_path {
        let already_named = targets
            .iter()
            .any(|target| canonical_seed_path(target) == canonical_seed_path(default));
        if (default.exists() || (generate && targets.is_empty())) && !already_named {
            targets.push(default.clone());
        }
    }

    // Stage the successor on disk BEFORE the rotation commits: after the commit
    // the retiring seed can no longer open the log, so the new seed must
    // already be durable. Each staged file is a fresh 0600 `<file>.new` beside
    // the live one, which stays untouched until the rename below.
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let discard = |staged: &[(PathBuf, PathBuf)]| {
        for (staged_path, _) in staged {
            let _ = std::fs::remove_file(staged_path);
        }
    };
    for target in &targets {
        match crypto::stage_seed_file(target, &successor) {
            Ok(staged_path) => staged.push((staged_path, target.clone())),
            Err(err) => {
                discard(&staged);
                return Err(err);
            }
        }
    }

    // The optional re-key runs only once every successor file is staged, so a
    // staging refusal (a `.new` left by an earlier ceremony) leaves the
    // database exactly as it was. The rotation has not started: a failed
    // re-key discards the staged successor.
    let db_secret: zeroize::Zeroizing<String> = match rekey_db_to {
        Some(secret) => {
            if let Err(err) =
                rekey_database(db_path, &DbKeySource::Seed(current.to_string()), secret)
            {
                discard(&staged);
                return Err(err);
            }
            eprintln!(
                "database re-keyed under the independent secret; start every process with \
                 SECURACV_DB_KEY_SEED set to it"
            );
            zeroize::Zeroizing::new(secret.trim().to_string())
        }
        None => env_db_secret.expect("checked above"),
    };

    let mut kernel = match Kernel::open_with_db_key_seed(&cfg, Some(db_secret.as_str())) {
        Ok(kernel) => kernel,
        Err(err) => {
            // Nothing was written to the log: the staged successor is not an
            // identity anything expects, so it is safe to discard.
            discard(&staged);
            return Err(err);
        }
    };
    let retiring = kernel.device_verifying_key();
    if let Err(err) = kernel.rotate_device_identity(&successor) {
        // The rotation may have written part of its record before failing, so
        // the staged successor is KEPT rather than guessed about.
        let kept: Vec<String> = staged
            .iter()
            .map(|(staged_path, _)| staged_path.display().to_string())
            .collect();
        if kept.is_empty() {
            return Err(err);
        }
        return Err(anyhow!(
            "device key rotation failed: {err}. The staged successor seed was kept at {}: if \
             the log still opens with the current seed the rotation did not take effect and \
             the staged file can be removed; if it does not, move the staged file over the \
             live one",
            kept.join(", ")
        ));
    }
    drop(kernel);

    for (staged_path, target) in &staged {
        crypto::commit_seed_file(staged_path, target).map_err(|err| {
            anyhow!(
                "the identity rotated but the seed file could not be replaced: {}. The \
                 successor seed is in {} — move it over {} by hand before starting the kernel; \
                 the retiring seed can no longer open the log",
                err,
                staged_path.display(),
                target.display()
            )
        })?;
    }

    // Prove the successor reopens the log, and read the epoch back from the
    // genesis-anchored lineage (which also proves the new row chains).
    let reopened = Kernel::open_with_db_key_seed(
        &kernel_config(db_path, ruleset_id, &successor),
        Some(db_secret.as_str()),
    )
    .map_err(|err| anyhow!("post-rotation reopen with the successor seed failed: {err}"))?;
    let active = reopened.device_verifying_key();
    let genesis = crate::genesis_device_public_key(&reopened.conn)?;
    let epoch = crate::reconstruct_device_key_lineage(&reopened.conn)?
        .len()
        .saturating_sub(1);

    println!("Rotated device identity (lineage epoch {})", epoch);
    println!(
        "  retiring public key: {}",
        hex::encode(retiring.to_bytes())
    );
    println!("  current public key:  {}", hex::encode(active.to_bytes()));
    println!(
        "  genesis public key:  {} (the identity anchor verifiers pin)",
        hex::encode(genesis)
    );
    if targets.is_empty() {
        println!("  seed file: none — set the new seed as DEVICE_KEY_SEED where the kernel runs");
    }
    for target in &targets {
        println!("  seed file: {} (replaced, mode 0600)", target.display());
    }
    println!(
        "Next: restart every process that opens {}. Where DEVICE_KEY_SEED is exported, update \
         it (or unset it so the seed file is used) — a retired seed cannot reopen the log. \
         Verify with the genesis key pinned (`log_verify --public-key <genesis public key>`): \
         it reports VALID across the rotation, while the new seed alone now verifies only \
         self-anchored. `log_verify --lineage` shows the new epoch. Post-quantum \
         (pqc-signatures) keys are not rotated.",
        db_path
    );
    Ok(())
}

/// `path` with its directory canonicalized (the file itself may not exist
/// yet), so two spellings of one seed file compare equal. Falls back to the
/// path as given when the directory cannot be resolved.
fn canonical_seed_path(path: &std::path::Path) -> std::path::PathBuf {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => std::path::Path::new("."),
    };
    match (parent.canonicalize(), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

// Doctor status glyphs (ASCII-safe meaning is clear even if a terminal drops the
// codepoint): check / cross / warning.
const DR_OK: &str = "\u{2713}"; // ✓
const DR_BAD: &str = "\u{2717}"; // ✗
const DR_WARN: &str = "\u{26a0}"; // ⚠

/// Short, human-comparable fingerprint of a 32-byte key (first 8 bytes, hex).
fn short_fp(bytes: &[u8; 32]) -> String {
    bytes[..8].iter().map(|b| format!("{:02x}", b)).collect()
}

fn count_receipts(conn: &rusqlite::Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COUNT(*) FROM break_glass_receipts", [], |r| {
            r.get(0)
        })?,
    )
}

/// How an audit/unseal command obtains the database key: from the device
/// seed (derived exactly as the kernel does), from an explicit hex key, or
/// not at all (legacy unencrypted database). Every kernel-created database
/// is SQLCipher-encrypted, so the unkeyed path exists only for old files and
/// fails with a message naming the flags to pass.
#[derive(Clone, Debug)]
enum DbKeySource {
    Seed(String),
    Hex(String),
    None,
}

impl DbKeySource {
    fn from_args(device_key_seed: Option<&str>, db_key: Option<&str>) -> Self {
        match (db_key, device_key_seed) {
            (Some(key), _) => Self::Hex(key.to_string()),
            (None, Some(seed)) => Self::Seed(seed.to_string()),
            (None, None) => Self::None,
        }
    }
}

/// How a command opens the kernel database. Every audit (`receipts`,
/// `policy show`, `policy history`) opens READ-ONLY at the SQLite level: a
/// missing or mistyped `--db` fails instead of creating an empty database
/// file, and no audit can write to what it audits — the custody boundary the
/// runbook documents for an observer. `unseal` (which must consume the
/// token nonce, through a `Kernel` that also signs the redemption row),
/// `doctor`, and the drill open read-write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenMode {
    ReadOnly,
    ReadWrite,
}

/// Open the kernel database keyed per `source`. Probes readability so a
/// wrong or missing key fails here, with an actionable message, instead of
/// as "no such table" three steps later.
fn open_kernel_db(
    db_path: &str,
    source: &DbKeySource,
    mode: OpenMode,
) -> Result<rusqlite::Connection> {
    let conn = match mode {
        OpenMode::ReadOnly => rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| anyhow!("could not open {} read-only: {}", db_path, e))?,
        OpenMode::ReadWrite => rusqlite::Connection::open(db_path)?,
    };
    let (key, failure) = match source {
        DbKeySource::Seed(seed) => (
            Some(derive_db_key_hex(seed)?),
            "could not open the kernel database — wrong device key seed or corrupt database",
        ),
        DbKeySource::Hex(key) => (
            Some(zeroize::Zeroizing::new(key.clone())),
            "could not open the kernel database with --db-key",
        ),
        DbKeySource::None => (
            None,
            "could not read the kernel database — every kernel-created database is \
             encrypted; pass --device-key-seed (or DEVICE_KEY_SEED) or --db-key",
        ),
    };
    if let Some(key) = key {
        conn.pragma_update(None, "key", format!("x'{}'", key.as_str()))?;
    }
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .map_err(|_| anyhow!("{}", failure))?;
    Ok(conn)
}

/// Read-write open keyed from the device seed exactly as the kernel and
/// `log_verify` derive it — for commands that must write (unseal consumes
/// the nonce; the drill and doctor own their state). Fails if the seed is
/// wrong or the database is corrupt (the key check reads a page).
fn open_kernel_db_keyed(db_path: &str, device_key_seed: &str) -> Result<rusqlite::Connection> {
    open_kernel_db(
        db_path,
        &DbKeySource::Seed(device_key_seed.to_string()),
        OpenMode::ReadWrite,
    )
}

/// True only when `db_path` is an existing, non-empty kernel database that
/// opens with this seed's key and already carries a pinned device identity.
/// `init` exempts the seed-strength check on exactly this — never on the
/// path merely existing (automation may pre-create an empty `witness.db`,
/// which `Kernel::open` would then provision with whatever seed it is given).
fn database_is_provisioned(db_path: &str, device_key_seed: &str) -> bool {
    let nonempty = std::fs::metadata(db_path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false);
    if !nonempty {
        return false;
    }
    let Ok(conn) = open_kernel_db(
        db_path,
        &DbKeySource::Seed(device_key_seed.to_string()),
        OpenMode::ReadOnly,
    ) else {
        return false;
    };
    conn.query_row(
        "SELECT count(*) FROM device_metadata WHERE id = 1",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n == 1)
    .unwrap_or(false)
}

/// Inspect the break-glass setup and report health. Read-only; never writes.
/// Exits non-zero (via the returned `Err`) if anything is missing or invalid so
/// it can gate a deploy. Warnings (e.g. the master key being plaintext on disk,
/// which is the honest state until hardware-backed keys land) do not fail.
fn cmd_doctor(db_path: &str, vault_path: &str, device_key_seed: &str) -> Result<()> {
    let mut problems = 0usize;
    let mut warnings = 0usize;

    println!("=== Break-glass vault doctor ===");
    println!("Kernel DB:  {}", db_path);
    println!("Vault path: {}", vault_path);
    println!();

    // --- quorum policy + device identity + receipts (all live in the DB) ---
    println!("[ quorum policy ]");
    if !std::path::Path::new(db_path).exists() {
        println!(
            "  {} no kernel database at {} — set a policy with `break_glass policy set`",
            DR_BAD, db_path
        );
        problems += 1;
    } else {
        // A stored policy that cannot be parsed or validated is named as such
        // (`policy: UNREADABLE — …`), apart from a database that will not open:
        // the kernel opens over it and refuses every break-glass action, and
        // witnessd boots into safe mode on it. A failure of the SQL read itself
        // (no policy table in an unprovisioned database, I/O) is not a verdict
        // on a stored policy and keeps its own message; a stored cell that is
        // not text, a parse error and a validate error are.
        match open_kernel_db_keyed(db_path, device_key_seed).and_then(|conn| {
            load_break_glass_policy(&conn)
                .map(|p| (conn, p))
                .map_err(|e| match e.downcast_ref::<rusqlite::Error>() {
                    Some(
                        rusqlite::Error::InvalidColumnType(..)
                        | rusqlite::Error::FromSqlConversionFailure(..),
                    )
                    | None => anyhow!("policy: UNREADABLE — {e:#}"),
                    Some(_) => e,
                })
        }) {
            Ok((conn, Some(policy))) => {
                println!(
                    "  {} quorum policy configured: {}-of-{}",
                    DR_OK, policy.n, policy.m
                );
                let mut bad_keys = 0usize;
                for t in &policy.trustees {
                    if crate::crypto::signatures::verifying_key_strict(&t.public_key).is_ok() {
                        println!("    · {}  {}", t.id.0, short_fp(&t.public_key));
                    } else {
                        println!(
                            "    {} trustee {} has an invalid public key",
                            DR_BAD, t.id.0
                        );
                        bad_keys += 1;
                    }
                }
                if bad_keys == 0 {
                    println!(
                        "  {} {} trustee key(s), all well-formed",
                        DR_OK,
                        policy.trustees.len()
                    );
                } else {
                    problems += bad_keys;
                }
                println!("    crypto mode: {:?}", policy.vault.crypto_mode);

                println!();
                println!("[ device identity ]");
                // Verify the supplied seed actually derives the pinned identity —
                // not just that *some* key is pinned. When SECURACV_DB_KEY_SEED is
                // set, the DB key is independent of the device seed, so the DB can
                // open with the WRONG device seed; without this check `doctor`
                // would report HEALTHY while `authorize`/`witnessd` (which pin the
                // identity via Kernel::open) reject the same seed.
                let seed_vk =
                    crate::signing_key_from_seed(device_key_seed).map(|sk| sk.verifying_key());
                match (device_public_key_from_db(&conn), seed_vk) {
                    (Ok(pinned), Ok(vk)) if pinned.to_bytes() == vk.to_bytes() => println!(
                        "  {} device public key pinned, matches the supplied seed: {}",
                        DR_OK,
                        short_fp(&pinned.to_bytes())
                    ),
                    (Ok(pinned), Ok(vk)) => {
                        println!(
                            "  {} device seed mismatch: DB is pinned to {} but the supplied \
                             seed derives {} — authorize/witnessd will reject this seed",
                            DR_BAD,
                            short_fp(&pinned.to_bytes()),
                            short_fp(&vk.to_bytes())
                        );
                        problems += 1;
                    }
                    (Ok(pinned), Err(_)) => {
                        println!(
                            "  {} device public key pinned ({}) but the supplied seed is unusable",
                            DR_BAD,
                            short_fp(&pinned.to_bytes())
                        );
                        problems += 1;
                    }
                    (Err(_), _) => {
                        println!("  {} no device public key pinned in the database", DR_BAD);
                        problems += 1;
                    }
                }

                println!();
                println!("[ history ]");
                match count_receipts(&conn) {
                    Ok(n) if n > 0 => println!("    break-glass receipts logged: {}", n),
                    Ok(_) => println!(
                        "    no break-glass receipts yet — rehearse the flow before you need it"
                    ),
                    Err(_) => println!("    (receipts table not initialized yet)"),
                }
            }
            Ok((_conn, None)) => {
                println!(
                    "  {} no quorum policy configured — set one with `break_glass policy set`",
                    DR_BAD
                );
                problems += 1;
            }
            Err(e) => {
                // The database wouldn't open with this seed, the policy read
                // failed, or the stored policy could not be loaded (UNREADABLE) —
                // each is a hard problem.
                println!("  {} {}", DR_BAD, e);
                problems += 1;
            }
        }
    }

    // --- vault master key ---
    println!();
    println!("[ vault master key ]");
    let master = std::path::Path::new(vault_path).join("master.key");
    if !master.exists() {
        println!(
            "  {} master.key not found at {} — it is created on first seal; \
             this vault directory has not been initialized yet",
            DR_WARN,
            master.display()
        );
        warnings += 1;
    } else {
        match std::fs::metadata(&master) {
            Ok(meta) => {
                if meta.len() == 32 {
                    println!(
                        "  {} master.key present ({} bytes) at {}",
                        DR_OK,
                        meta.len(),
                        master.display()
                    );
                } else {
                    println!(
                        "  {} master.key at {} is {} bytes, expected 32",
                        DR_BAD,
                        master.display(),
                        meta.len()
                    );
                    problems += 1;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = meta.permissions().mode() & 0o777;
                    if mode == 0o600 {
                        println!("  {} permissions are 0600 (owner-only)", DR_OK);
                    } else if mode & 0o077 != 0 {
                        // Group/other can read the vault master secret — a real
                        // hole: a local user could decrypt sealed evidence with no
                        // trustee quorum (Invariant V). Hard failure, not a warning.
                        println!(
                            "  {} permissions are {:o} — the master key is readable beyond its \
                             owner; anyone with that access can decrypt the vault WITHOUT quorum. \
                             Run `chmod 600 {}`",
                            DR_BAD,
                            mode,
                            master.display()
                        );
                        problems += 1;
                    } else {
                        // Owner-only but not exactly 0600 (e.g. 0400/0700): not a
                        // leak, just unusual — nudge toward the canonical mode.
                        println!(
                            "  {} permissions are {:o} (owner-only, but not 0600) — run `chmod 600 {}`",
                            DR_WARN,
                            mode,
                            master.display()
                        );
                        warnings += 1;
                    }
                }
            }
            Err(e) => {
                println!("  {} cannot read master.key metadata: {}", DR_BAD, e);
                problems += 1;
            }
        }
        println!(
            "  {} the master key is plaintext on disk — no hardware backing yet (file backend)",
            DR_WARN
        );
        println!("    hardware-backed keys are v1.1; see docs/design/vault_operator_ux_v1_1.md");
        warnings += 1;
    }

    // --- key store backend ---
    println!();
    println!("[ key store ]");
    println!("    backend: file (the only backend today)");

    // --- summary + exit gate ---
    println!();
    if problems == 0 {
        println!("Result: HEALTHY ({} warning(s))", warnings);
        Ok(())
    } else {
        println!("Result: {} PROBLEM(S), {} warning(s)", problems, warnings);
        Err(anyhow!(
            "vault doctor found {} problem(s) — see the report above",
            problems
        ))
    }
}

// Throwaway device seed for the drill's temp database. Fixed is fine: every drill
// runs in its own fresh tempdir, so the DB (and this seed's derived keys) never
// escape the sandbox or collide with a real deployment.
const DRILL_SEED: &str = "devkey:drill:00112233445566778899";

/// Run one request → approve → authorize cycle against the (temp) kernel and
/// return a signed break-glass token, logging a receipt in the process — exactly
/// what `authorize` does, minus the file shuffling. `approver_keys` are the first
/// `n` trustee keys (their ids taken from the policy in the same order).
fn drill_authorize(
    kernel: &mut Kernel,
    policy: &crate::break_glass::QuorumPolicy,
    envelope: &str,
    ruleset_hash: [u8; 32],
    approver_keys: &[SigningKey],
) -> Result<BreakGlassToken> {
    let bucket = TimeBucket::now_10min()?;
    let request = UnlockRequest::new(
        envelope,
        ruleset_hash,
        "DRILL — rehearsal, not a real disclosure",
        bucket,
    )?
    .with_context(crate::break_glass::OperatorContext::new(
        "break_glass drill (sandbox rehearsal)",
        "drill",
        None,
        None,
    )?)?;
    let approvals: Vec<Approval> = approver_keys
        .iter()
        .zip(policy.trustees.iter())
        .map(|(key, trustee)| Approval::signed(trustee.id.clone(), request.request_hash(), key))
        .collect();
    let (result, receipt) = BreakGlass::authorize(policy, &request, &approvals, bucket);
    let receipt_entry_hash = kernel.log_break_glass_receipt(&receipt, &approvals)?;
    let mut token = result.map_err(|e| anyhow!("drill quorum authorization failed: {}", e))?;
    kernel.sign_break_glass_token(&mut token, receipt_entry_hash)?;
    Ok(token)
}

/// Runs a rehearsal, and once more when it failed across a ten-minute mark.
///
/// A break-glass token is good only inside the ten-minute window it was
/// minted in (`assert_token_valid`), by design. A rehearsal mints its tokens
/// and spends them a moment later, so one that starts just before a window
/// ends is refused with "break-glass token expired": true of those tokens,
/// and no finding about the build. The window is read before the rehearsal
/// and again after a failure; if it moved, `note` is told the first error and
/// the rehearsal runs again from the start. The second result stands
/// whatever it is, so a real fault is reported one rehearsal later at worst
/// and is never swallowed. A failure inside one window is the rehearsal's
/// own and is returned as it is.
fn rehearse_within_one_window<T>(
    mut window_now: impl FnMut() -> Result<TimeBucket>,
    mut rehearse: impl FnMut() -> Result<T>,
    note: impl FnOnce(&anyhow::Error),
) -> Result<T> {
    let started_in = window_now()?;
    let first = match rehearse() {
        Ok(done) => return Ok(done),
        Err(first) => first,
    };
    match window_now() {
        Ok(now) if now != started_in => {}
        _ => return Err(first),
    }
    note(&first);
    rehearse()
}

/// Rehearse the whole break-glass path in an isolated sandbox and report whether
/// it works end to end. Everything — the kernel DB, the vault, the trustee keys —
/// is ephemeral and discarded when the temp dir drops, so this touches nothing
/// real. Exits non-zero (via the returned `Err`) if any step fails.
fn cmd_drill(threshold: u8, trustees: u8) -> Result<()> {
    cmd_drill_with(threshold, trustees, TimeBucket::now_10min, drill_rehearsal)
}

/// [`cmd_drill`] with its clock and its rehearsal passed in, so a test can
/// walk it across a ten-minute mark without waiting for one.
fn cmd_drill_with(
    threshold: u8,
    trustees: u8,
    window_now: impl FnMut() -> Result<TimeBucket>,
    mut rehearsal: impl FnMut(u8, u8) -> Result<()>,
) -> Result<()> {
    if threshold == 0 || trustees == 0 || threshold > trustees {
        return Err(anyhow!(
            "drill needs 1 <= threshold <= trustees (got {}-of-{})",
            threshold,
            trustees
        ));
    }

    println!("=== Break-glass drill ===");
    println!(
        "Rehearsing a {}-of-{} quorum end to end in a throwaway sandbox — temp DB, \
         temp vault, ephemeral keys, all discarded after. Nothing real is touched.",
        threshold, trustees
    );
    println!();

    rehearse_within_one_window(
        window_now,
        || rehearsal(threshold, trustees),
        |first| {
            println!(
                "  {} the ten-minute window the tokens were minted in ended during the \
                 rehearsal ({first:#}). A token is good only inside its own window, so \
                 that is no finding about this build: rehearsing once more, from the start.",
                DR_WARN
            );
            println!();
        },
    )
}

/// One rehearsal, in its own sandbox: the body of [`cmd_drill`], which runs
/// it a second time only when the first crossed a ten-minute mark.
fn drill_rehearsal(threshold: u8, trustees: u8) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db_str = temp.path().join("witness.db").to_string_lossy().to_string();
    let vault_path = temp.path().join("vault");

    let cfg = kernel_config(&db_str, "ruleset:drill", DRILL_SEED);
    let ruleset_hash = cfg.ruleset_hash;
    let envelope = "drill-rehearsal";

    // One kernel for the whole rehearsal: it authorizes both tokens, signs the
    // redemption row when the unseal token is spent, and answers the vault's
    // receipt lookups — exactly the handle `unseal` uses in production.
    let mut kernel = Kernel::open(&cfg)?;
    let device_vk = kernel.device_verifying_key();

    let trustee_keys: Vec<SigningKey> = (0..trustees)
        .map(|i| SigningKey::from_bytes(&[0xA0u8.wrapping_add(i); 32]))
        .collect();
    let entries: Vec<crate::break_glass::TrusteeEntry> = trustee_keys
        .iter()
        .enumerate()
        .map(|(i, key)| crate::break_glass::TrusteeEntry {
            id: TrusteeId::new(&format!("drill-trustee-{}", i + 1)),
            public_key: key.verifying_key().to_bytes(),
        })
        .collect();
    let policy = crate::break_glass::QuorumPolicy::new(threshold, entries)?;
    kernel.set_break_glass_policy(&policy)?;
    let crypto_mode = policy.vault.crypto_mode;
    println!(
        "  {} set up a {}-of-{} sandbox quorum",
        DR_OK, policy.n, policy.m
    );

    let approvers = &trustee_keys[..threshold as usize];
    let mut seal_token = drill_authorize(&mut kernel, &policy, envelope, ruleset_hash, approvers)?;
    let mut unseal_token =
        drill_authorize(&mut kernel, &policy, envelope, ruleset_hash, approvers)?;
    println!(
        "  {} {} trustees approved; two break-glass tokens minted (one to seal, one to unseal)",
        DR_OK, threshold
    );

    let vault = Vault::new(VaultConfig {
        local_path: vault_path,
        crypto_mode,
        key_material: crate::VaultKeyMaterial::from_env(),
    })?;

    let payload =
        b"SecuraCV break-glass drill \xE2\x80\x94 throwaway payload, safe to discard".to_vec();
    let mut raw = payload.clone();
    vault.seal(
        envelope,
        &mut seal_token,
        ruleset_hash,
        &mut raw,
        &device_vk,
        |hash| kernel.break_glass_receipt_outcome(envelope, ruleset_hash, hash),
    )?;
    println!("  {} sealed a throwaway envelope", DR_OK);

    // Burn-first, exactly as `unseal` does — nonce burned and the signed
    // redemption receipt appended — then recover.
    let granted_entry_hash = unseal_token.receipt_entry_hash();
    let created_bucket = crate::handoff::handoff_bucket_now()?;
    let redemption_entry_hash = kernel.redeem_token_durably(&unseal_token)?;
    let clear = zeroize::Zeroizing::new(vault.unseal(
        envelope,
        &mut unseal_token,
        ruleset_hash,
        &device_vk,
        |hash| kernel.break_glass_receipt_outcome(envelope, ruleset_hash, hash),
    )?);
    println!("  {} unsealed it with a fresh quorum token", DR_OK);

    // The production release tail: the device-signed unseal record, the
    // handoff sidecar, then the cleartext — into the sandbox — and the
    // sidecar must verify under the drill's pinned device key.
    let matches = *clear == payload;
    let raw_path = temp.path().join("drill.raw");
    let out = crate::handoff::release_unsealed(
        &mut kernel,
        clear,
        &crate::handoff::UnsealRelease {
            raw_path: &raw_path,
            redemption_entry_hash,
            granted_entry_hash,
            recipient: None,
            created_bucket,
            tool_version: env!("CARGO_PKG_VERSION"),
        },
        &mut crate::handoff::FsReleaseIo,
    )?;
    let sidecar = std::fs::read(&out.sidecar_path)?;
    let report = crate::handoff::verify_sidecar(
        &sidecar,
        &out.raw_path,
        &crate::handoff::VerifyOptions {
            pinned: Some(device_vk),
            anchors_dir: None,
            tsa_cas: &[],
        },
    )?;
    if report.verdict() != "valid" {
        return Err(anyhow!(
            "drill failed: the handoff sidecar did not verify ({})",
            report
                .first_failure()
                .map(|c| format!("{}: {}", c.subject, c.detail))
                .unwrap_or_else(|| report.verdict().to_string())
        ));
    }
    println!(
        "  {} recorded the unseal and verified its handoff sidecar",
        DR_OK
    );

    println!();
    if matches {
        println!(
            "  {} recovered payload matches the original, byte for byte",
            DR_OK
        );
        println!();
        println!("Result: DRILL PASSED — break-glass works end to end on this build.");
        Ok(())
    } else {
        println!(
            "  {} recovered payload does NOT match what was sealed",
            DR_BAD
        );
        Err(anyhow!(
            "drill failed: the unsealed payload did not match the sealed payload"
        ))
    }
}

// --------------------------------------------------------------------------- //
// Guided setup: `init` + `trustee enroll`, backed by a plaintext draft file
// that is kept SEPARATE from the committed QuorumPolicy. QuorumPolicy::validate
// rejects an empty/partial roster by design (Invariant V), so the draft is where
// a half-finished enrollment lives until it can commit a valid n-of-m — the
// validator never sees a partial roster.
// --------------------------------------------------------------------------- //

#[derive(serde::Serialize, serde::Deserialize)]
struct DraftTrustee {
    id: String,
    public_key_hex: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SetupDraft {
    threshold: u8,
    target_trustees: u8,
    trustees: Vec<DraftTrustee>,
}

/// The draft lives next to the database unless overridden. It holds only public
/// keys and counts — no secrets — so it is a plain (non-encrypted) file.
fn draft_path(db_path: &str, draft_override: Option<&str>) -> String {
    match draft_override {
        Some(p) => p.to_string(),
        None => format!("{}.setup-draft.json", db_path),
    }
}

fn read_draft(path: &str) -> Result<Option<SetupDraft>> {
    if !std::path::Path::new(path).exists() {
        return Ok(None);
    }
    let json = std::fs::read_to_string(path)
        .map_err(|e| anyhow!("failed to read setup draft {}: {}", path, e))?;
    let draft: SetupDraft =
        serde_json::from_str(&json).map_err(|e| anyhow!("invalid setup draft {}: {}", path, e))?;
    Ok(Some(draft))
}

fn write_draft(path: &str, draft: &SetupDraft) -> Result<()> {
    let json = format!("{}\n", serde_json::to_string_pretty(draft)?);
    std::fs::write(path, json).map_err(|e| anyhow!("failed to write setup draft {}: {}", path, e))
}

/// Write secret bytes to `path` with restricted permissions, hardened against
/// two failure modes the plain `OpenOptions().mode(0o600)` pattern has.
///
/// 1. **Symlink following.** `O_NOFOLLOW` makes the open fail if the final
///    path component is a symlink, so a pre-planted symlink cannot redirect
///    the write (or, on read-back, leak the secret through an attacker's link).
/// 2. **Mode ignored on a pre-existing file.** `.mode()` applies only when the
///    file is *created*; if the path already exists (perhaps mode 0644), the
///    requested 0600 is silently ignored. An explicit post-open
///    `set_permissions(0600)` guarantees the mode regardless.
///
/// The file is created if absent and truncated if present (secrets are
/// overwritten wholesale, never appended).
#[cfg(unix)]
fn write_secret_file(path: &str, bytes: &[u8]) -> Result<()> {
    use std::fs::{OpenOptions, Permissions};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| anyhow!("failed to open {} for a secret write: {}", path, e))?;
    // Enforce 0600 even if the file already existed with laxer permissions.
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_secret_file(path: &str, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes).map_err(|e| anyhow!("failed to write {}: {}", path, e))
}

/// Write a NEW secret file, mode 0600: refuses an existing path (including a
/// symlink, dangling or not) instead of truncating it, so a key file is
/// never overwritten. Errors name no path.
pub(super) fn write_new_secret_file(path: &str, bytes: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow!("{OUTPUT_EXISTS}")
        } else {
            anyhow!("failed to create the key file: {e}")
        }
    })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| anyhow!("failed to write the key file: {e}"))
}

/// Write a freshly-minted trustee signing key (hex) to `path`, mode 0600 — this
/// IS a secret, unlike the draft. Matches the format `approve --signing-key`
/// reads.
fn write_signing_key_file(path: &str, signing_key: &SigningKey) -> Result<()> {
    write_secret_file(
        path,
        format!("{}\n", hex_vec(&signing_key.to_bytes())).as_bytes(),
    )
}

fn print_setup_next_steps(draft: &SetupDraft) {
    let n = draft.trustees.len();
    let target = draft.target_trustees as usize;
    println!();
    if n < target {
        println!(
            "Next: enroll {} more trustee(s) — the policy goes live when all {} are enrolled:",
            target - n,
            target
        );
    } else {
        println!("Setup complete. Rehearse and verify:");
        println!(
            "  break_glass drill --threshold {} --trustees {}",
            draft.threshold, draft.target_trustees
        );
        println!("  break_glass doctor");
        return;
    }
    println!("  break_glass trustee enroll --id <name> --public-key <HEX>");
    println!(
        "  (each trustee makes their key on their own machine: break_glass trustee keygen --id <name> --output <name>.tkey)"
    );
}

fn cmd_init(
    threshold: u8,
    trustees: u8,
    db_path: &str,
    ruleset_id: &str,
    device_key_seed: &str,
    draft_override: Option<&str>,
) -> Result<()> {
    if threshold == 0 || trustees == 0 || threshold > trustees {
        return Err(anyhow!(
            "init needs 1 <= threshold <= trustees (got {}-of-{})",
            threshold,
            trustees
        ));
    }

    println!("=== Break-glass setup — init ===");

    // A NEW device is provisioned here, so this is where a weak seed is
    // refused (a bare passphrase through the legacy derivation is
    // brute-forceable offline; ENTERPRISE_CUSTODY.md §5). The exemption is
    // for a database that already holds a pinned identity under this seed —
    // not for a path that merely exists (an empty pre-created file would be
    // provisioned by `Kernel::open` below with whatever seed it is given) —
    // so the check never locks out a device that is already provisioned and
    // never waves through one that is not.
    if !database_is_provisioned(db_path, device_key_seed) {
        crate::validate_new_seed_strength(device_key_seed)
            .map_err(|e| anyhow!("refusing to provision a new device: {}", e))?;
    }

    // Open the kernel once: this creates the (encrypted) database and pins the
    // device identity, so `authorize`/`witnessd` recognize this seed later.
    let cfg = kernel_config(db_path, ruleset_id, device_key_seed);
    let kernel = Kernel::open(&cfg)?;
    let device_vk = kernel.device_verifying_key();
    drop(kernel);
    println!(
        "  {} device identity pinned: {}",
        DR_OK,
        short_fp(&device_vk.to_bytes())
    );

    let dpath = draft_path(db_path, draft_override);
    if let Some(existing) = read_draft(&dpath)? {
        // Idempotent: report state rather than clobbering an in-progress setup.
        println!(
            "  {} setup already in progress: {} of {} trustees enrolled toward a {}-of-{} quorum",
            DR_OK,
            existing.trustees.len(),
            existing.target_trustees,
            existing.threshold,
            existing.target_trustees
        );
        print_setup_next_steps(&existing);
        return Ok(());
    }

    let draft = SetupDraft {
        threshold,
        target_trustees: trustees,
        trustees: Vec::new(),
    };
    write_draft(&dpath, &draft)?;
    println!(
        "  {} started a {}-of-{} setup draft ({})",
        DR_OK, threshold, trustees, dpath
    );
    println!(
        "    the quorum policy commits automatically once all {} trustees are enrolled",
        trustees
    );
    print_setup_next_steps(&draft);
    Ok(())
}

/// Printed to stderr by `trustee enroll --generate`.
const ENROLL_GENERATE_DEPRECATED: &str = "WARNING: trustee enroll --generate is deprecated: \
     it leaves the operator holding the trustee's secret. Have the trustee run \
     break_glass trustee keygen on their own machine and enroll the public key it prints \
     with --public-key.";

/// The refusal when a NEW trustee key's passphrase has no source.
const NO_NEW_PASSPHRASE_SOURCE: &str =
    "a new trustee key needs a passphrase: run on a terminal or pass --passphrase-fd";

/// The refusal when `--output` names an existing file.
pub(super) const OUTPUT_EXISTS: &str =
    "the output file already exists; this tool never overwrites a key file";

/// The public-key block every trustee key command prints: the full key
/// (what the operator enrolls) and the fingerprint (what is read back).
fn trustee_key_lines(header: &str, public_key: &[u8; 32]) -> String {
    format!(
        "{header}\n  public key  {}\n  fingerprint {}\n",
        hex32(public_key),
        short_fp(public_key)
    )
}

/// What `trustee keygen` prints.
fn keygen_lines(id: &str, public_key: &[u8; 32]) -> String {
    let mut out = trustee_key_lines(
        &format!("trustee key for '{id}': wrapped under your passphrase (Argon2id, mode 0600)"),
        public_key,
    );
    out.push_str(&format!(
        "Give the operator the public key above for: break_glass trustee enroll --id {id} --public-key <it>\n"
    ));
    out.push_str(
        "Read the fingerprint back when they enroll you. The key file and its passphrase stay with you.\n",
    );
    out
}

/// What `trustee wrap` prints.
fn wrap_lines(id: &str, public_key: &[u8; 32]) -> String {
    let mut out = trustee_key_lines(
        &format!("trustee key for '{id}': wrapped under your passphrase (Argon2id, mode 0600)"),
        public_key,
    );
    out.push_str("now destroy the plaintext file; this tool does not delete it\n");
    out
}

/// What `trustee pubkey` prints. `id` is the wrapped file's trustee id;
/// a plaintext file has none.
fn pubkey_lines(id: Option<&str>, public_key: &[u8; 32]) -> String {
    let header = match id {
        Some(id) => format!("trustee key for '{id}': wrapped (TKG1); the passphrase opened it"),
        None => "trustee key: plaintext (unwrapped)".to_string(),
    };
    trustee_key_lines(&header, public_key)
}

/// The prompt for a NEW trustee-key passphrase.
fn new_passphrase_prompt(id: &str) -> String {
    format!("new passphrase for trustee key '{id}': ")
}

/// The prompt that asks for a new passphrase a second time.
const REPEAT_PASSPHRASE_PROMPT: &str = "repeat it: ";

/// Read a NEW passphrase for a trustee key: one line from a plain fd, or
/// typed twice where a prompt is shown.
fn read_new_trustee_passphrase(
    id: &str,
    input: &mut PassphraseInput,
) -> Result<zeroize::Zeroizing<String>> {
    input
        .read_new(&new_passphrase_prompt(id), REPEAT_PASSPHRASE_PROMPT)
        .map_err(|e| match e {
            PassphraseError::NoSource => anyhow!("{NO_NEW_PASSPHRASE_SOURCE}"),
            PassphraseError::Failed(e) => e,
        })
}

/// Seal `seed` for `id` under a new passphrase, prove the result opens to
/// the same key, and write it to `output` (never overwriting). Returns the
/// public key.
fn write_wrapped_trustee_key(
    seed: &[u8; 32],
    id: &str,
    output: &str,
    input: &mut PassphraseInput,
) -> Result<[u8; 32]> {
    let passphrase = read_new_trustee_passphrase(id, input)?;
    let tkg1 = tkg1_seal(seed, id, &passphrase)?;
    let text = trustee_key_file_text(&tkg1);
    // Open what is about to be written before writing it: a file this tool
    // reports as made must open with the passphrase just given.
    let check = parse_trustee_key_file_text(&text)?;
    if *check.open(&passphrase)? != *seed {
        return Err(anyhow!(
            "trustee key: the wrapped file did not open to the same key"
        ));
    }
    write_new_secret_file(output, text.as_bytes())?;
    Ok(check.public_key)
}

fn cmd_trustee_keygen(id: &str, output: &str, passphrase_fd: Option<i32>) -> Result<()> {
    check_trustee_key_id(id)?;
    if std::path::Path::new(output).symlink_metadata().is_ok() {
        return Err(anyhow!("{OUTPUT_EXISTS}"));
    }
    let mut input = passphrase_input(passphrase_fd)?;
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    rand::rngs::SysRng
        .try_fill_bytes(&mut seed[..])
        .map_err(|_| anyhow!("OS RNG unavailable"))?;
    let public_key = write_wrapped_trustee_key(&seed, id, output, &mut input)?;
    print!("{}", keygen_lines(id, &public_key));
    Ok(())
}

fn cmd_trustee_wrap(
    signing_key_path: &str,
    id: &str,
    output: &str,
    passphrase_fd: Option<i32>,
) -> Result<()> {
    check_trustee_key_id(id)?;
    let seed = match read_trustee_key_file(signing_key_path)? {
        TrusteeKeyFile::Plaintext(seed) => seed,
        TrusteeKeyFile::Wrapped(_) => {
            return Err(anyhow!(
                "the signing key file is already wrapped (securacv-trustee-key:v1); nothing to do"
            ))
        }
    };
    if std::path::Path::new(output).symlink_metadata().is_ok() {
        return Err(anyhow!("{OUTPUT_EXISTS}"));
    }
    let mut input = passphrase_input(passphrase_fd)?;
    let public_key = write_wrapped_trustee_key(&seed, id, output, &mut input)?;
    print!("{}", wrap_lines(id, &public_key));
    Ok(())
}

fn cmd_trustee_pubkey(signing_key_path: &str, passphrase_fd: Option<i32>) -> Result<()> {
    let mut input = passphrase_input(passphrase_fd)?;
    let (id, seed) = match read_trustee_key_file(signing_key_path)? {
        TrusteeKeyFile::Wrapped(wrapped) => {
            let seed = open_wrapped(&wrapped, &mut input)?;
            (Some(wrapped.id), seed)
        }
        TrusteeKeyFile::Plaintext(seed) => {
            eprintln!("{}", plaintext_key_warning(signing_key_path));
            (None, seed)
        }
    };
    let public_key = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    print!("{}", pubkey_lines(id.as_deref(), &public_key));
    Ok(())
}

// A CLI handler whose parameters map one-to-one to `trustee enroll` flags; the
// arguments are all distinct and independently meaningful, so a bag struct would
// obscure more than it helps.
#[allow(clippy::too_many_arguments)]
fn cmd_trustee_enroll(
    id: &str,
    generate: bool,
    output: Option<&str>,
    public_key: Option<&str>,
    db_path: &str,
    ruleset_id: &str,
    device_key_seed: &str,
    draft_override: Option<&str>,
) -> Result<()> {
    let dpath = draft_path(db_path, draft_override);
    let mut draft = read_draft(&dpath)?
        .ok_or_else(|| anyhow!("no setup in progress — run `break_glass init` first"))?;

    let id = id.trim();
    if id.is_empty() {
        return Err(anyhow!("trustee id cannot be empty"));
    }
    if draft.trustees.iter().any(|t| t.id == id) {
        return Err(anyhow!("trustee id '{}' is already enrolled", id));
    }
    if draft.trustees.len() >= draft.target_trustees as usize {
        return Err(anyhow!(
            "the draft already has its target of {} trustees — re-init to change the target",
            draft.target_trustees
        ));
    }

    // Resolve the trustee's public key: mint a fresh keypair, or import one.
    let public_key_bytes: [u8; 32] = match (generate, public_key) {
        (true, _) => {
            eprintln!("{ENROLL_GENERATE_DEPRECATED}");
            let out = output.ok_or_else(|| {
                anyhow!("--generate requires --output <file> to save the trustee's signing key")
            })?;
            let mut seed = [0u8; 32];
            rand::rngs::SysRng
                .try_fill_bytes(&mut seed[..])
                .map_err(|_| anyhow!("OS RNG unavailable"))?;
            let signing_key = SigningKey::from_bytes(&seed);
            seed.zeroize();
            write_signing_key_file(out, &signing_key)?;
            println!(
                "  {} minted a signing key for '{}' → {} (secret, mode 0600 — hand it to the trustee)",
                DR_OK, id, out
            );
            signing_key.verifying_key().to_bytes()
        }
        (false, Some(hex_str)) => {
            let bytes = hex::decode(hex_str.trim())
                .map_err(|e| anyhow!("invalid public key hex: {}", e))?;
            if bytes.len() != 32 {
                return Err(anyhow!("public key must be 32 bytes, got {}", bytes.len()));
            }
            let mut pk = [0u8; 32];
            pk.copy_from_slice(&bytes);
            crate::crypto::signatures::verifying_key_strict(&pk)
                .map_err(|_| anyhow!("not a valid Ed25519 public key"))?;
            pk
        }
        (false, None) => {
            return Err(anyhow!(
                "provide either --public-key <HEX> or --generate --output <file>"
            ));
        }
    };

    // Reject a reused key: quorum independence is a property of the KEYS, not
    // just the ids (Invariant V) — mirrors QuorumPolicy::validate, but fails now
    // with a clear message instead of at commit.
    let public_key_hex = hex_vec(&public_key_bytes);
    if draft
        .trustees
        .iter()
        .any(|t| t.public_key_hex == public_key_hex)
    {
        return Err(anyhow!(
            "that public key is already enrolled under another trustee — quorum independence requires distinct keys"
        ));
    }

    draft.trustees.push(DraftTrustee {
        id: id.to_string(),
        public_key_hex,
    });
    write_draft(&dpath, &draft)?;
    println!(
        "  {} enrolled trustee '{}' ({}/{})",
        DR_OK,
        id,
        draft.trustees.len(),
        draft.target_trustees
    );

    // Commit the real policy once the roster is COMPLETE. Committing earlier
    // (at the threshold) made every later enrollment a silent mutation of a
    // LIVE policy — exactly the roster-rewrite path the quorum gate closes
    // (Invariant V; spec/quorum_unseal_v2.md §3.1). A complete-roster commit
    // is a bootstrap on a fresh database and needs no approvals.
    if draft.trustees.len() == draft.target_trustees as usize {
        let entries = draft
            .trustees
            .iter()
            .map(|t| {
                let bytes = hex::decode(&t.public_key_hex)
                    .map_err(|e| anyhow!("corrupt draft key for {}: {}", t.id, e))?;
                let mut pk = [0u8; 32];
                if bytes.len() != 32 {
                    return Err(anyhow!("corrupt draft key for {}", t.id));
                }
                pk.copy_from_slice(&bytes);
                Ok(crate::break_glass::TrusteeEntry {
                    id: TrusteeId::new(&t.id),
                    public_key: pk,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let policy = crate::break_glass::QuorumPolicy::new(draft.threshold, entries)?;
        let cfg = kernel_config(db_path, ruleset_id, device_key_seed);
        let mut kernel = Kernel::open(&cfg)?;
        // A stored policy that cannot be loaded is not a live one: refuse with
        // the recorded load error (D7), never the "already live / policy
        // CHANGE" guidance below, whose `policy propose` would refuse too.
        // The locked re-read inside the gated set stays the backstop.
        kernel.break_glass_policy_checked()?;
        match kernel.set_break_glass_policy_gated(&policy, &[], TimeBucket::now_10min()?) {
            Ok(_) => println!(
                "  {} quorum policy is live: {}-of-{}",
                DR_OK, policy.n, policy.m
            ),
            Err(e) => {
                return Err(anyhow!(
                    "a policy is already live, so this enrollment is a policy CHANGE and needs \
                     current-quorum consent: {} — use `break_glass policy propose` / \
                     `policy approve` / `policy set --approvals`",
                    e
                ));
            }
        }
    }

    print_setup_next_steps(&draft);
    Ok(())
}

fn cmd_receipts(
    db_path: &str,
    public_key_hex: Option<&str>,
    public_key_file: Option<&str>,
    key_source: DbKeySource,
    verbose: bool,
) -> Result<()> {
    let conn = open_kernel_db(db_path, &key_source, OpenMode::ReadOnly)?;
    let (verifying_key, provenance) =
        load_verifying_key_with_source(&conn, public_key_hex, public_key_file)?;
    let policy = load_break_glass_policy(&conn)?;
    // Ground truth for a receipt's declared `policy_commitment`: the
    // authenticated policy-change history (chain + device signature + approvals
    // binding + per-transition quorum consent). See verify::verify_receipt_quorum.
    let lineage_keys = crate::verify_helpers::lineage_verifying_keys(&conn, &verifying_key)?;
    let policy_history = crate::verify::load_authenticated_policy_eras(&conn, &lineage_keys, None)?;
    let mut stmt = conn.prepare(
        "SELECT id, created_at, payload_json, approvals_json, prev_hash, entry_hash, signature, pq_signature, pq_scheme FROM break_glass_receipts ORDER BY id ASC",
    )?;
    let mut rows = stmt.query([])?;

    println!("=== Break-Glass Receipts ===");
    println!(
        "{}",
        provenance.describe(&verifying_key, lineage_keys.len())
    );
    let mut n = 0usize;
    let mut expected_prev = [0u8; 32];
    let mut invalid_count = 0usize;
    let mut redemptions = crate::verify::RedemptionLedger::default();
    while let Some(row) = rows.next()? {
        let policy = policy
            .as_ref()
            .ok_or_else(|| anyhow!("break-glass quorum policy is not configured"))?;
        let id: i64 = row.get(0)?;
        let created_at: i64 = row.get(1)?;
        let payload: String = row.get(2)?;
        let approvals_json: String = row.get(3)?;
        let prev_hash_bytes: Vec<u8> = row.get(4)?;
        let entry_hash_bytes: Vec<u8> = row.get(5)?;
        let signature_bytes: Vec<u8> = row.get(6)?;
        let pq_signature: Option<Vec<u8>> = row.get(7)?;
        let pq_scheme: Option<String> = row.get(8)?;
        let prev_hash = blob32_vec(prev_hash_bytes, "break_glass_receipts.prev_hash")?;
        let entry_hash = blob32_vec(entry_hash_bytes, "break_glass_receipts.entry_hash")?;
        let signature_set = SignatureSet::from_storage(&signature_bytes, pq_signature, pq_scheme)?;
        let signature = signature_set.ed25519_signature_array()?;
        let receipt: crate::BreakGlassReceipt = serde_json::from_str(&payload)?;
        let outcome = match &receipt.outcome {
            BreakGlassOutcome::Granted if receipt.is_emergency() => "GRANTED-EMERGENCY",
            BreakGlassOutcome::Granted if receipt.not_before_s().is_some() => "GRANTED-DELAYED",
            BreakGlassOutcome::Granted => "GRANTED",
            BreakGlassOutcome::Denied { .. } => "DENIED",
            BreakGlassOutcome::TokenRedeemed { .. } => "REDEEMED",
            BreakGlassOutcome::Unsealed { .. } => "UNSEALED",
            BreakGlassOutcome::Vetoed {
                after_redemption: true,
                ..
            } => "VETOED-AFTER-REDEMPTION",
            BreakGlassOutcome::Vetoed { .. } => "VETOED",
        };

        let mut status = "VALID";
        let mut issues = Vec::new();
        if prev_hash != expected_prev {
            status = "INVALID";
            issues.push(format!(
                "prev_hash mismatch (stored={}, expected={})",
                hex_vec(&prev_hash),
                hex_vec(&expected_prev)
            ));
        }
        let computed = hash_entry(&expected_prev, payload.as_bytes());
        if computed != entry_hash {
            status = "INVALID";
            issues.push(format!(
                "entry_hash mismatch (computed={}, stored={})",
                hex_vec(&computed),
                hex_vec(&entry_hash)
            ));
        }
        // Receipts are signed by the device key current at write time, so a
        // post-rotation row legitimately verifies under a later lineage key.
        if !lineage_keys.iter().any(|key| {
            verify_entry_signature(
                key,
                &entry_hash,
                &signature_set,
                SignatureMode::Compat,
                None,
                DOMAIN_BREAK_GLASS_RECEIPT,
            )
            .is_ok()
        }) {
            status = "INVALID";
            issues.push(format!(
                "signature mismatch (stored={})",
                hex_vec64(&signature)
            ));
        }
        match serde_json::from_str::<Vec<Approval>>(&approvals_json) {
            Ok(approvals) => {
                let commitment = approvals_commitment(&approvals);
                if commitment != receipt.approvals_commitment {
                    status = "INVALID";
                    issues.push(format!(
                        "approvals commitment mismatch (stored={}, expected={})",
                        hex_vec(&receipt.approvals_commitment),
                        hex_vec(&commitment)
                    ));
                }
                // Quorum re-derivation (Invariant V): shared with log_verify /
                // API verify so the CLI cannot report a forged or under-quorum
                // Granted receipt as VALID. Resolves the receipt's policy era
                // against the signed policy-change history.
                if let Err(err) = crate::verify::verify_receipt_quorum(
                    policy,
                    &policy_history,
                    &receipt,
                    &approvals,
                ) {
                    status = "INVALID";
                    issues.push(format!("approvals invalid: {}", err));
                }
                // Token redemptions: one signed row per spent nonce, naming
                // the grant it redeems — shared with log_verify.
                if let Err(err) = redemptions.observe(&receipt, entry_hash, &approvals) {
                    status = "INVALID";
                    issues.push(format!("redemption invalid: {}", err));
                }
            }
            Err(e) => {
                status = "INVALID";
                issues.push(format!("approvals parse error: {}", e));
            }
        }
        if status == "INVALID" {
            invalid_count += 1;
        }
        // Every field read back from the database is display_safe'd: a row
        // another build (or a device-key holder) wrote is not trusted to be
        // free of line-forging characters just because this build refuses them.
        println!(
            "#{} @{}: {} envelope={} trustees={:?} [{}]",
            id,
            created_at,
            outcome,
            crate::break_glass::display_safe(&receipt.vault_envelope_id),
            receipt
                .trustees_used
                .iter()
                .map(|t| t.0.clone())
                .collect::<Vec<_>>(),
            status
        );
        if let Some(context) = &receipt.context {
            use crate::break_glass::display_safe;
            println!(
                "  requested by: {} (reason: {}{})",
                display_safe(&context.requester_name),
                display_safe(&context.reason_code),
                context
                    .case_ref
                    .as_deref()
                    .map(|case_ref| format!(", case {}", display_safe(case_ref)))
                    .unwrap_or_default()
            );
        }
        if verbose {
            println!("  prev_hash: {}", hex_vec(&prev_hash));
            println!("  entry_hash: {}", hex_vec(&entry_hash));
            println!("  signature: {}", hex_vec64(&signature));
            if let BreakGlassOutcome::Denied { reason } = &receipt.outcome {
                println!("  reason: {}", crate::break_glass::display_safe(reason));
            }
            // The deterministic §3.6 human-readable record (the 21 CFR 11.50
            // triad): printed name, UTC time, and the meaning each signature
            // carries. Same receipt, same text, on every tool.
            for line in receipt.render_human().lines() {
                println!("  | {}", line);
            }
            if !issues.is_empty() {
                for issue in issues {
                    println!("  verification: {}", issue);
                }
            }
        } else if !issues.is_empty() {
            for issue in issues {
                println!("  verification: {}", issue);
            }
        }
        expected_prev = entry_hash;
        n += 1;
    }
    // A nonce the unsigned anti-replay table burned with no signed
    // redemption row behind it: the ledger says a token was spent, the chain
    // says it was not.
    if let Err(err) = redemptions.reconcile_consumed(&conn) {
        invalid_count += 1;
        println!("  verification: {}", err);
    }
    let unsealed = redemptions.unsealed();
    println!(
        "Total: {}{}{}",
        n,
        if unsealed > 0 {
            format!(", {} unsealed", unsealed)
        } else {
            String::new()
        },
        provenance.verdict_suffix()
    );
    if invalid_count > 0 {
        return Err(anyhow!(
            "receipt verification failed for {} entr{} (run log_verify for full audit)",
            invalid_count,
            if invalid_count == 1 { "y" } else { "ies" }
        ));
    }
    Ok(())
}

fn granted_lines(receipt: &crate::BreakGlassReceipt, token: &BreakGlassToken) -> Vec<String> {
    let expires_bucket = token.expires_bucket();
    let mut lines = vec![
        if receipt.is_emergency() {
            "GRANTED (EMERGENCY PROFILE — no cooling-off)".to_string()
        } else {
            "GRANTED".to_string()
        },
        format!("Expires:     bucket {}", expires_bucket.start_epoch_s),
        format!(
            "Trustees:    {:?}",
            receipt
                .trustees_used
                .iter()
                .map(|t| t.0.clone())
                .collect::<Vec<_>>()
        ),
    ];
    if let Some(not_before_s) = receipt.not_before_s() {
        lines.push(format!(
            "Not before:  {} — the token redeems only in {}",
            utc_string(not_before_s),
            bucket_window(&expires_bucket)
        ));
    }
    if let Some(terms) = &receipt.custody_terms {
        if !terms.notify_trustees.is_empty() {
            lines.push(format!(
                "Notify:      {:?} — every trustee, signer or not. This device sends nothing: \
                 tell each one over their precommitted channel, with the grant hash below.",
                terms
                    .notify_trustees
                    .iter()
                    .map(|t| crate::break_glass::display_safe(&t.0))
                    .collect::<Vec<_>>()
            ));
        }
    }
    lines
}

/// The lines `authorize` prints after a custody-epoch grant: the grant hash a
/// trustee vetoes by, and the anchoring step the design asks for (procedural:
/// this command makes no network call).
fn custody_followup_lines(
    receipt: &crate::BreakGlassReceipt,
    receipt_entry_hash: &[u8; 32],
    db_path: &str,
) -> Vec<String> {
    if receipt.custody_terms.is_none() {
        return Vec::new();
    }
    let mut lines = vec![format!("Grant hash:  {}", hex32(receipt_entry_hash))];
    if receipt.not_before_s().is_some() {
        lines.push(format!(
            "Veto:        any one trustee may stop it: break_glass veto --grant {} --trustee \
             <name> --signing-key <name>.tkey --output <name>.veto, then the operator runs \
             break_glass record-veto --veto <name>.veto --db {}",
            hex32(receipt_entry_hash),
            db_path
        ));
    }
    lines.push(format!(
        "Anchor now:  log_anchor --db {} request --policy <anchor-policy.json> --subject \
         break_glass_receipt_head (fixes the pending grant in time externally; not done by this \
         command)",
        db_path
    ));
    lines
}

fn cmd_veto(
    grant_hex: &str,
    trustee: &str,
    signing_key_path: &str,
    passphrase_fd: Option<i32>,
    output: &str,
) -> Result<()> {
    let mut passphrase = passphrase_input(passphrase_fd)?;
    let grant = parse_hex32(grant_hex)?;
    let trustee = TrusteeId::new(trustee);
    crate::break_glass::check_text_field("trustee id", &trustee.0)?;
    if std::path::Path::new(output).exists() {
        return Err(anyhow!("{} already exists; refusing to overwrite", output));
    }
    println!("=== Veto — review before signing ===");
    println!("Grant:   {} (Granted receipt entry hash)", hex32(&grant));
    println!("Trustee: {}", crate::break_glass::display_safe(&trustee.0));
    println!(
        "Effect:  once recorded, the grant's token is refused at the unseal gate for good. A \
         veto of a grant already redeemed is recorded and changes nothing."
    );
    println!();
    let signer = load_trustee_signer(signing_key_path, &mut passphrase)?;
    let signature = signer.sign(crate::crypto::signatures::DOMAIN_BREAK_GLASS_VETO, &grant)?;
    let signature: [u8; 64] = signature
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("veto signature is not 64 bytes"))?;
    let veto = crate::break_glass::Veto {
        grant_entry_hash: grant,
        trustee,
        signature,
    };
    std::fs::write(
        output,
        format!("{}\n", serde_json::to_string_pretty(&veto.to_file())?),
    )?;
    println!("Veto written to: {}", output);
    println!("Trustee public key: {}", hex32(&signer.public_key()));
    println!(
        "Give the file to the operator: break_glass record-veto --veto {}",
        output
    );
    Ok(())
}

fn cmd_record_veto(
    veto_path: &str,
    db_path: &str,
    ruleset_id: &str,
    device_key_seed: &str,
) -> Result<()> {
    let json = std::fs::read_to_string(veto_path)
        .map_err(|e| anyhow!("failed to read veto file {}: {}", veto_path, e))?;
    if json.len() > MAX_REQUEST_FILE_BYTES as usize {
        return Err(anyhow!("veto file {} is too large; refusing", veto_path));
    }
    let file: crate::break_glass::VetoFile = serde_json::from_str(&json)
        .map_err(|e| anyhow!("invalid veto file {}: {}", veto_path, e))?;
    let veto = file.into_veto()?;
    let cfg = kernel_config(db_path, ruleset_id, device_key_seed);
    let mut kernel = Kernel::open(&cfg)?;
    let (entry_hash, after_redemption) = kernel.record_veto(&veto)?;
    println!(
        "VETO RECORDED: grant {} stopped by trustee {} (veto record {})",
        hex32(&veto.grant_entry_hash),
        crate::break_glass::display_safe(&veto.trustee.0),
        hex32(&entry_hash)
    );
    if after_redemption {
        println!(
            "NOTE: the grant's token was already redeemed before this veto. The veto is on the \
             record and changes nothing: the cleartext was already released."
        );
    } else {
        println!("The grant's token is now refused at the unseal gate for good.");
    }
    Ok(())
}

fn cmd_pending(db_path: &str, key_source: DbKeySource) -> Result<()> {
    let conn = open_kernel_db(db_path, &key_source, OpenMode::ReadOnly)?;
    let now = TimeBucket::now_10min()?;
    let mut stmt =
        conn.prepare("SELECT payload_json, entry_hash FROM break_glass_receipts ORDER BY id ASC")?;
    let mut rows = stmt.query([])?;
    let mut grants: Vec<([u8; 32], crate::BreakGlassReceipt)> = Vec::new();
    let mut redeemed = std::collections::HashSet::new();
    let mut vetoes: std::collections::HashMap<[u8; 32], String> = Default::default();
    while let Some(row) = rows.next()? {
        let payload: String = row.get(0)?;
        let entry_hash = blob32_vec(row.get(1)?, "break_glass_receipts.entry_hash")?;
        let receipt: crate::BreakGlassReceipt = serde_json::from_str(&payload)?;
        if let Some((_, grant)) = receipt.redeemed_token() {
            redeemed.insert(grant);
        }
        if let Some((grant, trustee, _, _)) = receipt.veto_record() {
            vetoes.insert(grant, trustee.0.clone());
        }
        if matches!(receipt.outcome, BreakGlassOutcome::Granted) && receipt.not_before_s().is_some()
        {
            grants.push((entry_hash, receipt));
        }
    }
    println!("=== Pending unseals (custody epoch) ===");
    println!("Listing only: run `break_glass receipts` to verify the chain these rows come from.");
    let mut shown = 0usize;
    for (hash, grant) in &grants {
        let window = grant.redemption_bucket();
        let window_end = window.start_epoch_s + window.size_s as u64;
        if redeemed.contains(hash) || now.start_epoch_s >= window_end {
            continue;
        }
        shown += 1;
        let state = match vetoes.get(hash) {
            Some(trustee) => format!(
                "VETOED by {} — the token is refused for good",
                crate::break_glass::display_safe(trustee)
            ),
            None if now.start_epoch_s < window.start_epoch_s => {
                "cooling off — any one trustee may veto".to_string()
            }
            None => "redemption window OPEN now — any one trustee may still veto".to_string(),
        };
        println!(
            "grant {} envelope={}",
            hex32(hash),
            crate::break_glass::display_safe(&grant.vault_envelope_id)
        );
        println!("  state:      {}", state);
        println!("  not before: {}", utc_string(window.start_epoch_s));
        println!("  window:     {}", bucket_window(&window));
        if let Some(terms) = &grant.custody_terms {
            println!(
                "  notify:     {} (all trustees; the device sends nothing — deliver over each \
                 one's precommitted channel)",
                terms
                    .notify_trustees
                    .iter()
                    .map(|t| crate::break_glass::display_safe(&t.0))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    println!("Pending: {}", shown);
    Ok(())
}

fn write_token_to_file(path: &str, token: &BreakGlassToken) -> Result<()> {
    let token_file = BreakGlassTokenFile::from_token(token)?;
    let payload = format!("{}\n", serde_json::to_string_pretty(&token_file)?);
    write_secret_file(path, payload.as_bytes())
}

fn read_token_from_file(path: &str) -> Result<BreakGlassTokenFile> {
    let json = std::fs::read_to_string(path)
        .map_err(|e| anyhow!("failed to read token file {}: {}", path, e))?;
    let token_file: BreakGlassTokenFile =
        serde_json::from_str(&json).map_err(|e| anyhow!("invalid token file: {}", e))?;
    Ok(token_file)
}

/// `break_glass unseal --c2pa-png`: the size of the frame the envelope
/// holds (the vault stores none). Without the `c2pa-media` feature it is
/// never constructed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FramePng {
    #[cfg_attr(not(feature = "c2pa-media"), allow(dead_code))]
    width: u32,
    #[cfg_attr(not(feature = "c2pa-media"), allow(dead_code))]
    height: u32,
}

/// What a finished release leaves `--c2pa-png` to do: render the released
/// cleartext and write the PNG. Without the `c2pa-media` feature it is never
/// constructed.
#[cfg_attr(not(feature = "c2pa-media"), allow(dead_code))]
struct FrameJob<'a> {
    out: crate::handoff::UnsealOutput,
    png_path: std::path::PathBuf,
    frame: FramePng,
    frame_len: usize,
    device_key_seed: &'a str,
    ruleset_id: &'a str,
    ruleset_hash: [u8; 32],
}

#[cfg(feature = "c2pa-media")]
impl FrameJob<'_> {
    /// Write the PNG and hand back the line to print. A failure here leaves
    /// the release as it is, and says so.
    fn write(&self) -> Result<String> {
        write_frame_png(
            &self.out,
            &self.png_path,
            self.frame,
            self.frame_len,
            self.device_key_seed,
            self.ruleset_id,
            self.ruleset_hash,
        )
        .map_err(|e| {
            anyhow!(
                "--c2pa-png: {e}. The unseal itself stands (the cleartext, its handoff sidecar \
                 and the signed unseal record are written above); no PNG was written."
            )
        })
    }
}

/// `break_glass unseal`: redeem the token, release the cleartext with its
/// signed record and sidecar, and print the success lines. With
/// `--c2pa-png`, hands back what is left to render.
#[allow(clippy::too_many_arguments)]
fn cmd_unseal<'a>(
    envelope: &str,
    token_path: &str,
    db_path: &str,
    device_key_seed: &'a str,
    ruleset_id: &'a str,
    vault_path: &str,
    output_dir: &str,
    recipient: &crate::handoff::RecipientArgs,
    frame: Option<FramePng>,
) -> Result<Option<FrameJob<'a>>> {
    // A frame size the renderer would refuse spends nothing.
    #[cfg(feature = "c2pa-media")]
    let frame_len = frame
        .map(|f| crate::c2pa_media::rgb24_len(f.width, f.height))
        .transpose()
        .map_err(|e| anyhow!("--c2pa-png: {e}; nothing was recorded and the token is not spent"))?;
    #[cfg(not(feature = "c2pa-media"))]
    let _ = frame;
    let token_file = read_token_from_file(token_path)?;
    if token_file.vault_envelope_id != envelope {
        return Err(anyhow!(
            "token envelope id mismatch (token={}, requested={})",
            token_file.vault_envelope_id,
            envelope
        ));
    }
    let ruleset_hash = KernelConfig::ruleset_hash_from_id(ruleset_id);
    if token_file.ruleset_hash != hex::encode(ruleset_hash) {
        return Err(anyhow!(
            "token ruleset hash mismatch (token={}, expected={})",
            token_file.ruleset_hash,
            hex::encode(ruleset_hash)
        ));
    }
    let mut token = token_file.into_token()?;
    // A bad recipient spends nothing: resolve it before the kernel opens.
    let recipient = recipient.resolve()?;

    // The output paths, and the stale-sidecar rule, BEFORE the burn: an old
    // sidecar is moved aside (restored on any failure below, so a re-run
    // with a spent or wrong token never destroys an earlier disclosure's
    // salts), and the sidecar path is proven writable before anything is
    // spent. The sidecar's one time value is read here too, so no fallible
    // step sits between the decrypt and the fail-closed release.
    let sanitized = crate::vault::sanitize_envelope_id(envelope)?;
    let output_dir_path = std::path::Path::new(output_dir);
    std::fs::create_dir_all(output_dir_path)?;
    let output_path = output_dir_path.join(format!("{}.raw", sanitized));
    let stale = prepare_unseal_output(&output_path)?;
    let created_bucket = crate::handoff::handoff_bucket_now()?;

    // Read-write, with the signing key: redeeming the token burns its nonce
    // durably AND appends a device-signed redemption receipt to the chain.
    let cfg = kernel_config(db_path, ruleset_id, device_key_seed);
    let mut kernel = Kernel::open(&cfg)?;
    let crypto_mode = kernel
        .break_glass_policy_checked()?
        .map(|policy| policy.vault.crypto_mode)
        .unwrap_or_default();
    let vault = Vault::new(VaultConfig {
        local_path: vault_path.into(),
        crypto_mode,
        key_material: crate::VaultKeyMaterial::from_env(),
    })?;
    // The vault stores no frame size, so a mistyped one would otherwise show
    // only after the release: the token spent, and no PNG. The number of
    // plaintext bytes an envelope holds is read with no token and nothing
    // decrypted, so the declared size is held to it here, with nothing spent.
    #[cfg(feature = "c2pa-media")]
    if let (Some(f), Some(len)) = (frame, frame_len) {
        let sealed = vault
            .sealed_plaintext_len(envelope, ruleset_hash)
            .map_err(|e| {
                anyhow!(
                    "--c2pa-png: the envelope could not be read to check the frame size ({e}); \
                     nothing was recorded and the token is not spent"
                )
            })?;
        if sealed != len {
            return Err(anyhow!(
                "--c2pa-png: the envelope holds {sealed} bytes, not the {len} of a {}x{} RGB24 \
                 frame; nothing was recorded and the token is not spent",
                f.width,
                f.height
            ));
        }
    }
    let verifying_key = kernel.device_verifying_key();
    let granted_entry_hash = token.receipt_entry_hash();
    // Burn-first (durable anti-replay): the token file just re-parsed as
    // unconsumed, so this is THE gate that stops a granted token from
    // authorizing repeated unseals across separate CLI runs within its
    // validity bucket. Record the nonce — and the signed redemption row that
    // a deleted nonce row cannot undo — before any cleartext exists.
    let redemption_entry_hash = kernel.redeem_token_durably(&token)?;
    let clear = zeroize::Zeroizing::new(vault.unseal(
        envelope,
        &mut token,
        ruleset_hash,
        &verifying_key,
        |hash| kernel.break_glass_receipt_outcome(envelope, ruleset_hash, hash),
    )?);

    // The device-signed unseal record, then the handoff sidecar, then the
    // cleartext (0600, symlink-safe) — fail-closed, zeroized on every path.
    let out = crate::handoff::release_unsealed(
        &mut kernel,
        clear,
        &crate::handoff::UnsealRelease {
            raw_path: &output_path,
            redemption_entry_hash,
            granted_entry_hash,
            recipient: recipient.as_ref(),
            created_bucket,
            tool_version: env!("CARGO_PKG_VERSION"),
        },
        &mut crate::handoff::FsReleaseIo,
    )?;
    stale.discard();
    print!("{}", unseal_success_lines(&out));
    #[cfg(feature = "c2pa-media")]
    if let (Some(frame), Some(frame_len)) = (frame, frame_len) {
        return Ok(Some(FrameJob {
            out,
            png_path: output_dir_path.join(format!("{}.png", sanitized)),
            frame,
            frame_len,
            device_key_seed,
            ruleset_id,
            ruleset_hash,
        }));
    }
    Ok(None)
}

/// `--c2pa-png`, after a release: read back the cleartext the release wrote,
/// hold it to the SHA-256 the release recorded and to the declared size,
/// render it with a frame manifest whose binding names the `Unsealed` row
/// by its entry hash, and write the PNG (0600, atomic). Returns the line to
/// print. The bytes come from the authorized release's own output; no new
/// path to raw frames exists.
#[cfg(feature = "c2pa-media")]
fn write_frame_png(
    out: &crate::handoff::UnsealOutput,
    png_path: &std::path::Path,
    frame: FramePng,
    frame_len: usize,
    device_key_seed: &str,
    ruleset_id: &str,
    ruleset_hash: [u8; 32],
) -> Result<String> {
    use sha2::{Digest, Sha256};
    if out.bytes != frame_len as u64 {
        return Err(anyhow!(
            "the envelope holds {} bytes, not the {} of a {}x{} RGB24 frame",
            out.bytes,
            frame_len,
            frame.width,
            frame.height
        ));
    }
    let pixels = zeroize::Zeroizing::new(std::fs::read(&out.raw_path)?);
    if <[u8; 32]>::from(Sha256::digest(&pixels[..])) != out.file_sha256 {
        return Err(anyhow!(
            "{} no longer matches the SHA-256 the release recorded",
            out.raw_path.display()
        ));
    }
    let credentials = crate::c2pa_export::credentials_from_seed(device_key_seed)?;
    let png = crate::c2pa_media::render_disclosed_frame(
        &pixels,
        frame.width,
        frame.height,
        &credentials,
        &crate::c2pa_media::FrameInputs {
            unsealed_entry_hash: out.unsealed_entry_hash,
            plaintext_commitment: out.plaintext_commitment,
            ruleset_id: ruleset_id.to_string(),
            ruleset_hash,
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
        },
    )?;
    crate::break_glass::backend::write_restricted(png_path, &png)?;
    Ok(format!(
        "  c2pa frame:       {} ({}x{}, mode 0600; its device-signed C2PA manifest names the \
         unseal record above by hash; c2pa_profile check --png holds the file to the profile \
         and does not read the ledger)\n",
        png_path.display(),
        frame.width,
        frame.height
    ))
}

/// The unseal output's stale-sidecar rule and write probe, run before the
/// burn (CLI and console share it): move an earlier sidecar at
/// `<raw>.securacv-handoff.json` aside, then prove a sidecar can be created
/// there. Either failure refuses with nothing recorded; the returned guard
/// restores the earlier sidecar unless the caller discards it on success.
pub(crate) fn prepare_unseal_output(raw_path: &std::path::Path) -> Result<UnsealStale> {
    let sidecar = crate::handoff::sidecar_path_for(raw_path);
    let stale = crate::handoff::set_aside_stale_sidecar(raw_path).map_err(|e| {
        anyhow!(
            "refusing to unseal: a stale handoff sidecar at {} could not be moved aside ({}); \
             nothing was recorded and the token is not spent",
            sidecar.display(),
            e
        )
    })?;
    crate::handoff::probe_sidecar_path(raw_path).map_err(|e| {
        anyhow!(
            "refusing to unseal: a handoff sidecar cannot be created at {} ({}); nothing was \
             recorded and the token is not spent",
            sidecar.display(),
            e
        )
    })?;
    // A frame PNG from an earlier `--c2pa-png` unseal names that earlier
    // `Unsealed` row: it goes aside with the sidecar, comes back if this
    // unseal fails before its release, and is deleted once a new release
    // succeeds, whether or not this run renders a PNG of its own. Every
    // build does this, so a build without c2pa-media cannot leave one
    // beside a newer disclosure either.
    let png = raw_path.with_extension("png");
    let frame_png = crate::handoff::set_aside_stale_path(&png).map_err(|e| {
        anyhow!(
            "refusing to unseal: a frame PNG from an earlier unseal at {} could not be moved \
             aside ({}); nothing was recorded and the token is not spent",
            png.display(),
            e
        )
    })?;
    Ok(UnsealStale {
        sidecar: stale,
        frame_png,
    })
}

/// What an earlier unseal left at this output path, moved aside: its
/// handoff sidecar and its frame PNG. Dropping the guard restores both;
/// [`UnsealStale::discard`] deletes both once the new release succeeds.
#[must_use = "dropping the guard restores the earlier outputs; call discard() on success"]
#[derive(Debug)]
pub(crate) struct UnsealStale {
    sidecar: crate::handoff::StaleSidecar,
    frame_png: crate::handoff::StaleSidecar,
}

impl UnsealStale {
    /// The new disclosure replaced the old one: delete what was moved aside.
    pub(crate) fn discard(self) {
        self.sidecar.discard();
        self.frame_png.discard();
    }
}

/// The lines `break_glass unseal` prints on success (the first is pinned by
/// canary-local; keep it verbatim).
pub(crate) fn unseal_success_lines(out: &crate::handoff::UnsealOutput) -> String {
    format!(
        "Unsealed envelope written to {raw}\n  sha256:          {sha} ({n} bytes)\n  unseal \
         record:   {u}… appended to the receipt chain (device-signed; pairs this file to its \
         grant)\n  handoff sidecar: {side} (mode 0600; hand it over with the file)\n  \
         recipient:       {recipient}\n",
        raw = out.raw_path.display(),
        sha = hex::encode(out.file_sha256),
        n = out.bytes,
        u = &hex::encode(out.unsealed_entry_hash)[..16],
        side = out.sidecar_path.display(),
        recipient = if out.recipient_named {
            "committed in the signed unseal record; named only in the handoff sidecar"
        } else {
            "none named"
        }
    )
}

/// Where the verifying key an audit ran under came from. A key read out of
/// the database being audited proves internal consistency only — a host-level
/// actor who re-keys the database and re-signs a ledger passes every check
/// under the key they wrote — so every verdict printed under it carries the
/// same label `log_verify` uses: `self-consistent; identity unverified`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyingKeySource {
    /// Supplied out of band (`--public-key` / `--public-key-file`).
    Pinned,
    /// Read from `device_metadata` inside the audited database.
    Database,
}

impl VerifyingKeySource {
    fn describe(self, genesis: &VerifyingKey, lineage_len: usize) -> String {
        let fp = short_fp(&genesis.to_bytes());
        let lineage = if lineage_len > 1 {
            format!(", {} keys in the rotation lineage", lineage_len)
        } else {
            String::new()
        };
        match self {
            Self::Pinned => format!(
                "Verifying key: pinned out of band ({fp}{lineage}) — verdicts below are verified."
            ),
            Self::Database => format!(
                "Verifying key: read from the audited database ({fp}{lineage}) — verdicts below are \
                 self-consistent; identity unverified. Pass --public-key-file <device.pub> for a \
                 pinned check."
            ),
        }
    }

    fn verdict_suffix(self) -> &'static str {
        match self {
            Self::Pinned => "",
            Self::Database => " — self-consistent; identity unverified",
        }
    }
}

fn load_verifying_key_with_source(
    conn: &rusqlite::Connection,
    public_key_hex: Option<&str>,
    public_key_file: Option<&str>,
) -> Result<(VerifyingKey, VerifyingKeySource)> {
    if let Some(hex) = public_key_hex {
        return Ok((verifying_key_from_hex(hex)?, VerifyingKeySource::Pinned));
    }
    if let Some(path) = public_key_file {
        let key_hex = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("failed to read public key file {}: {}", path, e))?;
        return Ok((
            verifying_key_from_hex(key_hex.trim())?,
            VerifyingKeySource::Pinned,
        ));
    }
    let key = device_public_key_from_db(conn).map_err(|e| {
        anyhow!(
            "{} (provide --public-key or --public-key-file if the database has no key)",
            e
        )
    })?;
    Ok((key, VerifyingKeySource::Database))
}

fn load_break_glass_policy(
    conn: &rusqlite::Connection,
) -> Result<Option<crate::break_glass::QuorumPolicy>> {
    let mut stmt = conn.prepare("SELECT policy_json FROM break_glass_policy WHERE id = 1")?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        let policy_json: String = row.get(0)?;
        let policy: crate::break_glass::QuorumPolicy = serde_json::from_str(&policy_json)?;
        policy.validate()?;
        Ok(Some(policy))
    } else {
        Ok(None)
    }
}

fn verifying_key_from_hex(hex_str: &str) -> Result<VerifyingKey> {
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

fn parse_trustee_entry(entry: &str) -> Result<crate::break_glass::TrusteeEntry> {
    let (id, hex_key) = entry
        .split_once(':')
        .ok_or_else(|| anyhow!("invalid trustee entry {} (expected id:hex)", entry))?;
    let bytes = hex::decode(hex_key.trim()).map_err(|e| anyhow!("invalid trustee key: {}", e))?;
    if bytes.len() != 32 {
        return Err(anyhow!(
            "invalid trustee key length: expected 32 bytes, got {}",
            bytes.len()
        ));
    }
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&bytes);
    Ok(crate::break_glass::TrusteeEntry {
        id: TrusteeId::new(id),
        public_key,
    })
}

fn kernel_config(db_path: &str, ruleset_id: &str, device_key_seed: &str) -> KernelConfig {
    let ruleset_hash = KernelConfig::ruleset_hash_from_id(ruleset_id);
    KernelConfig {
        db_path: db_path.to_string(),
        ruleset_id: ruleset_id.to_string(),
        ruleset_hash,
        kernel_version: env!("CARGO_PKG_VERSION").to_string(),
        retention: std::time::Duration::from_secs(60 * 60 * 24 * 7),
        device_key_seed: device_key_seed.to_string(),
        zone_policy: ZonePolicy::default(),
    }
}

fn parse_hex32(s: &str) -> Result<[u8; 32]> {
    let b = hex::decode(s).map_err(|e| anyhow!("invalid hex: {}", e))?;
    if b.len() != 32 {
        return Err(anyhow!("expected 32 bytes, got {}", b.len()));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&b);
    Ok(out)
}

fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn hex_vec(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn hex_vec64(b: &[u8; 64]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn blob32_vec(bytes: Vec<u8>, context: &str) -> Result<[u8; 32]> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use hex::encode as hex_encode;
    use std::time::Duration;

    #[test]
    fn granted_lines_do_not_include_token_nonce() {
        let receipt = crate::BreakGlassReceipt {
            vault_envelope_id: "env".to_string(),
            request_hash: [2u8; 32],
            ruleset_hash: [3u8; 32],
            time_bucket: TimeBucket {
                start_epoch_s: 1234,
                size_s: 600,
            },
            trustees_used: vec![TrusteeId::new("trustee")],
            approvals_commitment: approvals_commitment(&[]),
            policy_commitment: [0u8; 32],
            outcome: BreakGlassOutcome::Granted,
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        };
        let token = BreakGlassToken::test_token_with(
            [1u8; 32],
            TimeBucket {
                start_epoch_s: 1234,
                size_s: 600,
            },
            "env",
            [3u8; 32],
        );
        let token_nonce = token.token_nonce();
        let expires_bucket = token.expires_bucket();
        assert_eq!(expires_bucket.start_epoch_s, 1234);
        assert_eq!(expires_bucket.size_s, 600);

        let output = granted_lines(&receipt, &token).join("\n");
        assert!(!output.contains("Token nonce"));
        assert!(!output.contains(&hex32(&token_nonce)));
    }

    #[test]
    fn test_token_matches_expected_fields() {
        let token = BreakGlassToken::test_token_with(
            [9u8; 32],
            TimeBucket {
                start_epoch_s: 1234,
                size_s: 600,
            },
            "env",
            [3u8; 32],
        );

        assert_eq!(token.vault_envelope_id(), "env");
        assert_eq!(token.ruleset_hash(), [3u8; 32]);
        assert_eq!(token.token_nonce(), [9u8; 32]);
        assert_eq!(token.expires_bucket().start_epoch_s, 1234);
    }

    #[test]
    fn authorize_rejects_unknown_trustee_from_db_policy() -> Result<()> {
        let temp_dir =
            std::env::temp_dir().join(format!("secura_break_glass_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir)?;
        let db_path = temp_dir.join("witness.db");

        let ruleset_id = "ruleset:test";
        let ruleset_hash = KernelConfig::ruleset_hash_from_id(ruleset_id);
        let cfg = KernelConfig {
            db_path: db_path.to_string_lossy().to_string(),
            ruleset_id: ruleset_id.to_string(),
            ruleset_hash,
            kernel_version: "test".to_string(),
            retention: Duration::from_secs(60),
            device_key_seed: "devkey:test:a1b2c3d4e5f6a7b8c9d0".to_string(),
            zone_policy: ZonePolicy::default(),
        };
        let mut kernel = Kernel::open(&cfg)?;

        let alice_key = SigningKey::from_bytes(&[1u8; 32]);
        let policy = crate::break_glass::QuorumPolicy::new(
            1,
            vec![crate::break_glass::TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: alice_key.verifying_key().to_bytes(),
            }],
        )?;
        kernel.set_break_glass_policy(&policy)?;

        let bucket = TimeBucket::now_10min()?;
        let request = UnlockRequest::new("vault:1", ruleset_hash, "audit", bucket)?;
        let bob_key = SigningKey::from_bytes(&[2u8; 32]);
        let approval = Approval::signed(TrusteeId::new("bob"), request.request_hash(), &bob_key);
        let approval_path = temp_dir.join("bob.approval");
        std::fs::write(&approval_path, serde_json::to_string(&approval)?)?;

        let approval_arg = approval_path.to_string_lossy();
        let args = AuthorizeArgs {
            source: AuthorizeRequestSource::Fields {
                envelope: "vault:1".to_string(),
                purpose: "audit".to_string(),
                requested_by: None,
                reason: None,
                case_ref: None,
                requester_key: None,
                emergency: false,
            },
            approvals_arg: approval_arg.as_ref(),
            db_path: cfg.db_path.as_str(),
            ruleset_id,
            device_key_seed: cfg.device_key_seed.as_str(),
            output_token: None,
            bucket,
        };
        let result = cmd_authorize_with_bucket(args);
        let err = result.expect_err("authorization should be denied");
        assert!(err.to_string().contains("unrecognized trustee approvals"));
        Ok(())
    }

    #[test]
    fn policy_persists_and_authorize_uses_stored_policy() -> Result<()> {
        let temp_dir = std::env::temp_dir().join(format!(
            "secura_break_glass_policy_{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&temp_dir)?;
        let db_path = temp_dir.join("witness.db");

        let ruleset_id = "ruleset:test";
        let device_key_seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";
        let trustee_key = SigningKey::from_bytes(&[7u8; 32]);
        let trustee_entry = format!(
            "alice:{}",
            hex_encode(trustee_key.verifying_key().to_bytes())
        );

        cmd_policy_set(
            1,
            std::slice::from_ref(&trustee_entry),
            None,
            None,
            &db_path.to_string_lossy(),
            ruleset_id,
            device_key_seed,
        )?;

        let cfg = kernel_config(&db_path.to_string_lossy(), ruleset_id, device_key_seed);
        let kernel = Kernel::open(&cfg)?;
        let policy = kernel
            .break_glass_policy()
            .expect("policy should be loaded from db");
        assert_eq!(policy.n, 1);
        assert_eq!(policy.m, 1);
        assert_eq!(policy.trustees[0].id.0, "alice");

        let bucket = TimeBucket {
            start_epoch_s: 1234,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:1", cfg.ruleset_hash, "audit", bucket)?;
        let approval = Approval::signed(
            TrusteeId::new("alice"),
            request.request_hash(),
            &trustee_key,
        );
        let approval_path = temp_dir.join("alice.approval");
        std::fs::write(&approval_path, serde_json::to_string(&approval)?)?;

        let approval_arg = approval_path.to_string_lossy();
        let args = AuthorizeArgs {
            source: AuthorizeRequestSource::Fields {
                envelope: "vault:1".to_string(),
                purpose: "audit".to_string(),
                requested_by: None,
                reason: None,
                case_ref: None,
                requester_key: None,
                emergency: false,
            },
            approvals_arg: approval_arg.as_ref(),
            db_path: cfg.db_path.as_str(),
            ruleset_id,
            device_key_seed,
            output_token: None,
            bucket,
        };
        cmd_authorize_with_bucket(args)?;
        Ok(())
    }

    fn trustee_entry(id: &str, seed: u8) -> String {
        let key = SigningKey::from_bytes(&[seed; 32]);
        format!("{}:{}", id, hex_encode(key.verifying_key().to_bytes()))
    }

    #[test]
    fn doctor_healthy_for_configured_policy() -> Result<()> {
        let temp_dir =
            std::env::temp_dir().join(format!("secura_doctor_ok_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir)?;
        let db_path = temp_dir.join("witness.db");
        let vault_path = temp_dir.join("vault");
        std::fs::create_dir_all(&vault_path)?;

        let entries = vec![
            trustee_entry("alice", 7),
            trustee_entry("bob", 8),
            trustee_entry("carol", 9),
        ];
        cmd_policy_set(
            2,
            &entries,
            None,
            None,
            &db_path.to_string_lossy(),
            "ruleset:test",
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        )?;

        // Policy present + device key pinned by `policy set`. master.key is absent
        // (created on first seal), which doctor treats as a warning, not a problem,
        // so the overall result is healthy (Ok).
        cmd_doctor(
            &db_path.to_string_lossy(),
            &vault_path.to_string_lossy(),
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        )?;
        Ok(())
    }

    #[test]
    fn doctor_fails_without_policy() {
        let temp_dir =
            std::env::temp_dir().join(format!("secura_doctor_nopolicy_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        // DB does not exist -> "no kernel database" is a hard problem -> non-zero exit.
        let db_path = temp_dir.join("witness.db");
        let vault_path = temp_dir.join("vault");
        let result = cmd_doctor(
            &db_path.to_string_lossy(),
            &vault_path.to_string_lossy(),
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        );
        assert!(
            result.is_err(),
            "doctor must fail (non-zero) when no policy is configured"
        );
    }

    #[test]
    fn doctor_flags_wrong_size_master_key() -> Result<()> {
        let temp_dir =
            std::env::temp_dir().join(format!("secura_doctor_badkey_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir)?;
        let db_path = temp_dir.join("witness.db");
        let vault_path = temp_dir.join("vault");
        std::fs::create_dir_all(&vault_path)?;

        let entry = trustee_entry("solo", 3);
        cmd_policy_set(
            1,
            std::slice::from_ref(&entry),
            None,
            None,
            &db_path.to_string_lossy(),
            "ruleset:test",
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        )?;

        // A truncated master.key is a hard problem even though the policy is valid.
        std::fs::write(vault_path.join("master.key"), [0u8; 10])?;
        let result = cmd_doctor(
            &db_path.to_string_lossy(),
            &vault_path.to_string_lossy(),
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        );
        assert!(
            result.is_err(),
            "doctor must fail on a wrong-size master.key"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn doctor_flags_group_readable_master_key() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir =
            std::env::temp_dir().join(format!("secura_doctor_perms_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir)?;
        let db_path = temp_dir.join("witness.db");
        let vault_path = temp_dir.join("vault");
        std::fs::create_dir_all(&vault_path)?;

        let entry = trustee_entry("solo", 5);
        cmd_policy_set(
            1,
            std::slice::from_ref(&entry),
            None,
            None,
            &db_path.to_string_lossy(),
            "ruleset:test",
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        )?;

        // Correctly-sized master key, but group/world-readable (0644) — a hard
        // problem, because it lets a local user decrypt the vault without quorum.
        let master = vault_path.join("master.key");
        std::fs::write(&master, [7u8; 32])?;
        std::fs::set_permissions(&master, std::fs::Permissions::from_mode(0o644))?;
        let result = cmd_doctor(
            &db_path.to_string_lossy(),
            &vault_path.to_string_lossy(),
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        );
        assert!(
            result.is_err(),
            "a group/world-readable master.key must be a hard failure"
        );
        Ok(())
    }

    #[test]
    fn doctor_fails_with_wrong_device_seed() -> Result<()> {
        let temp_dir =
            std::env::temp_dir().join(format!("secura_doctor_wrongseed_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp_dir)?;
        let db_path = temp_dir.join("witness.db");
        let vault_path = temp_dir.join("vault");
        std::fs::create_dir_all(&vault_path)?;

        let entry = trustee_entry("solo", 6);
        cmd_policy_set(
            1,
            std::slice::from_ref(&entry),
            None,
            None,
            &db_path.to_string_lossy(),
            "ruleset:test",
            "devkey:test:a1b2c3d4e5f6a7b8c9d0",
        )?;

        // A different device seed can't open the (seed-keyed) DB, so doctor fails
        // rather than falsely reporting healthy with the wrong identity.
        let result = cmd_doctor(
            &db_path.to_string_lossy(),
            &vault_path.to_string_lossy(),
            "devkey:test:ffffffffffffffffffff",
        );
        assert!(
            result.is_err(),
            "doctor must fail when the supplied device seed doesn't match the vault"
        );
        Ok(())
    }

    #[test]
    fn drill_completes_end_to_end() -> Result<()> {
        // A 2-of-3 rehearsal runs the whole request→approve→authorize→seal→unseal
        // path in a throwaway sandbox and must succeed on a healthy build.
        cmd_drill(2, 3)?;
        Ok(())
    }

    #[test]
    fn drill_with_single_trustee_quorum() -> Result<()> {
        // 1-of-1 is the smallest valid quorum and must also round-trip.
        cmd_drill(1, 1)?;
        Ok(())
    }

    /// Ten-minute windows for the rehearsal wrapper's tests.
    fn window(n: u64) -> TimeBucket {
        TimeBucket {
            start_epoch_s: n * 600,
            size_s: 600,
        }
    }

    #[test]
    fn a_rehearsal_that_passes_runs_once() -> Result<()> {
        let mut windows = 0u32;
        let mut runs = 0u32;
        let mut notes = 0u32;
        let out = rehearse_within_one_window(
            || {
                windows += 1;
                Ok(window(1))
            },
            || {
                runs += 1;
                Ok("passed")
            },
            |_| notes += 1,
        )?;
        assert_eq!(out, "passed");
        // The window is read once, before: a pass needs no second reading.
        assert_eq!((windows, runs, notes), (1, 1, 0));
        Ok(())
    }

    #[test]
    fn a_rehearsal_that_fails_inside_one_window_is_not_run_again() {
        let mut runs = 0u32;
        let mut notes = 0u32;
        let err = rehearse_within_one_window(
            || Ok(window(1)),
            || -> Result<()> {
                runs += 1;
                Err(anyhow!("the vault refused the envelope"))
            },
            |_| notes += 1,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "the vault refused the envelope");
        assert_eq!((runs, notes), (1, 0));
    }

    #[test]
    fn a_rehearsal_that_fails_across_a_ten_minute_mark_runs_once_more() -> Result<()> {
        let mut readings = [window(1), window(2)].into_iter();
        let mut runs = 0u32;
        let mut noted = Vec::new();
        let out = rehearse_within_one_window(
            || {
                Ok(readings
                    .next()
                    .expect("two readings: before, and after the failure"))
            },
            || {
                runs += 1;
                if runs == 1 {
                    Err(anyhow!("break-glass token expired"))
                } else {
                    Ok("passed")
                }
            },
            |first| noted.push(first.to_string()),
        )?;
        assert_eq!(out, "passed");
        assert_eq!(runs, 2);
        // The first error is handed to the note, so the transcript keeps it.
        assert_eq!(noted, ["break-glass token expired"]);
        Ok(())
    }

    #[test]
    fn a_second_failure_stands_and_there_is_no_third_rehearsal() {
        let mut readings = [window(1), window(2), window(3)].into_iter();
        let mut runs = 0u32;
        let mut notes = 0u32;
        let err = rehearse_within_one_window(
            || Ok(readings.next().expect("a reading")),
            || -> Result<()> {
                runs += 1;
                Err(anyhow!("failure {runs}"))
            },
            |_| notes += 1,
        )
        .unwrap_err();
        // The second rehearsal's own error, not the first's: what is wrong
        // now is what the operator needs.
        assert_eq!(err.to_string(), "failure 2");
        assert_eq!((runs, notes), (2, 1));
        // Only two readings were taken: the third would have licensed a third run.
        assert_eq!(readings.next(), Some(window(3)));
    }

    #[test]
    fn a_clock_that_cannot_be_read_after_a_failure_leaves_the_failure_standing() {
        let mut readings = 0u32;
        let mut runs = 0u32;
        let err = rehearse_within_one_window(
            || {
                readings += 1;
                if readings == 1 {
                    Ok(window(1))
                } else {
                    Err(anyhow!("clock before the epoch"))
                }
            },
            || -> Result<()> {
                runs += 1;
                Err(anyhow!("the rehearsal's own failure"))
            },
            |_| panic!("no note without a window that moved"),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "the rehearsal's own failure");
        assert_eq!(runs, 1);
    }

    /// The drill itself across a ten-minute mark: the first rehearsal is
    /// refused the way an expired token refuses it, the window has moved,
    /// and the real rehearsal then runs and passes.
    #[test]
    fn the_drill_rehearses_again_across_a_ten_minute_mark() -> Result<()> {
        let mut readings = [window(1), window(2)].into_iter();
        let mut rehearsals = Vec::new();
        cmd_drill_with(
            2,
            3,
            || Ok(readings.next().expect("two readings")),
            |threshold, trustees| {
                rehearsals.push((threshold, trustees));
                if rehearsals.len() == 1 {
                    Err(anyhow!("break-glass token expired"))
                } else {
                    drill_rehearsal(threshold, trustees)
                }
            },
        )?;
        assert_eq!(rehearsals, [(2, 3), (2, 3)]);
        Ok(())
    }

    /// And inside one window a failed rehearsal is the drill's result.
    #[test]
    fn the_drill_reports_a_failure_inside_one_window() {
        let mut rehearsals = 0u32;
        let err = cmd_drill_with(
            2,
            3,
            || Ok(window(1)),
            |_, _| {
                rehearsals += 1;
                Err(anyhow!("the vault refused the envelope"))
            },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "the vault refused the envelope");
        assert_eq!(rehearsals, 1);
    }

    #[test]
    fn drill_rejects_impossible_quorum() {
        assert!(cmd_drill(0, 3).is_err(), "threshold 0 is invalid");
        assert!(
            cmd_drill(4, 3).is_err(),
            "threshold greater than trustee count is invalid"
        );
    }

    fn pub_hex(seed: u8) -> String {
        hex_encode(
            SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .to_bytes(),
        )
    }

    const TEST_SEED: &str = "devkey:test:a1b2c3d4e5f6a7b8c9d0";

    fn policy_of(db: &str) -> Option<(u8, u8)> {
        let cfg = kernel_config(db, "ruleset:test", TEST_SEED);
        let kernel = Kernel::open(&cfg).unwrap();
        kernel.break_glass_policy().map(|p| (p.n, p.m))
    }

    #[test]
    fn init_and_enroll_commit_policy_when_roster_is_complete() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_init_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();

        cmd_init(2, 3, &db, "ruleset:test", TEST_SEED, None)?;
        // init is idempotent — a second call reports state, doesn't error/clobber.
        cmd_init(2, 3, &db, "ruleset:test", TEST_SEED, None)?;
        // draft only: no committed policy yet (validate would reject a partial roster).
        assert_eq!(policy_of(&db), None);

        cmd_trustee_enroll(
            "alice",
            false,
            None,
            Some(&pub_hex(1)),
            &db,
            "ruleset:test",
            TEST_SEED,
            None,
        )?;
        assert_eq!(policy_of(&db), None, "one trustee is below the target of 3");

        cmd_trustee_enroll(
            "bob",
            false,
            None,
            Some(&pub_hex(2)),
            &db,
            "ruleset:test",
            TEST_SEED,
            None,
        )?;
        // Committing at the threshold would make every later enrollment a
        // silent mutation of a LIVE policy — the roster-rewrite path the
        // quorum gate exists to close. So no policy yet:
        assert_eq!(
            policy_of(&db),
            None,
            "policy must not go live before the roster is complete"
        );

        cmd_trustee_enroll(
            "carol",
            false,
            None,
            Some(&pub_hex(3)),
            &db,
            "ruleset:test",
            TEST_SEED,
            None,
        )?;
        assert_eq!(
            policy_of(&db),
            Some((2, 3)),
            "policy goes live once all target trustees are enrolled"
        );
        Ok(())
    }

    #[test]
    fn enroll_rejects_duplicates_and_bad_input() -> Result<()> {
        let temp =
            std::env::temp_dir().join(format!("secura_enroll_dup_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();
        cmd_init(2, 3, &db, "ruleset:test", TEST_SEED, None)?;
        cmd_trustee_enroll(
            "alice",
            false,
            None,
            Some(&pub_hex(1)),
            &db,
            "ruleset:test",
            TEST_SEED,
            None,
        )?;

        let enroll = |id: &str, generate: bool, output: Option<&str>, pk: Option<&str>| {
            cmd_trustee_enroll(
                id,
                generate,
                output,
                pk,
                &db,
                "ruleset:test",
                TEST_SEED,
                None,
            )
        };
        assert!(
            enroll("alice", false, None, Some(&pub_hex(9))).is_err(),
            "duplicate id"
        );
        assert!(
            enroll("alice2", false, None, Some(&pub_hex(1))).is_err(),
            "duplicate key"
        );
        assert!(
            enroll("bob", false, None, None).is_err(),
            "no key and no --generate"
        );
        assert!(
            enroll("bob", true, None, None).is_err(),
            "--generate without --output"
        );
        assert!(
            enroll("bob", false, None, Some("nothex")).is_err(),
            "bad hex"
        );
        Ok(())
    }

    #[test]
    fn enroll_before_init_fails() {
        let temp = std::env::temp_dir().join(format!("secura_noinit_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp).unwrap();
        let db = temp.join("witness.db").to_string_lossy().to_string();
        let r = cmd_trustee_enroll(
            "alice",
            false,
            None,
            Some(&pub_hex(1)),
            &db,
            "ruleset:test",
            TEST_SEED,
            None,
        );
        assert!(r.is_err(), "enroll must fail before init");
    }

    #[test]
    fn init_rejects_impossible_quorum() {
        let temp = std::env::temp_dir().join(format!("secura_initbad_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp).unwrap();
        let db = temp.join("witness.db").to_string_lossy().to_string();
        assert!(cmd_init(0, 3, &db, "ruleset:test", TEST_SEED, None).is_err());
        assert!(cmd_init(4, 3, &db, "ruleset:test", TEST_SEED, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn enroll_generate_writes_0600_signing_key() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = std::env::temp_dir().join(format!("secura_gen_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();
        let keyfile = temp.join("dave.key").to_string_lossy().to_string();
        cmd_init(1, 1, &db, "ruleset:test", TEST_SEED, None)?;
        cmd_trustee_enroll(
            "dave",
            true,
            Some(&keyfile),
            None,
            &db,
            "ruleset:test",
            TEST_SEED,
            None,
        )?;

        let mode = std::fs::metadata(&keyfile)?.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "a minted signing key must be written mode 0600"
        );
        let hex = std::fs::read_to_string(&keyfile)?;
        assert_eq!(
            hex::decode(hex.trim()).unwrap().len(),
            32,
            "key file holds 32-byte hex"
        );
        assert_eq!(
            policy_of(&db),
            Some((1, 1)),
            "1-of-1 commits on the single enrollment"
        );
        Ok(())
    }

    // ─── WYSIWYS: approve from a request-context file ─────────────────────

    #[test]
    fn utc_string_formats_known_instants() {
        assert_eq!(utc_string(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_string(86_400), "1970-01-02 00:00:00 UTC");
        assert_eq!(utc_string(1_000_000_000), "2001-09-09 01:46:40 UTC");
    }

    #[test]
    fn approve_from_request_file_recomputes_hash_and_signs() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_wysiwys_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let req_path = temp.join("unlock.request").to_string_lossy().to_string();
        let key_path = temp.join("alice.key").to_string_lossy().to_string();
        let out_path = temp.join("alice.approval").to_string_lossy().to_string();

        cmd_request(
            "vault:wysiwys",
            "incident response",
            crate::break_glass::OperatorContext::new(
                "Alice Operator",
                "incident-review",
                Some("case-778"),
                None,
            )?,
            "ruleset:test",
            Some(&req_path),
            &RequestPolicy::none(),
        )?;

        let alice = SigningKey::from_bytes(&[41u8; 32]);
        std::fs::write(&key_path, format!("{}\n", hex_vec(&alice.to_bytes())))?;

        // The trustee tool recomputes the hash from the file's FIELDS and
        // signs that — producing a valid, domain-separated approval.
        cmd_approve(Some(&req_path), None, "alice", &key_path, None, &out_path)?;
        let approval: Approval = serde_json::from_str(&std::fs::read_to_string(&out_path)?)?;
        let file: UnlockRequestFile = serde_json::from_str(&std::fs::read_to_string(&req_path)?)?;
        let expected = parse_hex32(&file.request_hash)?;
        assert_eq!(approval.request_hash, expected);
        assert!(crate::verify_approval(
            &alice.verifying_key().to_bytes(),
            &expected,
            &approval.signature
        ));
        Ok(())
    }

    #[test]
    fn approve_refuses_request_file_whose_fields_do_not_match_its_hash() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_wysiwys_t_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let req_path = temp.join("unlock.request").to_string_lossy().to_string();
        let key_path = temp.join("alice.key").to_string_lossy().to_string();
        let out_path = temp.join("alice.approval").to_string_lossy().to_string();

        cmd_request(
            "vault:tamper",
            "routine export",
            crate::break_glass::OperatorContext::new(
                "Bob Operator",
                "maintenance-audit",
                None,
                None,
            )?,
            "ruleset:test",
            Some(&req_path),
            &RequestPolicy::none(),
        )?;
        let alice = SigningKey::from_bytes(&[42u8; 32]);
        std::fs::write(&key_path, format!("{}\n", hex_vec(&alice.to_bytes())))?;

        // A compromised relay swaps the displayed purpose but keeps the hash
        // (the Bybit shape): the trustee tool recomputes, detects the
        // mismatch, and refuses to sign.
        let mut file: UnlockRequestFile =
            serde_json::from_str(&std::fs::read_to_string(&req_path)?)?;
        file.purpose = "totally routine, nothing to see".to_string();
        std::fs::write(&req_path, serde_json::to_string_pretty(&file)?)?;

        let result = cmd_approve(Some(&req_path), None, "alice", &key_path, None, &out_path);
        assert!(
            result.is_err(),
            "a request file whose fields do not hash to its claimed request hash must be refused"
        );
        assert!(
            !std::path::Path::new(&out_path).exists(),
            "no approval may be written for a tampered request"
        );

        // The §3.6 fields are equally hash-bound: swapping the requester name
        // in a v2 file must be refused the same way.
        let fresh = cmd_request(
            "vault:tamper2",
            "routine export",
            crate::break_glass::OperatorContext::new(
                "Bob Operator",
                "maintenance-audit",
                None,
                None,
            )?,
            "ruleset:test",
            Some(&req_path),
            &RequestPolicy::none(),
        );
        fresh?;
        let mut file: UnlockRequestFile =
            serde_json::from_str(&std::fs::read_to_string(&req_path)?)?;
        file.requested_by = Some("Definitely Bob".to_string());
        std::fs::write(&req_path, serde_json::to_string_pretty(&file)?)?;
        assert!(
            cmd_approve(Some(&req_path), None, "alice", &key_path, None, &out_path).is_err(),
            "a swapped requester name must be refused — it is consent-bound"
        );
        Ok(())
    }

    /// `authorize --request <file>` — the documented preferred path — grants
    /// from the file's own fields, and a stale file is DENIED WITH A RECEIPT
    /// (every attempt is on the record), never refused silently.
    #[test]
    fn authorize_from_request_file_grants_and_stale_file_is_receipted() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_auth_file_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db_path = temp.join("witness.db");
        let ruleset_id = "ruleset:test";
        let device_key_seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";
        let alice = SigningKey::from_bytes(&[31u8; 32]);
        let entry = format!("alice:{}", hex_encode(alice.verifying_key().to_bytes()));
        cmd_policy_set(
            1,
            std::slice::from_ref(&entry),
            None,
            None,
            &db_path.to_string_lossy(),
            ruleset_id,
            device_key_seed,
        )?;

        // Operator: request WITH context, written to the portable file.
        let req_path = temp.join("unlock.request").to_string_lossy().to_string();
        cmd_request(
            "vault:file",
            "incident response",
            crate::break_glass::OperatorContext::new(
                "Alice Operator",
                "incident-review",
                Some("case-7"),
                None,
            )?,
            ruleset_id,
            Some(&req_path),
            &RequestPolicy::none(),
        )?;
        // Trustee: approve from the file (WYSIWYS).
        let key_path = temp.join("alice.key").to_string_lossy().to_string();
        let approval_path = temp.join("alice.approval").to_string_lossy().to_string();
        std::fs::write(&key_path, format!("{}\n", hex_vec(&alice.to_bytes())))?;
        cmd_approve(
            Some(&req_path),
            None,
            "alice",
            &key_path,
            None,
            &approval_path,
        )?;

        // Operator: authorize FROM THE FILE — reproduces the consented hash,
        // context included, so the approval counts.
        let (_, request) = load_unlock_request_file(&req_path)?;
        let args = AuthorizeArgs {
            source: AuthorizeRequestSource::File(req_path.clone()),
            approvals_arg: &approval_path,
            db_path: &db_path.to_string_lossy(),
            ruleset_id,
            device_key_seed,
            output_token: None,
            bucket: request.time_bucket,
        };
        cmd_authorize_with_bucket(args)?;

        // The receipt carries the context, verbatim.
        let cfg = kernel_config(&db_path.to_string_lossy(), ruleset_id, device_key_seed);
        let kernel = Kernel::open(&cfg)?;
        let count = |k: &Kernel| -> Result<i64> {
            Ok(k.conn
                .query_row("SELECT COUNT(*) FROM break_glass_receipts", [], |r| {
                    r.get(0)
                })?)
        };
        assert_eq!(count(&kernel)?, 1);
        let payload: String = kernel.conn.query_row(
            "SELECT payload_json FROM break_glass_receipts ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        let receipt: crate::BreakGlassReceipt = serde_json::from_str(&payload)?;
        assert!(matches!(receipt.outcome, BreakGlassOutcome::Granted));
        assert_eq!(
            receipt.context.as_ref().map(|c| c.requester_name.as_str()),
            Some("Alice Operator")
        );
        assert!(receipt.verify_context_binding()?);
        drop(kernel);

        // The same file in a LATER bucket: denied — and the denial is on the
        // record as a receipt, not a silent refusal.
        let later = TimeBucket {
            start_epoch_s: request.time_bucket.start_epoch_s + 600,
            size_s: request.time_bucket.size_s,
        };
        let args = AuthorizeArgs {
            source: AuthorizeRequestSource::File(req_path.clone()),
            approvals_arg: &approval_path,
            db_path: &db_path.to_string_lossy(),
            ruleset_id,
            device_key_seed,
            output_token: None,
            bucket: later,
        };
        let err = cmd_authorize_with_bucket(args).expect_err("stale file must be denied");
        assert!(err.to_string().contains("time window expired"), "{err}");
        let kernel = Kernel::open(&cfg)?;
        assert_eq!(
            count(&kernel)?,
            2,
            "the stale attempt must leave a denial receipt"
        );
        let payload: String = kernel.conn.query_row(
            "SELECT payload_json FROM break_glass_receipts ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        let denial: crate::BreakGlassReceipt = serde_json::from_str(&payload)?;
        assert!(matches!(denial.outcome, BreakGlassOutcome::Denied { .. }));
        assert!(denial.trustees_used.is_empty());
        assert_eq!(denial.request_bucket, Some(request.time_bucket));
        assert!(denial.verify_context_binding()?);
        Ok(())
    }

    /// Orphan context flags never vanish silently: a case reference or
    /// requester key without the requester/reason pair is refused, because
    /// the pair is what carries them into the hash and the record.
    #[test]
    fn authorize_refuses_orphan_context_flags() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_orphan_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db_path = temp.join("witness.db");
        let ruleset_id = "ruleset:test";
        let device_key_seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";
        let alice = SigningKey::from_bytes(&[32u8; 32]);
        let entry = format!("alice:{}", hex_encode(alice.verifying_key().to_bytes()));
        cmd_policy_set(
            1,
            std::slice::from_ref(&entry),
            None,
            None,
            &db_path.to_string_lossy(),
            ruleset_id,
            device_key_seed,
        )?;
        let approval_path = temp.join("none.approval").to_string_lossy().to_string();
        std::fs::write(
            &approval_path,
            serde_json::to_string(&Approval::new(TrusteeId::new("alice"), [0u8; 32], vec![]))?,
        )?;
        let args = AuthorizeArgs {
            source: AuthorizeRequestSource::Fields {
                envelope: "vault:1".to_string(),
                purpose: "audit".to_string(),
                requested_by: None,
                reason: None,
                case_ref: Some("case-9".to_string()),
                requester_key: None,
                emergency: false,
            },
            approvals_arg: &approval_path,
            db_path: &db_path.to_string_lossy(),
            ruleset_id,
            device_key_seed,
            output_token: None,
            bucket: TimeBucket::now_10min()?,
        };
        let err = cmd_authorize_with_bucket(args).expect_err("orphan --case-ref must refuse");
        assert!(
            err.to_string().contains("--requested-by and --reason"),
            "{err}"
        );
        Ok(())
    }

    /// Every kernel-created database is SQLCipher-encrypted: the receipts
    /// audit must open it with the device seed (as every other audit tool
    /// does) and fail with an actionable message without one.
    #[test]
    fn receipts_audit_opens_the_encrypted_kernel_database_with_the_seed() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_rcpt_key_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db_path = temp.join("witness.db");
        let ruleset_id = "ruleset:test";
        let device_key_seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";
        let alice = SigningKey::from_bytes(&[33u8; 32]);
        let entry = format!("alice:{}", hex_encode(alice.verifying_key().to_bytes()));
        cmd_policy_set(
            1,
            std::slice::from_ref(&entry),
            None,
            None,
            &db_path.to_string_lossy(),
            ruleset_id,
            device_key_seed,
        )?;
        // One receipt on the ledger, via the real authorize path.
        let cfg = kernel_config(&db_path.to_string_lossy(), ruleset_id, device_key_seed);
        let mut kernel = Kernel::open(&cfg)?;
        let bucket = TimeBucket::now_10min()?;
        let request = UnlockRequest::new("vault:k", cfg.ruleset_hash, "audit", bucket)?;
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice);
        let policy = kernel.break_glass_policy().unwrap().clone();
        let (_, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), bucket);
        kernel.log_break_glass_receipt(&receipt, std::slice::from_ref(&approval))?;
        drop(kernel);

        let db = db_path.to_string_lossy().to_string();
        cmd_receipts(
            &db,
            None,
            None,
            DbKeySource::Seed(device_key_seed.to_string()),
            true,
        )?;
        let err = cmd_receipts(&db, None, None, DbKeySource::None, false)
            .expect_err("an encrypted kernel database must not open unkeyed");
        assert!(err.to_string().contains("--device-key-seed"), "{err}");
        Ok(())
    }

    /// A v1 request file (pre-§3.6 tool, no operator context) still approves:
    /// its context-free hash uses the legacy framing, so old requests and old
    /// approvals interoperate with the new tool.
    #[test]
    fn approve_accepts_a_v1_request_file_without_context() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_v1_req_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let req_path = temp.join("unlock.request").to_string_lossy().to_string();
        let key_path = temp.join("alice.key").to_string_lossy().to_string();
        let out_path = temp.join("alice.approval").to_string_lossy().to_string();

        // Hand-build the file exactly as the pre-§3.6 tool wrote it.
        let bucket = TimeBucket::now_10min()?;
        let ruleset_hash = KernelConfig::ruleset_hash_from_id("ruleset:test");
        let request = UnlockRequest::new("vault:legacy", ruleset_hash, "incident", bucket)?;
        let file = UnlockRequestFile {
            format: UNLOCK_REQUEST_FILE_FORMAT_V1.to_string(),
            envelope: "vault:legacy".to_string(),
            purpose: "incident".to_string(),
            requested_by: None,
            reason: None,
            case_ref: None,
            requester_key: None,
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: hex32(&ruleset_hash),
            time_bucket: bucket,
            not_before_s: None,
            emergency_threshold: None,
            request_hash: hex32(&request.request_hash()),
        };
        std::fs::write(&req_path, serde_json::to_string_pretty(&file)?)?;

        let alice = SigningKey::from_bytes(&[43u8; 32]);
        std::fs::write(&key_path, format!("{}\n", hex_vec(&alice.to_bytes())))?;
        cmd_approve(Some(&req_path), None, "alice", &key_path, None, &out_path)?;
        let approval: Approval = serde_json::from_str(&std::fs::read_to_string(&out_path)?)?;
        assert_eq!(approval.request_hash, request.request_hash());

        // But a file CLAIMING v1 while smuggling context fields is refused:
        // the v1 hash cannot bind them.
        let mut smuggled = file;
        smuggled.requested_by = Some("Alice".to_string());
        smuggled.reason = Some("incident-review".to_string());
        std::fs::write(&req_path, serde_json::to_string_pretty(&smuggled)?)?;
        assert!(cmd_approve(Some(&req_path), None, "alice", &key_path, None, &out_path).is_err());
        Ok(())
    }

    // ─── quorum-gated policy mutation, end to end through the CLI ─────────

    #[test]
    fn policy_set_mutation_requires_and_accepts_current_quorum_approvals() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_polgate_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();
        let seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";

        // Bootstrap: 1-of-1 alice, no approvals needed on an empty database.
        let alice_key = SigningKey::from_bytes(&[7u8; 32]);
        let alice_entry = trustee_entry("alice", 7);
        cmd_policy_set(
            1,
            std::slice::from_ref(&alice_entry),
            None,
            None,
            &db,
            "ruleset:test",
            seed,
        )?;
        assert_eq!(policy_of(&db), Some((1, 1)));

        // Replacing the roster WITHOUT current-quorum approvals must fail…
        let mallory_entry = trustee_entry("mallory", 66);
        assert!(cmd_policy_set(
            1,
            std::slice::from_ref(&mallory_entry),
            None,
            None,
            &db,
            "ruleset:test",
            seed,
        )
        .is_err());
        assert_eq!(policy_of(&db), Some((1, 1)), "policy must be unchanged");

        // …and must succeed with the propose → approve → set flow. The
        // propose/set pair must land in one 10-minute freshness window, so
        // retry once if the boundary was straddled (the same rule a real
        // ceremony follows).
        let bob_entry = trustee_entry("bob", 8);
        let alice_key_path = temp.join("alice.key").to_string_lossy().to_string();
        std::fs::write(
            &alice_key_path,
            format!("{}\n", hex_vec(&alice_key.to_bytes())),
        )?;
        let mut applied = false;
        for attempt in 0..2 {
            let proposal_path = temp
                .join(format!("change-{}.proposal", attempt))
                .to_string_lossy()
                .to_string();
            let approval_path = temp
                .join(format!("alice-{}.policy-approval", attempt))
                .to_string_lossy()
                .to_string();
            cmd_policy_propose(
                2,
                &[alice_entry.clone(), bob_entry.clone()],
                None,
                &proposal_path,
                &db,
                "ruleset:test",
                seed,
            )?;
            cmd_policy_change_approve(
                &proposal_path,
                "alice",
                &alice_key_path,
                None,
                &approval_path,
            )?;
            match cmd_policy_set(
                2,
                &[alice_entry.clone(), bob_entry.clone()],
                None,
                Some(&approval_path),
                &db,
                "ruleset:test",
                seed,
            ) {
                Ok(()) => {
                    applied = true;
                    break;
                }
                Err(_) if attempt == 0 => continue,
                Err(e) => return Err(e),
            }
        }
        assert!(applied, "gated policy change with valid consent must apply");
        assert_eq!(policy_of(&db), Some((2, 2)));

        // The history ledger records bootstrap + change and verifies — with
        // the seed (operator) and with the database key alone (observer).
        cmd_policy_history(&db, None, None, DbKeySource::Seed(seed.to_string()))?;
        let db_key = derive_db_key_hex(seed)?;
        cmd_policy_history(&db, None, None, DbKeySource::Hex(db_key.to_string()))?;
        cmd_policy_show(&db, DbKeySource::Hex(db_key.to_string()))?;
        Ok(())
    }

    /// After a device-key rotation the history ledger carries rows signed by
    /// different lineage keys. `policy history` must verify each row under
    /// the genesis-anchored lineage (as `receipts` and `log_verify` do), not
    /// under the current key alone — otherwise every pre-rotation row (or,
    /// verified from genesis, every post-rotation row) raises a false tamper
    /// alarm on a legitimate state. And it must do so from a read-only,
    /// key-only open: no `Kernel`, no signing seed.
    #[test]
    fn policy_history_verifies_rows_signed_across_a_device_key_rotation() -> Result<()> {
        use crate::break_glass::{
            sign_policy_change_approval, PolicyChangeProposal, QuorumPolicy, TrusteeEntry,
        };
        let temp = std::env::temp_dir().join(format!("secura_hist_rot_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();
        let seed = "devkey:test:hist-rot-genesis-0001";
        let alice_key = SigningKey::from_bytes(&[7u8; 32]);
        let alice_entry = trustee_entry("alice", 7);
        // Row 1 (bootstrap): signed by the genesis key.
        cmd_policy_set(
            1,
            std::slice::from_ref(&alice_entry),
            None,
            None,
            &db,
            "ruleset:test",
            seed,
        )?;
        // Rotate the device identity in-process (the database key stays the
        // genesis-derived one, so the key-only open below still works), then
        // apply a quorum-consented change: row 2 is signed by the NEW key.
        let cfg = kernel_config(&db, "ruleset:test", seed);
        let mut kernel = Kernel::open(&cfg)?;
        let genesis_vk = kernel.device_verifying_key();
        kernel.rotate_device_identity("devkey:test:hist-rot-successor-0002")?;
        assert_ne!(kernel.device_verifying_key(), genesis_vk);
        let current = kernel
            .break_glass_policy()
            .cloned()
            .expect("bootstrap policy present");
        let new_policy = QuorumPolicy::new(
            1,
            vec![
                TrusteeEntry {
                    id: TrusteeId::new("alice"),
                    public_key: alice_key.verifying_key().to_bytes(),
                },
                TrusteeEntry {
                    id: TrusteeId::new("bob"),
                    public_key: SigningKey::from_bytes(&[8u8; 32])
                        .verifying_key()
                        .to_bytes(),
                },
            ],
        )?;
        let bucket = TimeBucket::now_10min()?;
        let change_hash = PolicyChangeProposal {
            prev_policy_commitment: current.full_commitment(),
            new_policy: new_policy.clone(),
            time_bucket: bucket,
        }
        .change_hash();
        let approval = Approval {
            trustee: TrusteeId::new("alice"),
            request_hash: change_hash,
            signature: sign_policy_change_approval(&alice_key, &change_hash).to_vec(),
        };
        kernel.set_break_glass_policy_gated(
            &new_policy,
            std::slice::from_ref(&approval),
            bucket,
        )?;
        drop(kernel);

        let rows = crate::read_policy_change_history(&open_kernel_db_keyed(&db, seed)?)?;
        assert_eq!(rows.len(), 2, "bootstrap + one change");

        // Observer path: database key only, genesis pinned out of band.
        let db_key = derive_db_key_hex(seed)?;
        let genesis_hex = hex_vec(&genesis_vk.to_bytes());
        cmd_policy_history(
            &db,
            Some(&genesis_hex),
            None,
            DbKeySource::Hex(db_key.to_string()),
        )
        .expect("both rows verify under the lineage");
        // And with the key read from the database (labeled, still VALID).
        cmd_policy_history(&db, None, None, DbKeySource::Hex(db_key.to_string()))?;
        // A pin that is NOT this device's genesis key must fail closed.
        let stranger = hex_vec(
            &SigningKey::from_bytes(&[42u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        assert!(
            cmd_policy_history(
                &db,
                Some(&stranger),
                None,
                DbKeySource::Hex(db_key.to_string())
            )
            .is_err(),
            "a foreign pinned key must not verify the ledger"
        );
        Ok(())
    }

    /// `db-key` derives exactly the key the kernel encrypted the database
    /// with, so a verifier holding only that key (never the seed) can open it.
    #[test]
    fn db_key_derivation_opens_the_database_without_the_seed() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_dbkey_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();
        cmd_init(2, 3, &db, "ruleset:test", TEST_SEED, None)?;
        let key = derive_db_key_hex(TEST_SEED)?;
        assert_eq!(key.len(), 64, "a 32-byte SQLCipher key, hex");
        let conn = open_kernel_db(&db, &DbKeySource::Hex(key.to_string()), OpenMode::ReadOnly)?;
        let pinned = device_public_key_from_db(&conn)?;
        assert_eq!(pinned, crate::verifying_key_from_seed(TEST_SEED)?);
        drop(conn);
        assert!(
            open_kernel_db(&db, &DbKeySource::Hex("00".repeat(32)), OpenMode::ReadOnly).is_err(),
            "a wrong key must be refused at open, not three steps later"
        );
        // Observer opens are read-only at the SQLite level: a mistyped path
        // fails instead of creating an empty database, a write is refused,
        // and an audit leaves the file bytes exactly as it found them.
        let missing = temp.join("typo.db").to_string_lossy().to_string();
        assert!(open_kernel_db(
            &missing,
            &DbKeySource::Hex(key.to_string()),
            OpenMode::ReadOnly
        )
        .is_err());
        assert!(
            !std::path::Path::new(&missing).exists(),
            "read-only open must not create a file"
        );
        let ro = open_kernel_db(&db, &DbKeySource::Hex(key.to_string()), OpenMode::ReadOnly)?;
        assert!(
            ro.execute("DELETE FROM device_metadata", []).is_err(),
            "a read-only audit connection must not be able to write"
        );
        drop(ro);
        let before = std::fs::read(&db)?;
        // No policy yet: `show` reports that, but writes nothing either way.
        let _ = cmd_policy_show(&db, DbKeySource::Hex(key.to_string()));
        cmd_policy_history(&db, None, None, DbKeySource::Hex(key.to_string()))?;
        cmd_receipts(&db, None, None, DbKeySource::Hex(key.to_string()), true)?;
        assert_eq!(
            std::fs::read(&db)?,
            before,
            "audits must not change the database bytes"
        );
        Ok(())
    }

    /// `init` provisions a NEW device, so it refuses a seed the legacy
    /// derivation would leave brute-forceable — and only then: an existing
    /// database opens as before, so no provisioned device is ever locked out.
    #[test]
    fn init_refuses_a_weak_seed_for_a_new_database_only() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_weak_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let weak = "correct horse battery staple correct horse"; // >= 32 chars, no prefix
        let fresh = temp.join("fresh.db").to_string_lossy().to_string();
        let err = cmd_init(2, 3, &fresh, "ruleset:test", weak, None)
            .expect_err("a bare passphrase must not provision a new device");
        assert!(
            err.to_string().contains("not strong enough"),
            "unexpected refusal: {err}"
        );
        assert!(
            !std::path::Path::new(&fresh).exists(),
            "nothing may be created on refusal"
        );
        // A pre-created EMPTY file (automation touching witness.db first) is
        // not a provisioned device: the gate must still refuse, and must not
        // have provisioned the file on the way.
        let touched = temp.join("touched.db").to_string_lossy().to_string();
        std::fs::write(&touched, b"")?;
        let err = cmd_init(2, 3, &touched, "ruleset:test", weak, None)
            .expect_err("an empty pre-created file must not exempt the seed check");
        assert!(err.to_string().contains("not strong enough"), "{err}");
        assert_eq!(
            std::fs::metadata(&touched)?.len(),
            0,
            "the empty file must stay empty"
        );
        // A database that already exists under that seed keeps working.
        let existing = temp.join("existing.db").to_string_lossy().to_string();
        drop(Kernel::open(&kernel_config(
            &existing,
            "ruleset:test",
            weak,
        ))?);
        cmd_init(2, 3, &existing, "ruleset:test", weak, None)?;
        // The strong forms are accepted for a new database.
        let strong = temp.join("strong.db").to_string_lossy().to_string();
        cmd_init(2, 3, &strong, "ruleset:test", &"ab".repeat(32), None)?;
        Ok(())
    }

    #[test]
    fn policy_change_approve_refuses_tampered_proposal() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_polprop_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();
        let seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";

        let alice_entry = trustee_entry("alice", 7);
        cmd_policy_set(
            1,
            std::slice::from_ref(&alice_entry),
            None,
            None,
            &db,
            "ruleset:test",
            seed,
        )?;

        let proposal_path = temp.join("change.proposal").to_string_lossy().to_string();
        let bob_entry = trustee_entry("bob", 8);
        cmd_policy_propose(
            1,
            std::slice::from_ref(&bob_entry),
            None,
            &proposal_path,
            &db,
            "ruleset:test",
            seed,
        )?;

        // Swap the displayed roster while keeping the claimed change hash:
        // the approving tool recomputes from the full contents and refuses.
        let mut file: PolicyChangeProposalFile =
            serde_json::from_str(&std::fs::read_to_string(&proposal_path)?)?;
        let mallory = SigningKey::from_bytes(&[66u8; 32]);
        file.new_policy.trustees[0].public_key = mallory.verifying_key().to_bytes();
        std::fs::write(&proposal_path, serde_json::to_string_pretty(&file)?)?;

        let alice_key = SigningKey::from_bytes(&[7u8; 32]);
        let key_path = temp.join("alice.key").to_string_lossy().to_string();
        std::fs::write(&key_path, format!("{}\n", hex_vec(&alice_key.to_bytes())))?;
        let out_path = temp
            .join("alice.policy-approval")
            .to_string_lossy()
            .to_string();
        let result = cmd_policy_change_approve(&proposal_path, "alice", &key_path, None, &out_path);
        assert!(
            result.is_err(),
            "a proposal whose contents do not hash to its claimed change hash must be refused"
        );
        Ok(())
    }

    /// Every argument of every `break_glass` subcommand, as clap sees it.
    fn every_arg() -> Vec<(String, clap::Arg)> {
        use clap::CommandFactory;
        fn walk(prefix: &str, cmd: &clap::Command, out: &mut Vec<(String, clap::Arg)>) {
            let path = format!("{prefix} {}", cmd.get_name());
            for arg in cmd.get_arguments() {
                out.push((path.clone(), arg.clone()));
            }
            for sub in cmd.get_subcommands() {
                walk(&path, sub, out);
            }
        }
        let mut out = Vec::new();
        walk("", &Args::command(), &mut out);
        out
    }

    #[test]
    fn no_passphrase_is_read_from_argv_or_the_environment() {
        // The only passphrase argument any subcommand may declare is
        // --passphrase-fd, a descriptor NUMBER; no argument of any kind may
        // fall back to an environment variable that names a passphrase.
        for (path, arg) in every_arg() {
            let id = arg.get_id().as_str().to_ascii_lowercase();
            let long = arg.get_long().unwrap_or("").to_ascii_lowercase();
            for name in [&id, &long] {
                if name.contains("passphrase") || name.contains("password") {
                    assert!(
                        name.as_str() == "passphrase_fd" || name.as_str() == "passphrase-fd",
                        "{path}: --{long} would put a passphrase on the command line"
                    );
                    assert!(
                        arg.get_env().is_none(),
                        "{path}: --{long} must not read the environment"
                    );
                }
            }
            if let Some(env) = arg.get_env() {
                let env = env.to_string_lossy().to_ascii_uppercase();
                assert!(
                    !env.contains("PASSPHRASE") && !env.contains("PASSWORD"),
                    "{path}: --{long} reads {env}"
                );
            }
        }
        // And the trustee-key code paths read neither argv nor the
        // environment directly: the key loader, the reader, and this file's
        // own code, where the trustee commands and their passphrase plumbing
        // live. cli.rs is scanned up to its test module, which names the
        // needles in its own assertions; the needles and the marker are
        // built at run time so this test does not match itself.
        let cli_src = include_str!("cli.rs");
        let marker = ["#[cfg", "(test)]"].concat();
        let cli_code = &cli_src[..cli_src.find(&marker).expect("cli.rs has a test module")];
        for (file, src) in [
            ("cli.rs", cli_code),
            ("trustee_key.rs", include_str!("trustee_key.rs")),
            ("passphrase.rs", include_str!("../crypto/passphrase.rs")),
        ] {
            for needle in [
                ["env", "::var"].concat(),
                ["env", "::args"].concat(),
                ["var", "_os("].concat(),
                ["get", "env("].concat(),
                ["PASS", "PHRASE\""].concat(),
                ["PASS", "WORD\""].concat(),
            ] {
                assert!(!src.contains(&needle), "{file} contains {needle}");
            }
        }
    }

    /// `approve` and `policy approve` may prompt for a passphrase on the
    /// terminal, so their stage never runs the spinner that would erase the
    /// prompt, even under `--ui pretty`. Every other command keeps its flag.
    #[test]
    fn signing_commands_run_their_stage_plain() {
        let parse = |argv: &[&str]| {
            let mut full = vec!["break_glass"];
            full.extend_from_slice(argv);
            Args::try_parse_from(full).unwrap_or_else(|e| panic!("{e}"))
        };
        let approve = parse(&[
            "approve",
            "--request-hash",
            "00",
            "--trustee",
            "alice",
            "--signing-key",
            "alice.tkey",
            "--output",
            "a.approval",
        ]);
        let policy_approve = parse(&[
            "policy",
            "approve",
            "--proposal",
            "p",
            "--trustee",
            "alice",
            "--signing-key",
            "alice.tkey",
            "--passphrase-fd",
            "0",
            "--output",
            "a",
        ]);
        let drill = parse(&["drill"]);
        for ui in ["auto", "pretty", "plain"] {
            assert_eq!(stage_ui_flag(&approve.command, ui), "plain");
            assert_eq!(stage_ui_flag(&policy_approve.command, ui), "plain");
            assert_eq!(stage_ui_flag(&drill.command, ui), ui);
        }
    }

    #[test]
    fn new_passphrase_prompts_are_exact() {
        assert_eq!(
            new_passphrase_prompt("carol"),
            "new passphrase for trustee key 'carol': "
        );
        assert_eq!(REPEAT_PASSPHRASE_PROMPT, "repeat it: ");
        assert_eq!(
            TRUSTEE_PASSPHRASE_NOTE,
            "  (a wrapped key's passphrase is read from the terminal, or from --passphrase-fd N)"
        );
    }

    // ─── Custody epoch (spec/quorum_unseal_v2.md §3.5) ────────────────────

    #[test]
    fn cooling_off_values_parse_to_whole_seconds() -> Result<()> {
        assert_eq!(
            parse_cooling_off("default")?,
            Some(crate::break_glass::DEFAULT_COOLING_OFF_S)
        );
        assert_eq!(parse_cooling_off("off")?, None);
        assert_eq!(parse_cooling_off("90m")?, Some(5400));
        assert_eq!(parse_cooling_off("24h")?, Some(86_400));
        assert_eq!(parse_cooling_off("2d")?, Some(172_800));
        assert_eq!(parse_cooling_off("600")?, Some(600));
        assert!(parse_cooling_off("1w").is_err());
        assert!(parse_cooling_off("h").is_err());
        Ok(())
    }

    #[test]
    fn policy_terms_keep_the_stored_epoch_unless_a_flag_changes_it() -> Result<()> {
        let roster = vec![trustee_entry("alice", 51), trustee_entry("bob", 52)];
        let none = PolicyTerms::from(None);
        let with = PolicyTerms {
            crypto_mode: None,
            cooling_off: Some("default"),
            emergency_threshold: Some("2"),
        };
        let stored = build_proposed_policy(1, &roster, &with, None)?;
        assert_eq!(
            stored.custody_epoch,
            Some(crate::break_glass::CustodyEpoch::new(86_400, Some(2)))
        );
        // A roster-only change keeps the delay.
        let kept = build_proposed_policy(1, &roster, &none, Some(&stored))?;
        assert_eq!(kept.custody_epoch, stored.custody_epoch);
        // `off` removes it.
        let off = PolicyTerms {
            crypto_mode: None,
            cooling_off: Some("off"),
            emergency_threshold: Some("none"),
        };
        assert!(build_proposed_policy(1, &roster, &off, Some(&stored))?
            .custody_epoch
            .is_none());
        // An emergency profile with no delay to skip is refused.
        let orphan = PolicyTerms {
            crypto_mode: None,
            cooling_off: None,
            emergency_threshold: Some("2"),
        };
        assert!(build_proposed_policy(1, &roster, &orphan, None).is_err());
        // A partial bucket is refused by the policy's own validation.
        let partial = PolicyTerms {
            crypto_mode: None,
            cooling_off: Some("15m"),
            emergency_threshold: None,
        };
        assert!(build_proposed_policy(1, &roster, &partial, None).is_err());
        Ok(())
    }

    /// The whole operator flow under a custody-epoch policy: the request file
    /// binds the not-before (v3), the trustee's tool re-derives it, authorize
    /// mints a token for the not-before bucket, `pending` lists the grant, a
    /// non-signing trustee vetoes it, and the chain verifies.
    #[test]
    fn custody_epoch_cli_flow_request_authorize_pending_veto() -> Result<()> {
        let temp = std::env::temp_dir().join(format!("secura_epoch_{}", rand::random::<u64>()));
        std::fs::create_dir_all(&temp)?;
        let db = temp.join("witness.db").to_string_lossy().to_string();
        let ruleset_id = "ruleset:test";
        let seed = "devkey:test:a1b2c3d4e5f6a7b8c9d0";
        let alice = SigningKey::from_bytes(&[61u8; 32]);
        let bob = SigningKey::from_bytes(&[62u8; 32]);
        let roster = vec![
            format!("alice:{}", hex_encode(alice.verifying_key().to_bytes())),
            format!("bob:{}", hex_encode(bob.verifying_key().to_bytes())),
        ];
        cmd_policy_set(
            1,
            &roster,
            PolicyTerms {
                crypto_mode: None,
                cooling_off: Some("10m"),
                emergency_threshold: Some("2"),
            },
            None,
            &db,
            ruleset_id,
            seed,
        )?;

        wait_for_bucket_headroom();
        let req_path = temp.join("unlock.request").to_string_lossy().to_string();
        cmd_request(
            "vault:epoch",
            "incident response",
            crate::break_glass::OperatorContext::new(
                "Alice Operator",
                "incident-review",
                None,
                None,
            )?,
            ruleset_id,
            Some(&req_path),
            &RequestPolicy {
                db_path: db.clone(),
                key_source: DbKeySource::Seed(seed.to_string()),
                emergency: false,
            },
        )?;
        let (file, request) = load_unlock_request_file(&req_path)?;
        assert_eq!(file.format, UNLOCK_REQUEST_FILE_FORMAT_V3);
        let not_before = request.time_bucket.start_epoch_s + 600 + 600;
        assert_eq!(file.not_before_s, Some(not_before));

        // A relay that moves the not-before is caught by the trustee's tool.
        let mut moved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&req_path)?)?;
        moved["not_before_s"] = (not_before - 600).into();
        let moved_path = temp.join("moved.request").to_string_lossy().to_string();
        std::fs::write(&moved_path, moved.to_string())?;
        let err = load_unlock_request_file(&moved_path)
            .err()
            .expect("refused");
        assert!(
            err.to_string().contains("does not match its claimed hash"),
            "{err}"
        );
        // A v2 file cannot smuggle a schedule.
        moved["format"] = UNLOCK_REQUEST_FILE_FORMAT.into();
        std::fs::write(&moved_path, moved.to_string())?;
        assert!(load_unlock_request_file(&moved_path).is_err());

        let key_path = temp.join("alice.key").to_string_lossy().to_string();
        std::fs::write(&key_path, format!("{}\n", hex_vec(&alice.to_bytes())))?;
        let approval_path = temp.join("alice.approval").to_string_lossy().to_string();
        cmd_approve(
            Some(&req_path),
            None,
            "alice",
            &key_path,
            None,
            &approval_path,
        )?;
        let token_path = temp.join("tok").to_string_lossy().to_string();
        cmd_authorize_with_bucket(AuthorizeArgs {
            source: AuthorizeRequestSource::File(req_path.clone()),
            approvals_arg: &approval_path,
            db_path: &db,
            ruleset_id,
            device_key_seed: seed,
            output_token: Some(&token_path),
            bucket: request.time_bucket,
        })?;
        let token = read_token_from_file(&token_path)?.into_token()?;
        assert_eq!(token.expires_bucket().start_epoch_s, not_before);

        let cfg = kernel_config(&db, ruleset_id, seed);
        let grant_hash = token.receipt_entry_hash();
        {
            let mut kernel = Kernel::open(&cfg)?;
            let err = kernel.redeem_token_durably(&token).unwrap_err().to_string();
            assert!(
                err.contains("expired") || err.contains("cooling-off"),
                "{err}"
            );
        }
        cmd_pending(&db, DbKeySource::Seed(seed.to_string()))?;

        // bob did not sign; he vetoes.
        let bob_key = temp.join("bob.key").to_string_lossy().to_string();
        std::fs::write(&bob_key, format!("{}\n", hex_vec(&bob.to_bytes())))?;
        let veto_path = temp.join("bob.veto").to_string_lossy().to_string();
        cmd_veto(&hex32(&grant_hash), "bob", &bob_key, None, &veto_path)?;
        assert!(
            cmd_veto(&hex32(&grant_hash), "bob", &bob_key, None, &veto_path).is_err(),
            "never overwrites"
        );
        cmd_record_veto(&veto_path, &db, ruleset_id, seed)?;
        assert!(cmd_record_veto(&veto_path, &db, ruleset_id, seed).is_err());
        cmd_pending(&db, DbKeySource::Seed(seed.to_string()))?;
        cmd_receipts(&db, None, None, DbKeySource::Seed(seed.to_string()), true)?;

        let kernel = Kernel::open(&cfg)?;
        assert!(crate::break_glass_veto_for_grant(&kernel.conn, &grant_hash)?.is_some());
        let _ = std::fs::remove_dir_all(&temp);
        Ok(())
    }

    /// Sleep past a bucket boundary when within its last seconds.
    fn wait_for_bucket_headroom() {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        let into_bucket = secs % 600;
        if into_bucket > 590 {
            std::thread::sleep(Duration::from_secs(600 - into_bucket + 1));
        }
    }

    /// The PNG step runs once the release is done. When it fails, its error
    /// says the unseal stands, and no PNG is left. (`cmd_unseal` holds the
    /// declared size to the envelope before the token is spent, so from the
    /// command line a size that does not fit is refused earlier; this is
    /// the step's own answer to a release that is not what was declared.)
    #[cfg(feature = "c2pa-media")]
    #[test]
    fn a_frame_png_that_cannot_be_rendered_says_the_unseal_stands() {
        let dir = tempfile::tempdir().unwrap();
        let job = FrameJob {
            out: crate::handoff::UnsealOutput {
                raw_path: dir.path().join("e.raw"),
                sidecar_path: dir.path().join("e.raw.securacv-handoff.json"),
                file_sha256: [0u8; 32],
                bytes: 3600,
                unsealed_entry_hash: [1u8; 32],
                plaintext_commitment: [2u8; 32],
                recipient_named: false,
            },
            png_path: dir.path().join("e.png"),
            frame: FramePng {
                width: 41,
                height: 30,
            },
            frame_len: 3690,
            device_key_seed: "devkey:test:c2pa-frame-job-0123456789abcdef",
            ruleset_id: "ruleset:test",
            ruleset_hash: [3u8; 32],
        };
        let err = job.write().unwrap_err().to_string();
        assert!(
            err.starts_with(
                "--c2pa-png: the envelope holds 3600 bytes, not the 3690 of a 41x30 RGB24 \
                 frame. The unseal itself stands ("
            ),
            "{err}"
        );
        assert!(err.ends_with("no PNG was written."), "{err}");
        // The declared size fits, and the released file is not there to read.
        let job = FrameJob {
            frame: FramePng {
                width: 40,
                height: 30,
            },
            frame_len: 3600,
            ..job
        };
        let err = job.write().unwrap_err().to_string();
        assert!(err.contains(". The unseal itself stands ("), "{err}");
        assert!(!dir.path().join("e.png").exists());
    }
}
