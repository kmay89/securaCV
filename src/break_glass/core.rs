//! Core break-glass types (no CLI).

use anyhow::{anyhow, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::crypto::signatures::{
    sign_ed25519_only, verify_ed25519_only, DOMAIN_BREAK_GLASS_TOKEN, DOMAIN_BREAK_GLASS_VETO,
    DOMAIN_POLICY_CHANGE_APPROVAL, DOMAIN_TRUSTEE_APPROVAL,
};
use crate::vault::crypto::VaultCryptoMode;
use crate::TimeBucket;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct TrusteeId(pub String);

impl TrusteeId {
    pub fn new(id: &str) -> Self {
        Self(id.trim().to_string())
    }
}

/// Maximum number of trustees allowed in a quorum policy.
/// This prevents DoS via excessive policy size.
pub const MAX_TRUSTEES: usize = 32;

/// Maximum number of approvals that can be submitted per authorization request.
/// This prevents DoS via excessive approval processing.
pub const MAX_APPROVALS: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuorumPolicy {
    pub n: u8,
    pub m: u8,
    pub trustees: Vec<TrusteeEntry>,
    #[serde(default)]
    pub vault: VaultPolicy,
    /// The custody epoch (spec/quorum_unseal_v2.md §3.5): a cooling-off delay
    /// between authorization and unseal, a single-trustee veto, and an
    /// optional emergency profile. `None` on every policy written before it
    /// existed and on a policy that does not opt in; such a policy, its
    /// commitments and its receipts behave exactly as before
    /// (docs/design/custody_epoch.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_epoch: Option<CustodyEpoch>,
}

/// Version of the [`CustodyEpoch`] shape this build writes and accepts.
pub const CUSTODY_EPOCH_VERSION: u32 = 1;

/// The bucket every custody-epoch instant is coarsened to (Invariant III):
/// a delay is a whole number of these, and `not_before` is a boundary of one.
pub const CUSTODY_BUCKET_S: u32 = 600;

/// The cooling-off a policy gets when it opts into the custody epoch without
/// naming a delay: 24 hours.
pub const DEFAULT_COOLING_OFF_S: u64 = 24 * 60 * 60;

/// The longest cooling-off a policy may set: 30 days. A delay beyond this
/// is a vault nobody can open in time, not a deliberation window.
pub const MAX_COOLING_OFF_S: u64 = 30 * 24 * 60 * 60;

/// A policy's custody-epoch terms (`securacv` custody epoch v1). Bound into
/// both policy commitments when present, so a policy change that adds,
/// removes or alters them needs the current quorum's consent, and a receipt's
/// `policy_commitment` names the terms it was decided under.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustodyEpoch {
    /// Always [`CUSTODY_EPOCH_VERSION`].
    pub version: u32,
    /// Seconds between the END of the request's bucket and `not_before`. A
    /// positive multiple of [`CUSTODY_BUCKET_S`], at most [`MAX_COOLING_OFF_S`].
    pub delay_s: u64,
    /// Distinct trustee approvals the emergency profile needs (it skips the
    /// delay). Strictly greater than the policy's `n`, at most `m`. `None`:
    /// this policy has no emergency profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_threshold: Option<u8>,
}

impl CustodyEpoch {
    /// Terms with `delay_s` and an optional emergency threshold, version 1.
    pub fn new(delay_s: u64, emergency_threshold: Option<u8>) -> Self {
        Self {
            version: CUSTODY_EPOCH_VERSION,
            delay_s,
            emergency_threshold,
        }
    }

    /// The `not_before` a request opened in `request_bucket` carries: the
    /// end of that bucket plus the delay. Because the delay is a whole number
    /// of buckets, this is a bucket boundary, and since authorization happens
    /// inside `request_bucket`, at least `delay_s` (and less than `delay_s`
    /// plus one bucket) separates the grant from `not_before` — coarsening
    /// never shortens the delay.
    pub fn not_before_for(&self, request_bucket: TimeBucket) -> u64 {
        request_bucket
            .start_epoch_s
            .saturating_add(request_bucket.size_s as u64)
            .saturating_add(self.delay_s)
    }

    fn validate(&self, n: u8, m: u8) -> Result<()> {
        if self.version != CUSTODY_EPOCH_VERSION {
            return Err(anyhow!(
                "custody epoch version {} is not supported (this build knows version {})",
                self.version,
                CUSTODY_EPOCH_VERSION
            ));
        }
        if self.delay_s == 0 || !self.delay_s.is_multiple_of(CUSTODY_BUCKET_S as u64) {
            return Err(anyhow!(
                "custody epoch delay must be a positive whole number of {}-second buckets \
                 (got {}s)",
                CUSTODY_BUCKET_S,
                self.delay_s
            ));
        }
        if self.delay_s > MAX_COOLING_OFF_S {
            return Err(anyhow!(
                "custody epoch delay {}s exceeds the maximum {}s (30 days)",
                self.delay_s,
                MAX_COOLING_OFF_S
            ));
        }
        if let Some(e) = self.emergency_threshold {
            if e <= n || e > m {
                return Err(anyhow!(
                    "emergency threshold {} must be greater than the threshold {} and at most \
                     the trustee count {} — speed costs consensus",
                    e,
                    n,
                    m
                ));
            }
        }
        Ok(())
    }

    /// Bytes appended to a policy commitment when the terms are present.
    fn commit_into(&self, hasher: &mut Sha256) {
        hasher.update(b"securacv-custody-epoch");
        hasher.update(self.version.to_le_bytes());
        hasher.update(self.delay_s.to_le_bytes());
        match self.emergency_threshold {
            Some(e) => hasher.update([0x01, e]),
            None => hasher.update([0x00]),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrusteeEntry {
    pub id: TrusteeId,
    pub public_key: [u8; 32],
}

impl QuorumPolicy {
    pub fn new(threshold: u8, trustees: Vec<TrusteeEntry>) -> Result<Self> {
        let policy = Self {
            n: threshold,
            m: trustees.len() as u8,
            trustees,
            vault: VaultPolicy::default(),
            custody_epoch: None,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Validates a QuorumPolicy, typically after deserialization.
    /// Returns Ok(()) if valid, or an error describing the validation failure.
    pub fn validate(&self) -> Result<()> {
        if self.n == 0 {
            return Err(anyhow!("quorum threshold must be > 0"));
        }
        if self.trustees.is_empty() {
            return Err(anyhow!("quorum must include at least one trustee"));
        }
        if self.trustees.len() > MAX_TRUSTEES {
            return Err(anyhow!(
                "quorum trustee count {} exceeds maximum {}",
                self.trustees.len(),
                MAX_TRUSTEES
            ));
        }
        if self.n as usize > self.trustees.len() {
            return Err(anyhow!("quorum threshold exceeds trustee count"));
        }
        let mut uniq = std::collections::HashSet::new();
        let mut uniq_keys = std::collections::HashSet::new();
        for t in &self.trustees {
            if t.id.0.is_empty() {
                return Err(anyhow!("trustee id cannot be empty"));
            }
            if !uniq.insert(t.id.0.clone()) {
                return Err(anyhow!("duplicate trustee id: {}", t.id.0));
            }
            crate::crypto::signatures::verifying_key_strict(&t.public_key)
                .map_err(|_| anyhow!("invalid public key for trustee {}", t.id.0))?;
            // Reject a key reused across trustee slots: without this, one
            // key-holder counts as several distinct trustees and can satisfy
            // a k-of-n quorum alone (Invariant V). Quorum independence is a
            // property of the KEYS, not just the ids.
            if !uniq_keys.insert(t.public_key) {
                return Err(anyhow!(
                    "duplicate trustee public key for trustee {}",
                    t.id.0
                ));
            }
        }
        if let Some(epoch) = &self.custody_epoch {
            epoch.validate(self.n, self.trustees.len() as u8)?;
        }
        Ok(())
    }

    /// A stable, order-independent commitment to this policy's quorum identity:
    /// the threshold `n`, the member count `m`, and the set of trustee
    /// `(id, public_key)` pairs (sorted, length-prefixed). Two policies with
    /// the same members and threshold commit identically regardless of trustee
    /// ordering; any change to the threshold or the trustee set changes it.
    /// A receipt records this so an audit can tell whether the current policy
    /// is the one the receipt was decided under.
    pub fn commitment(&self) -> [u8; 32] {
        let mut entries: Vec<(&str, &[u8; 32])> = self
            .trustees
            .iter()
            .map(|t| (t.id.0.as_str(), &t.public_key))
            .collect();
        entries.sort();
        let mut hasher = Sha256::new();
        hasher.update((self.n as u32).to_le_bytes());
        hasher.update((self.m as u32).to_le_bytes());
        hasher.update((entries.len() as u32).to_le_bytes());
        for (id, pk) in entries {
            let id_bytes = id.as_bytes();
            hasher.update((id_bytes.len() as u32).to_le_bytes());
            hasher.update(id_bytes);
            hasher.update(pk);
        }
        // The custody epoch rides after every legacy field and only when
        // present, so a policy without one commits byte-identically to the
        // pre-epoch derivation (every existing receipt keeps resolving its
        // era), while one with it commits to its exact terms.
        if let Some(epoch) = &self.custody_epoch {
            epoch.commit_into(&mut hasher);
        }
        hasher.finalize().into()
    }

    /// The ids of every trustee on the roster, in roster order: the people a
    /// custody-epoch grant must be made known to (signers and non-signers).
    pub fn trustee_ids(&self) -> Vec<TrusteeId> {
        self.trustees.iter().map(|t| t.id.clone()).collect()
    }

    /// The trustee entry for `id`, if it is on this roster.
    pub fn trustee(&self, id: &TrusteeId) -> Option<&TrusteeEntry> {
        self.trustees.iter().find(|t| t.id.0 == id.0)
    }

    /// A commitment to the WHOLE policy: the quorum identity (`commitment`)
    /// plus the vault crypto settings. `commitment()` deliberately covers only
    /// the quorum (it is the receipt-era identifier), so a policy change that
    /// alters ONLY `vault.crypto_mode` would be invisible to it — this variant
    /// exists so policy-change consent binds every field a mutation can move.
    pub fn full_commitment(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(self.commitment());
        let mode = self.vault.crypto_mode.to_string();
        let mode_bytes = mode.as_bytes();
        hasher.update((mode_bytes.len() as u32).to_le_bytes());
        hasher.update(mode_bytes);
        hasher.finalize().into()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultPolicy {
    #[serde(default)]
    pub crypto_mode: VaultCryptoMode,
}

impl Default for VaultPolicy {
    fn default() -> Self {
        Self {
            crypto_mode: VaultCryptoMode::Classical,
        }
    }
}

/// The closed vocabulary for the structured unseal reason
/// (spec/quorum_unseal_v2.md §3.6). Administrative/observable categories
/// only — no intent words (the forced-entry post-mortem rule): a reason code
/// names the PROCESS the disclosure serves, never a claim about what the
/// evidence will show. Free-text narrative stays in the separate `purpose`
/// field. Closed and enumerated once, here, so tools cannot invent entries.
pub const REASON_CODES: &[&str] = &[
    "incident-review",
    "legal-request",
    "legal-hold",
    "owner-recovery",
    "safety-check",
    "maintenance-audit",
    "drill",
];

/// Upper bound (bytes) on every free-text field that enters the request hash
/// and the receipt ledger — envelope id, purpose, requester name, case
/// reference. Owned here so the CLI, the request file, and the HTTP wire all
/// enforce one bound: a receipt row is permanent, so an unbounded field is a
/// permanent-ledger bloat vector.
pub const MAX_FIELD_LEN: usize = 512;

fn is_forbidden_text_char(c: char) -> bool {
    // C0/C1 controls (newline, carriage return, ESC, DEL, ...), the Unicode
    // line and paragraph separators, every general-category Cf (format)
    // code point — bidirectional controls, zero-width joiners and spaces,
    // prepended concatenation marks, interlinear annotation anchors, the
    // TAG block — and the rest of Unicode's Default_Ignorable_Code_Point set
    // (soft hyphen, combining grapheme joiner, Hangul fillers, Mongolian
    // and generic variation selectors, ...). Two names that differ only by
    // an invisible code point would hash differently yet render identically
    // in a receipt and on the signer page; none of them belong in a field a
    // trustee consents to. Ranges are enumerated for a pinned UCD rather
    // than looked up, so the console's displaySafe regex can mirror them
    // exactly. Ordinary letters, accents, spaces, and punctuation pass.
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{0600}'..='\u{0605}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{115F}'..='\u{1160}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180B}'..='\u{180F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF0}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{13438}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// Field hygiene for consent-bound text. These strings are displayed to
/// trustees before they sign (WYSIWYS) and rendered into the 21 CFR 11.50
/// record, so they must not be able to forge a line, hide a character, or
/// reorder what is shown. Rejects control and text-direction characters and
/// enforces the shared length cap.
pub fn check_text_field(label: &str, value: &str) -> Result<()> {
    if value.len() > MAX_FIELD_LEN {
        return Err(anyhow!(
            "{} exceeds {} bytes ({} given)",
            label,
            MAX_FIELD_LEN,
            value.len()
        ));
    }
    if let Some(c) = value.chars().find(|&c| is_forbidden_text_char(c)) {
        return Err(anyhow!(
            "{} contains a control or text-direction character (U+{:04X}) — not allowed in \
             a consent-bound field",
            label,
            c as u32
        ));
    }
    Ok(())
}

/// Render a consent-bound field for display, neutralizing anything a record
/// written by another build could carry: every forbidden character becomes
/// U+FFFD, so a rendered line can never be forged or hidden.
pub fn display_safe(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if is_forbidden_text_char(c) {
                '\u{FFFD}'
            } else {
                c
            }
        })
        .collect()
}

/// §3.6 operator context: WHO is asking and under WHAT process, in
/// structured form. Bound into the request hash (so trustee consent covers
/// it) and recorded inside the signed receipt (and only there —
/// Invariants II/III). The requester key, when present, is a CLAIMED
/// identity bound into what trustees approved; nothing here verifies it
/// against a registry — the honesty is that trustees saw and signed exactly
/// these fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorContext {
    /// Printed name of the person initiating the request (21 CFR 11.50).
    pub requester_name: String,
    /// One of `REASON_CODES`.
    pub reason_code: String,
    /// Case / ticket / matter reference, when one exists.
    #[serde(default)]
    pub case_ref: Option<String>,
    /// Hex-encoded Ed25519 public key the requester claims, if registered.
    #[serde(default)]
    pub requester_key: Option<String>,
}

impl OperatorContext {
    pub fn new(
        requester_name: &str,
        reason_code: &str,
        case_ref: Option<&str>,
        requester_key: Option<&str>,
    ) -> Result<Self> {
        if requester_name.trim().is_empty() {
            return Err(anyhow!("requester name cannot be empty"));
        }
        check_text_field("requester name", requester_name.trim())?;
        if let Some(case_ref) = case_ref {
            check_text_field("case reference", case_ref.trim())?;
        }
        let reason = reason_code.trim();
        if !REASON_CODES.contains(&reason) {
            return Err(anyhow!(
                "unknown reason code '{}' (one of: {})",
                reason,
                REASON_CODES.join(", ")
            ));
        }
        let requester_key = match requester_key {
            Some(hex_str) => {
                let trimmed = hex_str.trim();
                let bytes = hex::decode(trimmed)
                    .map_err(|e| anyhow!("requester key is not valid hex: {}", e))?;
                if bytes.len() != 32 {
                    return Err(anyhow!(
                        "requester key must be 32 bytes (Ed25519 public key), got {}",
                        bytes.len()
                    ));
                }
                Some(trimmed.to_ascii_lowercase())
            }
            None => None,
        };
        Ok(Self {
            requester_name: requester_name.trim().to_string(),
            reason_code: reason.to_string(),
            case_ref: case_ref
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            requester_key,
        })
    }

    /// Re-validate a deserialized context (a file or DB row is not trusted to
    /// have gone through `new`).
    pub fn validate(&self) -> Result<()> {
        Self::new(
            &self.requester_name,
            &self.reason_code,
            self.case_ref.as_deref(),
            self.requester_key.as_deref(),
        )
        .map(|_| ())
    }

    /// The structural properties hashing depends on, and nothing more: a
    /// present requester key must decode to 32 bytes. Vocabulary membership
    /// and field hygiene are construction-time rules — a verifier built
    /// before a reason code was added must still re-derive the binding of a
    /// receipt that used it (hash equality is the tamper evidence; the
    /// vocabulary is not).
    pub fn check_shape(&self) -> Result<()> {
        if let Some(key) = &self.requester_key {
            let bytes = hex::decode(key)
                .map_err(|e| anyhow!("recorded requester key is not valid hex: {}", e))?;
            if bytes.len() != 32 {
                return Err(anyhow!(
                    "recorded requester key is {} bytes, expected 32",
                    bytes.len()
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnlockRequest {
    pub vault_envelope_id: String,
    pub ruleset_hash: [u8; 32],
    pub purpose: String,
    pub time_bucket: TimeBucket,
    /// §3.6 operator context. `None` on requests from tools predating the
    /// field; hashing is framing-compatible with the pre-context derivation
    /// in that case, so old approvals and old request files stay valid.
    #[serde(default)]
    pub context: Option<OperatorContext>,
    /// Custody-epoch schedule (spec/quorum_unseal_v2.md §3.5): when the
    /// unseal may happen, or that it is an emergency. Bound into the request
    /// hash when present, so every trustee consents to it; `None` on every
    /// request made under a policy without a custody epoch, which then hashes
    /// byte-identically to the pre-epoch derivation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<UnsealSchedule>,
}

/// When a custody-epoch unseal may happen. Recorded on the receipt inside
/// [`CustodyTerms`] and bound into the request hash (tags `0x02`, `0x03`).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "profile", rename_all = "snake_case")]
pub enum UnsealSchedule {
    /// The normal profile: the token redeems in exactly one bucket, the one
    /// that starts at `not_before_s` (a bucket boundary, epoch seconds), and
    /// not before. Needs the policy's `n` approvals.
    Delayed {
        /// [`CustodyEpoch::not_before_for`] of the request's bucket.
        not_before_s: u64,
    },
    /// The emergency profile: no cooling-off; the token redeems in the
    /// authorization bucket, as a pre-epoch token did. Needs `threshold`
    /// approvals, the policy's emergency threshold.
    Emergency {
        /// The emergency threshold the trustees consented to.
        threshold: u8,
    },
}

impl UnsealSchedule {
    /// The schedule a request opened in `request_bucket` carries under
    /// `epoch`: the delayed profile, or the emergency one when `emergency`.
    /// Refuses the emergency profile when the policy defines none.
    pub fn for_request(
        epoch: &CustodyEpoch,
        request_bucket: TimeBucket,
        emergency: bool,
    ) -> Result<Self> {
        if emergency {
            let threshold = epoch.emergency_threshold.ok_or_else(|| {
                anyhow!("the stored policy defines no emergency profile (no emergency threshold)")
            })?;
            Ok(Self::Emergency { threshold })
        } else {
            Ok(Self::Delayed {
                not_before_s: epoch.not_before_for(request_bucket),
            })
        }
    }
}

impl UnlockRequest {
    pub fn new(
        vault_envelope_id: &str,
        ruleset_hash: [u8; 32],
        purpose: &str,
        time_bucket: TimeBucket,
    ) -> Result<Self> {
        if vault_envelope_id.trim().is_empty() {
            return Err(anyhow!("vault envelope id cannot be empty"));
        }
        if purpose.trim().is_empty() {
            return Err(anyhow!("purpose cannot be empty"));
        }
        check_text_field("vault envelope id", vault_envelope_id.trim())?;
        check_text_field("purpose", purpose.trim())?;
        Ok(Self {
            vault_envelope_id: vault_envelope_id.trim().to_string(),
            ruleset_hash,
            purpose: purpose.trim().to_string(),
            time_bucket,
            context: None,
            schedule: None,
        })
    }

    /// Attach a custody-epoch schedule. It becomes part of the request hash.
    pub fn with_schedule(mut self, schedule: UnsealSchedule) -> Self {
        self.schedule = Some(schedule);
        self
    }

    /// Attach validated §3.6 operator context. The context becomes part of
    /// the request hash, so every collected approval binds it.
    pub fn with_context(mut self, context: OperatorContext) -> Result<Self> {
        context.validate()?;
        self.context = Some(context);
        Ok(self)
    }

    /// Rebuild a request from fields a RECEIPT recorded, verbatim and without
    /// the admission policy (`new` trims, caps, and rejects display-unsafe
    /// characters). Audit re-derivation must reproduce the bytes that were
    /// hashed when the receipt was written — a receipt an older build wrote
    /// with a 600-byte purpose is still a valid receipt, and the hygiene
    /// rules govern what this build ACCEPTS, not what history contains.
    pub fn from_recorded(
        vault_envelope_id: &str,
        ruleset_hash: [u8; 32],
        purpose: &str,
        time_bucket: TimeBucket,
        context: Option<OperatorContext>,
    ) -> Self {
        Self {
            vault_envelope_id: vault_envelope_id.to_string(),
            ruleset_hash,
            purpose: purpose.to_string(),
            time_bucket,
            context,
            schedule: None,
        }
    }

    pub fn request_hash(&self) -> [u8; 32] {
        // Length-prefix the variable-length fields so no two distinct
        // (envelope_id, purpose) pairs can collide by shifting the boundary
        // between them (mirrors `token_signing_hash`'s framing). The fixed
        // 32-byte ruleset hash and the two u64 bucket fields are
        // self-delimiting and need no prefix.
        let mut hasher = Sha256::new();
        let envelope_bytes = self.vault_envelope_id.as_bytes();
        hasher.update((envelope_bytes.len() as u32).to_le_bytes());
        hasher.update(envelope_bytes);
        hasher.update(self.ruleset_hash);
        let purpose_bytes = self.purpose.as_bytes();
        hasher.update((purpose_bytes.len() as u32).to_le_bytes());
        hasher.update(purpose_bytes);
        hasher.update(self.time_bucket.start_epoch_s.to_le_bytes());
        hasher.update(self.time_bucket.size_s.to_le_bytes());
        // §3.6 context rides AFTER every legacy field, and only when present:
        // a context-free request hashes byte-identically to the pre-context
        // derivation (old approvals stay valid), while a context-carrying
        // request appends an unambiguous, presence-tagged block. The encoding
        // stays injective because every legacy field is length-prefixed or
        // fixed-width, so the byte string has exactly one parse — no
        // context-carrying input can collide with a context-free one.
        if let Some(ctx) = &self.context {
            hasher.update([0x01]);
            let name_bytes = ctx.requester_name.as_bytes();
            hasher.update((name_bytes.len() as u32).to_le_bytes());
            hasher.update(name_bytes);
            let reason_bytes = ctx.reason_code.as_bytes();
            hasher.update((reason_bytes.len() as u32).to_le_bytes());
            hasher.update(reason_bytes);
            match &ctx.case_ref {
                Some(case_ref) => {
                    hasher.update([0x01]);
                    let case_bytes = case_ref.as_bytes();
                    hasher.update((case_bytes.len() as u32).to_le_bytes());
                    hasher.update(case_bytes);
                }
                None => hasher.update([0x00]),
            }
            match &ctx.requester_key {
                Some(key_hex) => {
                    hasher.update([0x01]);
                    // Hash the decoded key bytes, not the hex text, so case
                    // variants of the same key cannot yield distinct hashes.
                    let key_bytes = hex::decode(key_hex).unwrap_or_default();
                    hasher.update((key_bytes.len() as u32).to_le_bytes());
                    hasher.update(&key_bytes);
                }
                None => hasher.update([0x00]),
            }
        }
        // The custody-epoch schedule rides last, and only when present, under
        // tags that can never open the context block (0x01): after the legacy
        // fields the next byte is 0x01 (context), 0x02 or 0x03 (schedule), or
        // nothing, so the encoding keeps exactly one parse and a request
        // without a schedule hashes byte-identically to the pre-epoch
        // derivation (golden vectors in the tests below).
        match &self.schedule {
            Some(UnsealSchedule::Delayed { not_before_s }) => {
                hasher.update([0x02]);
                hasher.update(not_before_s.to_le_bytes());
            }
            Some(UnsealSchedule::Emergency { threshold }) => {
                hasher.update([0x03, *threshold]);
            }
            None => {}
        }
        hasher.finalize().into()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Approval {
    pub trustee: TrusteeId,
    pub request_hash: [u8; 32],
    pub signature: Vec<u8>,
}

impl Approval {
    pub fn new(trustee: TrusteeId, request_hash: [u8; 32], signature: Vec<u8>) -> Self {
        Self {
            trustee,
            request_hash,
            signature,
        }
    }

    /// Produce a domain-separated trustee approval: the signature is
    /// Ed25519 over `domain_separated_hash(DOMAIN_TRUSTEE_APPROVAL,
    /// request_hash)`, so it is bound to the trustee-consent context and
    /// cannot be replayed from (or into) any other signature domain.
    pub fn signed(trustee: TrusteeId, request_hash: [u8; 32], signing_key: &SigningKey) -> Self {
        let signature = sign_approval(signing_key, &request_hash).to_vec();
        Self::new(trustee, request_hash, signature)
    }
}

/// Sign a trustee approval over the request hash, domain-separated to
/// `DOMAIN_TRUSTEE_APPROVAL`. Mirrors the break-glass token signer's
/// use of `sign_ed25519_only`.
pub fn sign_approval(signing_key: &SigningKey, request_hash: &[u8; 32]) -> [u8; 64] {
    sign_ed25519_only(DOMAIN_TRUSTEE_APPROVAL, signing_key, request_hash)
}

/// Verify a trustee approval signature against a trustee public key.
/// Returns false on a malformed key, a wrong-length signature, or a
/// signature that verifies under any domain other than
/// `DOMAIN_TRUSTEE_APPROVAL` (cross-context signatures are rejected).
pub fn verify_approval(public_key: &[u8; 32], request_hash: &[u8; 32], signature: &[u8]) -> bool {
    let Ok(verifying_key) = crate::crypto::signatures::verifying_key_strict(public_key) else {
        return false;
    };
    let Ok(sig_array) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    verify_ed25519_only(
        DOMAIN_TRUSTEE_APPROVAL,
        &verifying_key,
        request_hash,
        &sig_array,
    )
    .is_ok()
}

/// Re-derive the quorum: count the DISTINCT trustee public keys that carry a
/// valid, domain-separated approval over `request_hash` under `policy`. This
/// never trusts a recorded `BreakGlassOutcome` — it is the ground-truth
/// recomputation used at receipt audit and at the unseal gate so that a
/// device-key holder cannot forge `Granted` with too few (or zero) genuine
/// trustee approvals. Deduping on the public KEY (not the id) means a reused
/// key can never inflate the count even if a malformed policy slipped past
/// `QuorumPolicy::validate`.
pub fn count_valid_distinct_approvals(
    policy: &QuorumPolicy,
    request_hash: &[u8; 32],
    approvals: &[Approval],
) -> usize {
    let mut distinct = std::collections::HashSet::new();
    for approval in approvals {
        if &approval.request_hash != request_hash {
            continue;
        }
        let Some(trustee) = policy
            .trustees
            .iter()
            .find(|t| t.id.0 == approval.trustee.0)
        else {
            continue;
        };
        if !verify_approval(&trustee.public_key, request_hash, &approval.signature) {
            continue;
        }
        distinct.insert(trustee.public_key);
    }
    distinct.len()
}

/// Truthful signature attribution (§3.6): every trustee a receipt NAMES in
/// `trustees_used` must be backed by a valid, domain-separated approval over
/// the receipt's request hash — the rendered record says "X signed", so X
/// must actually have signed. A Granted receipt must additionally name
/// EXACTLY the trustees whose approvals verify (authorize has always built
/// it that way, so a mismatch is forgery, not history). Denial receipts may
/// legitimately name nobody — the early denials (excess approvals, expired
/// window) record the presented approvals without crediting anyone — but may
/// never name a trustee who did not sign.
pub fn verify_trustee_attribution(
    policy: &QuorumPolicy,
    receipt: &BreakGlassReceipt,
    approvals: &[Approval],
) -> Result<()> {
    let mut valid_ids = std::collections::HashSet::new();
    for approval in approvals {
        if approval.request_hash != receipt.request_hash {
            continue;
        }
        let Some(trustee) = policy
            .trustees
            .iter()
            .find(|t| t.id.0 == approval.trustee.0)
        else {
            continue;
        };
        if verify_approval(
            &trustee.public_key,
            &receipt.request_hash,
            &approval.signature,
        ) {
            valid_ids.insert(approval.trustee.0.clone());
        }
    }
    for used in &receipt.trustees_used {
        if !valid_ids.contains(&used.0) {
            return Err(anyhow!(
                "receipt names trustee '{}' as approving, but no valid approval from them \
                 over this request exists — false signature attribution",
                used.0
            ));
        }
    }
    if matches!(receipt.outcome, BreakGlassOutcome::Granted) {
        let used_ids: std::collections::HashSet<&str> =
            receipt.trustees_used.iter().map(|t| t.0.as_str()).collect();
        for id in &valid_ids {
            if !used_ids.contains(id.as_str()) {
                return Err(anyhow!(
                    "receipt omits trustee '{}' whose valid approval it carries — a Granted \
                     receipt must name exactly the trustees whose approvals verify",
                    id
                ));
            }
        }
    }
    Ok(())
}

/// A proposed change to the stored quorum policy. Consent to it is a distinct
/// power from consent to an unlock request, carried in its own signature
/// domain (`DOMAIN_POLICY_CHANGE_APPROVAL`) so neither can stand in for the
/// other. The hash binds the FULL previous and proposed policies (via
/// `QuorumPolicy::full_commitment`, which covers roster, threshold, and vault
/// crypto settings) and a freshness bucket — any change to any of them
/// invalidates every collected approval.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PolicyChangeProposal {
    /// `full_commitment()` of the policy being replaced; all-zero when
    /// bootstrapping an empty database (there is no quorum yet to consult).
    pub prev_policy_commitment: [u8; 32],
    pub new_policy: QuorumPolicy,
    pub time_bucket: TimeBucket,
}

impl PolicyChangeProposal {
    pub fn change_hash(&self) -> [u8; 32] {
        // Every field is fixed-size (two 32-byte commitments, two u64 bucket
        // fields), so the concatenation is self-delimiting and needs no
        // length prefixes (mirrors `request_hash`'s reasoning).
        let mut hasher = Sha256::new();
        hasher.update(self.prev_policy_commitment);
        hasher.update(self.new_policy.full_commitment());
        hasher.update(self.time_bucket.start_epoch_s.to_le_bytes());
        hasher.update(self.time_bucket.size_s.to_le_bytes());
        hasher.finalize().into()
    }
}

/// Sign a trustee's consent to a policy change, domain-separated to
/// `DOMAIN_POLICY_CHANGE_APPROVAL`.
pub fn sign_policy_change_approval(signing_key: &SigningKey, change_hash: &[u8; 32]) -> [u8; 64] {
    sign_ed25519_only(DOMAIN_POLICY_CHANGE_APPROVAL, signing_key, change_hash)
}

/// Verify a policy-change approval signature. Rejects malformed keys,
/// wrong-length signatures, and — critically — signatures minted under any
/// other domain (an unlock-request approval never counts as roster consent).
pub fn verify_policy_change_approval(
    public_key: &[u8; 32],
    change_hash: &[u8; 32],
    signature: &[u8],
) -> bool {
    let Ok(verifying_key) = crate::crypto::signatures::verifying_key_strict(public_key) else {
        return false;
    };
    let Ok(sig_array) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    verify_ed25519_only(
        DOMAIN_POLICY_CHANGE_APPROVAL,
        &verifying_key,
        change_hash,
        &sig_array,
    )
    .is_ok()
}

/// Count the DISTINCT current-trustee public keys carrying a valid,
/// domain-separated policy-change approval over `change_hash`. The policy
/// consulted is the CURRENT (stored) policy — the quorum being replaced is
/// the one that must consent — and, as with unlock quorums, deduping is on
/// the KEY so a reused key can never inflate the count.
pub fn count_valid_distinct_policy_change_approvals(
    current_policy: &QuorumPolicy,
    change_hash: &[u8; 32],
    approvals: &[Approval],
) -> usize {
    let mut distinct = std::collections::HashSet::new();
    for approval in approvals {
        if &approval.request_hash != change_hash {
            continue;
        }
        let Some(trustee) = current_policy
            .trustees
            .iter()
            .find(|t| t.id.0 == approval.trustee.0)
        else {
            continue;
        };
        if !verify_policy_change_approval(&trustee.public_key, change_hash, &approval.signature) {
            continue;
        }
        distinct.insert(trustee.public_key);
    }
    distinct.len()
}

fn canonical_approval_bytes(approval: &Approval) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(4 + approval.trustee.0.len() + 32 + 4 + approval.signature.len());
    let trustee_bytes = approval.trustee.0.as_bytes();
    out.extend_from_slice(&(trustee_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(trustee_bytes);
    out.extend_from_slice(&approval.request_hash);
    out.extend_from_slice(&(approval.signature.len() as u32).to_le_bytes());
    out.extend_from_slice(&approval.signature);
    out
}

pub fn approvals_commitment(approvals: &[Approval]) -> [u8; 32] {
    let mut entries: Vec<Vec<u8>> = approvals.iter().map(canonical_approval_bytes).collect();
    entries.sort();
    let mut hasher = Sha256::new();
    for entry in entries {
        hasher.update((entry.len() as u32).to_le_bytes());
        hasher.update(entry);
    }
    hasher.finalize().into()
}

fn empty_approvals_commitment() -> [u8; 32] {
    approvals_commitment(&[])
}

/// The approvals a receipt records: exactly those over its own request hash, in presentation order.
/// An approval over another hash (a stale file, a pre-M client's legacy hash) never counted and
/// is not evidence about this request.
///
/// Nothing is deduplicated here: two approvals from one trustee over this hash are both recorded,
/// and the distinct-trustee count stays where it has always been (`authorize`, the gate and the
/// verifier). `authorize` commits this set (`approvals_commitment`) and
/// `Kernel::append_break_glass_receipt` stores it, so the stored `approvals_json` and the signed
/// commitment always describe the same list.
pub fn recorded_approvals(request_hash: &[u8; 32], approvals: &[Approval]) -> Vec<Approval> {
    approvals
        .iter()
        .filter(|approval| &approval.request_hash == request_hash)
        .cloned()
        .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum BreakGlassOutcome {
    Granted,
    Denied {
        reason: String,
    },
    /// A granted token was redeemed: its nonce is burned, and the row that
    /// says so is device-signed and hash-chained like every other receipt.
    /// `nonce` is the token's nonce; `receipt_entry_hash` is the chain hash
    /// of the `Granted` receipt the token was minted from. The unsigned
    /// `consumed_break_glass_tokens` table still burns first, but a row
    /// deleted from it no longer buys a replay: the gate also refuses any
    /// nonce this chain already shows redeemed, and the verifier fails a
    /// chain that redeems one nonce twice or burns a nonce without a row.
    TokenRedeemed {
        nonce: [u8; 32],
        receipt_entry_hash: [u8; 32],
    },
    /// The device decrypted the envelope whose redemption row (named by hash)
    /// spent the token, to plaintext fixed by a salted commitment. Written only
    /// by `Kernel::record_unsealed`, after a successful decrypt and before any
    /// byte is written. Restates the redemption; names no trustee. The salt
    /// lives only in the handoff sidecar, so the ledger holds no media
    /// fingerprint (Invariant II).
    Unsealed {
        redemption_entry_hash: [u8; 32],
        plaintext_commitment: [u8; 32],
        /// Declared by the operator at unseal (salted, hiding). Not trustee-consented.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recipient_commitment: Option<[u8; 32]>,
    },
    /// One trustee stopped a grant (custody epoch, spec/quorum_unseal_v2.md
    /// §3.5): `signature` is that trustee's Ed25519 signature under
    /// `DOMAIN_BREAK_GLASS_VETO` over `receipt_entry_hash`, the `Granted`
    /// receipt's chain hash, verified against the trustee's key on the grant's
    /// policy roster before this row was written. Written only by
    /// `Kernel::record_veto`. The unseal gate refuses a vetoed grant's token
    /// for good. `after_redemption` is true when the chain already held the
    /// grant's redemption row: such a veto is recorded and changes nothing,
    /// because the cleartext was already released.
    Vetoed {
        receipt_entry_hash: [u8; 32],
        trustee: TrusteeId,
        signature: Vec<u8>,
        after_redemption: bool,
    },
}

/// Version of the [`CustodyTerms`] shape this build writes.
pub const CUSTODY_TERMS_VERSION: u32 = 1;

/// What a `Granted` or `Denied` receipt records about the custody epoch: the
/// schedule the request bound (so the request hash re-derives from receipt
/// fields alone) and, under a policy with a custody epoch, every trustee on
/// the roster — the people the operator must tell, over their precommitted
/// channels, that a grant is pending. The kernel sends nothing; the list is
/// the recorded duty, not a delivery record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustodyTerms {
    /// Always [`CUSTODY_TERMS_VERSION`].
    pub version: u32,
    /// The schedule the request carried (and the trustees signed).
    pub schedule: UnsealSchedule,
    /// Every trustee of the deciding policy, in roster order; empty when the
    /// policy defined no custody epoch (the request was then denied).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_trustees: Vec<TrusteeId>,
}

/// The custody terms `authorize` records for `request` decided under
/// `policy`: `None` when the request carries no schedule.
pub fn custody_terms_for(policy: &QuorumPolicy, request: &UnlockRequest) -> Option<CustodyTerms> {
    request.schedule.map(|schedule| CustodyTerms {
        version: CUSTODY_TERMS_VERSION,
        schedule,
        notify_trustees: if policy.custody_epoch.is_some() {
            policy.trustee_ids()
        } else {
            Vec::new()
        },
    })
}

/// Why `request`'s schedule does not fit `policy`, or `None` when it does.
/// Returns the distinct approvals the request needs alongside: the policy's
/// `n`, or its emergency threshold for the emergency profile.
pub fn schedule_mismatch(
    policy: &QuorumPolicy,
    request: &UnlockRequest,
) -> std::result::Result<usize, String> {
    match (&policy.custody_epoch, &request.schedule) {
        (None, None) => Ok(policy.n as usize),
        (None, Some(_)) => Err(
            "request carries a custody-epoch schedule but the quorum policy defines no custody \
             epoch"
                .to_string(),
        ),
        (Some(_), None) => Err(
            "the quorum policy has a custody epoch (cooling-off) and this request carries no \
             schedule — re-open it with `break_glass request` given the database key, so the \
             tool reads the policy and binds the not-before time (or --emergency)"
                .to_string(),
        ),
        (Some(epoch), Some(UnsealSchedule::Delayed { not_before_s })) => {
            let expected = epoch.not_before_for(request.time_bucket);
            if *not_before_s == expected {
                Ok(policy.n as usize)
            } else {
                Err(format!(
                    "request not-before {} does not match the policy's cooling-off ({}s after \
                     the request window, i.e. {})",
                    not_before_s, epoch.delay_s, expected
                ))
            }
        }
        (Some(epoch), Some(UnsealSchedule::Emergency { threshold })) => {
            match epoch.emergency_threshold {
                Some(e) if e == *threshold => Ok(e as usize),
                Some(e) => Err(format!(
                    "request names emergency threshold {} but the policy's is {}",
                    threshold, e
                )),
                None => Err(
                    "request asks for the emergency profile but the policy defines none"
                        .to_string(),
                ),
            }
        }
    }
}

/// Custody-epoch audit of a `Granted` receipt against the policy era it was
/// decided under, given the number of distinct valid approvals it carries:
/// a policy without a custody epoch grants no custody terms; one with it
/// grants only with the schedule its terms imply (the exact `not_before`, or
/// the emergency threshold met) and lists every trustee of the roster to
/// notify. Shared by the chain walks (`verify_receipt_quorum`) and the unseal
/// gate, so neither can accept a grant the other refuses.
pub fn verify_custody_terms(
    policy: &QuorumPolicy,
    receipt: &BreakGlassReceipt,
    valid_approvals: usize,
) -> Result<()> {
    if !matches!(receipt.outcome, BreakGlassOutcome::Granted) {
        return Ok(());
    }
    let Some(epoch) = &policy.custody_epoch else {
        if receipt.custody_terms.is_some() {
            return Err(anyhow!(
                "Granted receipt carries custody-epoch terms its policy era does not define"
            ));
        }
        return Ok(());
    };
    let Some(terms) = &receipt.custody_terms else {
        return Err(anyhow!(
            "Granted receipt carries no custody-epoch terms, but its policy era has a \
             cooling-off — a grant under that policy is delayed or emergency, never neither"
        ));
    };
    if terms.version != CUSTODY_TERMS_VERSION {
        return Err(anyhow!(
            "custody terms version {} is not supported",
            terms.version
        ));
    }
    if terms.notify_trustees != policy.trustee_ids() {
        return Err(anyhow!(
            "Granted receipt's notification list is not its policy era's full roster — every \
             trustee, signer or not, is to be told"
        ));
    }
    match terms.schedule {
        UnsealSchedule::Delayed { not_before_s } => {
            let Some(bucket) = receipt.request_bucket else {
                return Err(anyhow!(
                    "delayed grant records no request bucket to derive its not-before from"
                ));
            };
            if not_before_s != epoch.not_before_for(bucket) {
                return Err(anyhow!(
                    "delayed grant's not-before {} is not its policy era's cooling-off after the \
                     request window ({})",
                    not_before_s,
                    epoch.not_before_for(bucket)
                ));
            }
        }
        UnsealSchedule::Emergency { threshold } => {
            if epoch.emergency_threshold != Some(threshold) {
                return Err(anyhow!(
                    "emergency grant names threshold {} but its policy era's emergency threshold \
                     is {:?}",
                    threshold,
                    epoch.emergency_threshold
                ));
            }
            if valid_approvals < threshold as usize {
                return Err(anyhow!(
                    "emergency grant carries only {} of the required {} distinct trustee \
                     approvals — the emergency profile skips the delay only at its higher \
                     threshold",
                    valid_approvals,
                    threshold
                ));
            }
        }
    }
    Ok(())
}

/// Sign one trustee's veto of the `Granted` receipt whose chain entry hash is
/// `grant_entry_hash`, under `DOMAIN_BREAK_GLASS_VETO`.
pub fn sign_veto(signing_key: &SigningKey, grant_entry_hash: &[u8; 32]) -> [u8; 64] {
    sign_ed25519_only(DOMAIN_BREAK_GLASS_VETO, signing_key, grant_entry_hash)
}

/// Verify a veto signature against a trustee public key: Ed25519 under
/// `DOMAIN_BREAK_GLASS_VETO` over the grant's entry hash. False on a
/// malformed key, a wrong-length signature, or a signature minted under any
/// other domain (an approval is never a veto).
pub fn verify_veto(public_key: &[u8; 32], grant_entry_hash: &[u8; 32], signature: &[u8]) -> bool {
    let Ok(verifying_key) = crate::crypto::signatures::verifying_key_strict(public_key) else {
        return false;
    };
    let Ok(sig_array) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    verify_ed25519_only(
        DOMAIN_BREAK_GLASS_VETO,
        &verifying_key,
        grant_entry_hash,
        &sig_array,
    )
    .is_ok()
}

/// Format string of a trustee's veto file (`break_glass veto`).
pub const VETO_FILE_FORMAT: &str = "securacv-break-glass-veto:v1";

/// The file a trustee writes with `break_glass veto` and the operator hands
/// to `break_glass record-veto`. Frozen shape (golden-byte test below): the
/// format string, the grant's entry hash (hex), the trustee id, and the
/// Ed25519 signature (hex) under `DOMAIN_BREAK_GLASS_VETO`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VetoFile {
    pub format: String,
    pub grant_entry_hash: String,
    pub trustee: String,
    pub signature: String,
}

/// A parsed, shape-checked veto: what `Kernel::record_veto` verifies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Veto {
    pub grant_entry_hash: [u8; 32],
    pub trustee: TrusteeId,
    pub signature: [u8; 64],
}

impl Veto {
    /// Sign a veto of `grant_entry_hash` as `trustee`.
    pub fn signed(trustee: TrusteeId, grant_entry_hash: [u8; 32], key: &SigningKey) -> Self {
        Self {
            grant_entry_hash,
            trustee,
            signature: sign_veto(key, &grant_entry_hash),
        }
    }

    /// The file form.
    pub fn to_file(&self) -> VetoFile {
        VetoFile {
            format: VETO_FILE_FORMAT.to_string(),
            grant_entry_hash: hex::encode(self.grant_entry_hash),
            trustee: self.trustee.0.clone(),
            signature: hex::encode(self.signature),
        }
    }
}

impl VetoFile {
    /// Parse and shape-check (format, hex lengths, non-empty id). The
    /// signature itself is verified by the kernel against the pinned key.
    pub fn into_veto(self) -> Result<Veto> {
        if self.format != VETO_FILE_FORMAT {
            return Err(anyhow!(
                "unrecognized veto file format '{}' (expected {})",
                self.format,
                VETO_FILE_FORMAT
            ));
        }
        let trustee = TrusteeId::new(&self.trustee);
        if trustee.0.is_empty() {
            return Err(anyhow!("veto file names no trustee"));
        }
        check_text_field("trustee id", &trustee.0)?;
        Ok(Veto {
            grant_entry_hash: parse_hex32(&self.grant_entry_hash, "grant_entry_hash")?,
            trustee,
            signature: parse_hex64(&self.signature, "signature")?,
        })
    }
}

/// `(redemption entry hash, plaintext commitment, recipient commitment)`
/// of an `Unsealed` row ([`BreakGlassReceipt::unsealed_record`]).
pub type UnsealedRecord = ([u8; 32], [u8; 32], Option<[u8; 32]>);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BreakGlassReceipt {
    pub vault_envelope_id: String,
    pub request_hash: [u8; 32],
    pub ruleset_hash: [u8; 32],
    pub time_bucket: TimeBucket,
    pub trustees_used: Vec<TrusteeId>,
    #[serde(default = "empty_approvals_commitment")]
    pub approvals_commitment: [u8; 32],
    /// Commitment to the quorum policy that was in force when this receipt was
    /// authorized (`QuorumPolicy::commitment`). Lets an audit re-derive a
    /// historical `Granted` receipt against ITS policy era instead of the
    /// mutable current policy row: a later, legitimate policy rotation (raised
    /// threshold, changed trustee set) must not turn an already-valid receipt
    /// into a false tamper alarm. Defaults to all-zero for receipts written
    /// before this field existed (treated as "current-policy era").
    #[serde(default = "zero_policy_commitment")]
    pub policy_commitment: [u8; 32],
    pub outcome: BreakGlassOutcome,
    /// §3.6: the request's free-text narrative, recorded so the receipt —
    /// not anyone's memory — answers "why". `None` on receipts written
    /// before the field existed.
    #[serde(default)]
    pub purpose: Option<String>,
    /// §3.6 operator context as presented (and trustee-consented, when the
    /// request carried it — the request hash binds it).
    #[serde(default)]
    pub context: Option<OperatorContext>,
    /// The bucket the REQUEST was opened in (the receipt's own `time_bucket`
    /// is the authorization bucket; for an expired-window denial the two
    /// differ). Recorded so `request_hash` can be re-derived from receipt
    /// fields alone at audit time.
    #[serde(default)]
    pub request_bucket: Option<TimeBucket>,
    /// Custody-epoch terms (spec/quorum_unseal_v2.md §3.5): present on a
    /// `Granted` or `Denied` receipt whose request carried a schedule, absent
    /// on every other row and on every receipt written before the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_terms: Option<CustodyTerms>,
}

fn zero_policy_commitment() -> [u8; 32] {
    [0u8; 32]
}

/// Render a bucket instant for human review at the granularity receipts
/// carry — minute precision, never seconds (display only; never part of any
/// hashed or signed material).
fn bucket_utc_label(bucket: TimeBucket) -> String {
    let (y, m, d, hh, mm, _ss) = crate::epoch_civil_utc(bucket.start_epoch_s);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC ({}s window)",
        y, m, d, hh, mm, bucket.size_s
    )
}

impl BreakGlassReceipt {
    /// The redemption row for `token`, built from the `Granted` receipt it
    /// was minted from (`granted`, whose chain hash is `granted_entry_hash`).
    /// Appended to the receipt chain at the unseal gate, after the nonce is
    /// burned and before any cleartext exists. Refuses a receipt that is not
    /// `Granted`, or a token that does not point at it: the row must restate
    /// the grant it redeems, so an audit can re-join the two by hash alone.
    ///
    /// The row's `time_bucket` is the token's own bucket, which is the
    /// grant's bucket (a token is only redeemable inside the bucket it was
    /// minted in), so a redemption row stamped outside its grant's bucket is
    /// a forgery, not history. It names no trustee and carries no approvals:
    /// consent was given once, on the grant.
    pub fn redemption_of(
        granted: &BreakGlassReceipt,
        granted_entry_hash: [u8; 32],
        token: &BreakGlassToken,
    ) -> Result<Self> {
        if !matches!(granted.outcome, BreakGlassOutcome::Granted) {
            return Err(anyhow!(
                "cannot record a redemption of a receipt that is not Granted"
            ));
        }
        if token.receipt_entry_hash() != granted_entry_hash {
            return Err(anyhow!(
                "token points at receipt {} but the redemption names receipt {}",
                hex::encode(token.receipt_entry_hash()),
                hex::encode(granted_entry_hash)
            ));
        }
        if token.vault_envelope_id() != granted.vault_envelope_id
            || token.ruleset_hash() != granted.ruleset_hash
        {
            return Err(anyhow!(
                "token envelope/ruleset do not match the Granted receipt it points at"
            ));
        }
        if token.token_nonce() == [0u8; 32] {
            return Err(anyhow!("break-glass token nonce invalid"));
        }
        if token.expires_bucket() != granted.redemption_bucket() {
            return Err(anyhow!(
                "token bucket is not its Granted receipt's redemption bucket (the grant's own \
                 bucket, or the bucket at its not-before under a cooling-off)"
            ));
        }
        Ok(Self {
            vault_envelope_id: granted.vault_envelope_id.clone(),
            request_hash: granted.request_hash,
            ruleset_hash: granted.ruleset_hash,
            time_bucket: token.expires_bucket(),
            trustees_used: vec![],
            approvals_commitment: empty_approvals_commitment(),
            policy_commitment: granted.policy_commitment,
            outcome: BreakGlassOutcome::TokenRedeemed {
                nonce: token.token_nonce(),
                receipt_entry_hash: granted_entry_hash,
            },
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        })
    }

    /// The `Unsealed` row completing `redemption` (whose chain hash is
    /// `redemption_entry_hash`): it restates the redemption's envelope,
    /// request hash, ruleset, policy commitment and bucket (no new clock
    /// read), names no trustee and carries no approvals. Refuses a receipt
    /// that is not a token redemption, and the redemption of an
    /// `export:events` token (exports are receipted in the export chain).
    pub fn unsealed_of(
        redemption: &BreakGlassReceipt,
        redemption_entry_hash: [u8; 32],
        plaintext_commitment: [u8; 32],
        recipient_commitment: Option<[u8; 32]>,
    ) -> Result<Self> {
        if !matches!(redemption.outcome, BreakGlassOutcome::TokenRedeemed { .. }) {
            return Err(anyhow!(
                "cannot record an unseal of a receipt that is not a token redemption"
            ));
        }
        if redemption.vault_envelope_id == crate::EXPORT_EVENTS_ENVELOPE_ID {
            return Err(anyhow!(
                "an export:events redemption is not an unseal — exports are receipted in the \
                 export chain"
            ));
        }
        Ok(Self {
            vault_envelope_id: redemption.vault_envelope_id.clone(),
            request_hash: redemption.request_hash,
            ruleset_hash: redemption.ruleset_hash,
            time_bucket: redemption.time_bucket,
            trustees_used: vec![],
            approvals_commitment: empty_approvals_commitment(),
            policy_commitment: redemption.policy_commitment,
            outcome: BreakGlassOutcome::Unsealed {
                redemption_entry_hash,
                plaintext_commitment,
                recipient_commitment,
            },
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        })
    }

    /// The veto row for `granted` (chain hash `granted_entry_hash`) signed by
    /// `veto.trustee`, recorded in `now_bucket`. Restates the grant's
    /// envelope, ruleset, request hash and policy commitment, carries no
    /// approvals and names no trustee in `trustees_used` (the vetoing trustee
    /// and signature live in the outcome). Refuses a receipt that is not
    /// `Granted` or a veto naming another grant. The signature is verified by
    /// the caller (`Kernel::record_veto`) against the grant's policy roster.
    pub fn veto_of(
        granted: &BreakGlassReceipt,
        granted_entry_hash: [u8; 32],
        veto: &Veto,
        after_redemption: bool,
        now_bucket: TimeBucket,
    ) -> Result<Self> {
        if !matches!(granted.outcome, BreakGlassOutcome::Granted) {
            return Err(anyhow!("only a Granted receipt can be vetoed"));
        }
        if veto.grant_entry_hash != granted_entry_hash {
            return Err(anyhow!(
                "veto names receipt {} but the row would name receipt {}",
                hex::encode(veto.grant_entry_hash),
                hex::encode(granted_entry_hash)
            ));
        }
        Ok(Self {
            vault_envelope_id: granted.vault_envelope_id.clone(),
            request_hash: granted.request_hash,
            ruleset_hash: granted.ruleset_hash,
            time_bucket: now_bucket,
            trustees_used: vec![],
            approvals_commitment: empty_approvals_commitment(),
            policy_commitment: granted.policy_commitment,
            outcome: BreakGlassOutcome::Vetoed {
                receipt_entry_hash: granted_entry_hash,
                trustee: veto.trustee.clone(),
                signature: veto.signature.to_vec(),
                after_redemption,
            },
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        })
    }

    /// The bucket this grant's token redeems in: the bucket starting at the
    /// custody-epoch `not_before` for a delayed grant, else the grant's own
    /// bucket (the pre-epoch rule, and the emergency profile's). The width
    /// never changes; under a cooling-off the window moves, it does not widen.
    pub fn redemption_bucket(&self) -> TimeBucket {
        match self.custody_terms.as_ref().map(|c| c.schedule) {
            Some(UnsealSchedule::Delayed { not_before_s }) => TimeBucket {
                start_epoch_s: not_before_s,
                size_s: self.time_bucket.size_s,
            },
            _ => self.time_bucket,
        }
    }

    /// The custody-epoch `not_before` (epoch seconds) of a delayed grant.
    pub fn not_before_s(&self) -> Option<u64> {
        match self.custody_terms.as_ref().map(|c| c.schedule) {
            Some(UnsealSchedule::Delayed { not_before_s }) => Some(not_before_s),
            _ => None,
        }
    }

    /// Whether this receipt records the emergency profile.
    pub fn is_emergency(&self) -> bool {
        matches!(
            self.custody_terms.as_ref().map(|c| c.schedule),
            Some(UnsealSchedule::Emergency { .. })
        )
    }

    /// `(grant entry hash, vetoing trustee, signature, after redemption)`
    /// when this row records a veto.
    pub fn veto_record(&self) -> Option<([u8; 32], &TrusteeId, &[u8], bool)> {
        match &self.outcome {
            BreakGlassOutcome::Vetoed {
                receipt_entry_hash,
                trustee,
                signature,
                after_redemption,
            } => Some((
                *receipt_entry_hash,
                trustee,
                signature.as_slice(),
                *after_redemption,
            )),
            _ => None,
        }
    }

    /// `(redemption hash, plaintext commitment, recipient commitment)` when
    /// this row records an unseal.
    pub fn unsealed_record(&self) -> Option<UnsealedRecord> {
        match &self.outcome {
            BreakGlassOutcome::Unsealed {
                redemption_entry_hash,
                plaintext_commitment,
                recipient_commitment,
            } => Some((
                *redemption_entry_hash,
                *plaintext_commitment,
                *recipient_commitment,
            )),
            _ => None,
        }
    }

    /// `(nonce, granted receipt hash)` when this row records a redemption.
    pub fn redeemed_token(&self) -> Option<([u8; 32], [u8; 32])> {
        match &self.outcome {
            BreakGlassOutcome::TokenRedeemed {
                nonce,
                receipt_entry_hash,
            } => Some((*nonce, *receipt_entry_hash)),
            _ => None,
        }
    }

    /// §3.6 binding audit: when this receipt records its request's context
    /// (purpose + request bucket, optionally operator context), re-derive
    /// the request hash from those recorded fields and require it to equal
    /// the stored `request_hash` — the exact hash every trustee approval
    /// signs. `Ok(true)` when the context is recorded and binds; `Ok(false)`
    /// for a pre-§3.6 receipt that recorded nothing (nothing to bind — the
    /// chain hash and device signature remain its tamper evidence); `Err`
    /// when the recorded context does not re-derive the consented hash, or
    /// is only partially recorded.
    pub fn verify_context_binding(&self) -> Result<bool> {
        let (purpose, bucket) = match (&self.purpose, self.request_bucket) {
            (Some(purpose), Some(bucket)) => (purpose, bucket),
            (None, None) if self.context.is_none() && self.custody_terms.is_none() => {
                return Ok(false)
            }
            _ => {
                return Err(anyhow!(
                    "receipt records a partial request context — purpose, operator context, \
                     and request bucket travel together or not at all"
                ))
            }
        };
        if let Some(context) = &self.context {
            context.check_shape()?;
        }
        let mut request = UnlockRequest::from_recorded(
            &self.vault_envelope_id,
            self.ruleset_hash,
            purpose,
            bucket,
            self.context.clone(),
        );
        request.schedule = self.custody_terms.as_ref().map(|terms| terms.schedule);
        if request.request_hash() != self.request_hash {
            return Err(anyhow!(
                "recorded request context does not re-derive the receipt's request hash — \
                 the purpose/operator context on file is not what the trustees consented to"
            ));
        }
        Ok(true)
    }

    /// Deterministic human-readable rendering — the 21 CFR 11.50 triad for
    /// every signature this receipt represents: printed name, UTC time, and
    /// the meaning each signing carries. A pure function of the receipt's
    /// fields (display only; never hashed or signed), so two tools rendering
    /// the same receipt print the same record.
    pub fn render_human(&self) -> String {
        let mut out = String::new();
        // Every string below is display_safe'd: this build refuses control
        // and text-direction characters at construction, but a row written
        // by another build must still render as one line per field.
        out.push_str(&format!(
            "Disclosure record — vault envelope {}\n",
            display_safe(&self.vault_envelope_id)
        ));
        match &self.outcome {
            BreakGlassOutcome::Granted => match self.custody_terms.as_ref().map(|c| c.schedule) {
                Some(UnsealSchedule::Emergency { threshold }) => out.push_str(&format!(
                    "  Outcome: GRANTED UNDER THE EMERGENCY PROFILE at {} — no cooling-off; \
                     the policy's higher emergency threshold ({} distinct trustee consents) \
                     applied instead\n",
                    bucket_utc_label(self.time_bucket),
                    threshold
                )),
                Some(UnsealSchedule::Delayed { .. }) => out.push_str(&format!(
                    "  Outcome: GRANTED at {} — cooling-off: redeemable only during {}, not \
                     before; any one trustee may veto it\n",
                    bucket_utc_label(self.time_bucket),
                    bucket_utc_label(self.redemption_bucket())
                )),
                None => out.push_str(&format!(
                    "  Outcome: GRANTED at {}\n",
                    bucket_utc_label(self.time_bucket)
                )),
            },
            BreakGlassOutcome::Denied { reason } => out.push_str(&format!(
                "  Outcome: DENIED at {} — {}\n",
                bucket_utc_label(self.time_bucket),
                display_safe(reason)
            )),
            BreakGlassOutcome::TokenRedeemed {
                nonce,
                receipt_entry_hash,
            } => out.push_str(&format!(
                "  Outcome: TOKEN REDEEMED at {} — nonce {} of grant {}\n",
                bucket_utc_label(self.time_bucket),
                hex::encode(nonce),
                hex::encode(receipt_entry_hash)
            )),
            BreakGlassOutcome::Unsealed {
                redemption_entry_hash,
                recipient_commitment,
                ..
            } => out.push_str(&format!(
                "  Outcome: UNSEALED at {} — redemption {}; plaintext committed (salted; opened \
                 only by the handoff sidecar){}\n",
                bucket_utc_label(self.time_bucket),
                hex::encode(redemption_entry_hash),
                if recipient_commitment.is_some() {
                    "; recipient committed — declared by the operator, not verified"
                } else {
                    ""
                }
            )),
            BreakGlassOutcome::Vetoed {
                receipt_entry_hash,
                trustee,
                after_redemption,
                ..
            } => out.push_str(&format!(
                "  Outcome: VETOED at {} — grant {} stopped by trustee {}{}\n",
                bucket_utc_label(self.time_bucket),
                hex::encode(receipt_entry_hash),
                display_safe(&trustee.0),
                if *after_redemption {
                    " (recorded AFTER the token was redeemed: the veto changes nothing — the \
                     cleartext was already released)"
                } else {
                    "; its token is refused at the unseal gate for good"
                }
            )),
        }
        if let Some(terms) = &self.custody_terms {
            if !terms.notify_trustees.is_empty() {
                let names: Vec<String> = terms
                    .notify_trustees
                    .iter()
                    .map(|t| display_safe(&t.0))
                    .collect();
                out.push_str(&format!(
                    "  Trustees to notify (all of them; the device sends nothing — the operator \
                     delivers it over each trustee's precommitted channel): {}\n",
                    names.join(", ")
                ));
            }
        }
        match &self.context {
            Some(ctx) => {
                let vocabulary_note = if REASON_CODES.contains(&ctx.reason_code.as_str()) {
                    ""
                } else {
                    " (not in this build's reason vocabulary)"
                };
                out.push_str(&format!(
                    "  Requested by: {} — reason code: {}{}\n",
                    display_safe(&ctx.requester_name),
                    display_safe(&ctx.reason_code),
                    vocabulary_note
                ));
                if let Some(case_ref) = &ctx.case_ref {
                    out.push_str(&format!("  Case reference: {}\n", display_safe(case_ref)));
                }
                if let Some(key) = &ctx.requester_key {
                    out.push_str(&format!(
                        "  Requester key (claimed, consent-bound): {}\n",
                        display_safe(key)
                    ));
                }
            }
            None => out.push_str(
                "  Requested by: (operator context not recorded — the requesting client did \
                 not supply the §3.6 fields)\n",
            ),
        }
        if let Some(purpose) = &self.purpose {
            out.push_str(&format!("  Stated purpose: {}\n", display_safe(purpose)));
        }
        out.push_str("  Signatures and their meaning:\n");
        let trustee_bucket = self.request_bucket.unwrap_or(self.time_bucket);
        for trustee in &self.trustees_used {
            out.push_str(&format!(
                "    - {}: signed approval of this request as trustee (one of the n-of-m \
                 quorum consents), during {}\n",
                display_safe(&trustee.0),
                bucket_utc_label(trustee_bucket)
            ));
        }
        if let BreakGlassOutcome::Vetoed { trustee, .. } = &self.outcome {
            out.push_str(&format!(
                "    - {}: signed a veto of the grant as trustee (one trustee suffices to stop \
                 an unseal), recorded during {}\n",
                display_safe(&trustee.0),
                bucket_utc_label(self.time_bucket)
            ));
        } else if self.trustees_used.is_empty() {
            out.push_str("    - (no valid trustee approvals were counted)\n");
        }
        out.push_str(&format!(
            "    - device key: sealed this outcome into the hash-chained receipt ledger, \
             during {}\n",
            bucket_utc_label(self.time_bucket)
        ));
        out
    }
}

#[derive(Clone, Debug)]
pub struct BreakGlassToken {
    token_nonce: [u8; 32],
    expires_bucket: TimeBucket,
    vault_envelope_id: String,
    ruleset_hash: [u8; 32],
    receipt_entry_hash: [u8; 32],
    device_signature: [u8; 64],
    consumed: bool,
}

impl BreakGlassToken {
    pub fn token_nonce(&self) -> [u8; 32] {
        self.token_nonce
    }

    pub fn expires_bucket(&self) -> TimeBucket {
        self.expires_bucket
    }

    pub fn vault_envelope_id(&self) -> &str {
        &self.vault_envelope_id
    }

    pub fn ruleset_hash(&self) -> [u8; 32] {
        self.ruleset_hash
    }

    pub fn receipt_entry_hash(&self) -> [u8; 32] {
        self.receipt_entry_hash
    }

    pub fn device_signature(&self) -> [u8; 64] {
        self.device_signature
    }

    pub fn attach_receipt_signature(
        &mut self,
        receipt_entry_hash: [u8; 32],
        signing_key: &SigningKey,
    ) -> Result<()> {
        if receipt_entry_hash == [0u8; 32] {
            return Err(anyhow!("break-glass receipt hash cannot be zero"));
        }
        self.receipt_entry_hash = receipt_entry_hash;
        let signing_hash = token_signing_hash(
            self.token_nonce,
            &self.vault_envelope_id,
            self.ruleset_hash,
            self.expires_bucket,
            self.receipt_entry_hash,
        );
        self.device_signature =
            sign_ed25519_only(DOMAIN_BREAK_GLASS_TOKEN, signing_key, &signing_hash);
        Ok(())
    }

    pub fn verify_signature(&self, verifying_key: &VerifyingKey) -> Result<()> {
        if self.receipt_entry_hash == [0u8; 32] {
            return Err(anyhow!("break-glass receipt hash missing"));
        }
        if self.device_signature == [0u8; 64] {
            return Err(anyhow!("break-glass token signature missing"));
        }
        let signing_hash = token_signing_hash(
            self.token_nonce,
            &self.vault_envelope_id,
            self.ruleset_hash,
            self.expires_bucket,
            self.receipt_entry_hash,
        );
        verify_ed25519_only(
            DOMAIN_BREAK_GLASS_TOKEN,
            verifying_key,
            &signing_hash,
            &self.device_signature,
        )
    }

    #[cfg(test)]
    pub fn test_token() -> Self {
        Self {
            token_nonce: [0u8; 32],
            expires_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
            vault_envelope_id: "test-envelope".to_string(),
            ruleset_hash: [0u8; 32],
            receipt_entry_hash: [0u8; 32],
            device_signature: [0u8; 64],
            consumed: false,
        }
    }

    #[cfg(test)]
    pub fn test_token_with(
        token_nonce: [u8; 32],
        expires_bucket: TimeBucket,
        vault_envelope_id: impl Into<String>,
        ruleset_hash: [u8; 32],
    ) -> Self {
        Self {
            token_nonce,
            expires_bucket,
            vault_envelope_id: vault_envelope_id.into(),
            ruleset_hash,
            receipt_entry_hash: [0u8; 32],
            device_signature: [0u8; 64],
            consumed: false,
        }
    }

    pub fn consume(&mut self) -> Result<()> {
        if self.consumed {
            return Err(anyhow!("break-glass token already consumed"));
        }
        self.consumed = true;
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BreakGlassTokenFile {
    pub token_nonce: String,
    pub expires_bucket: TimeBucket,
    pub vault_envelope_id: String,
    pub ruleset_hash: String,
    pub receipt_entry_hash: String,
    pub device_signature: String,
}

impl BreakGlassTokenFile {
    pub fn from_token(token: &BreakGlassToken) -> Result<Self> {
        if token.receipt_entry_hash() == [0u8; 32] {
            return Err(anyhow!("break-glass token missing receipt hash"));
        }
        if token.device_signature() == [0u8; 64] {
            return Err(anyhow!("break-glass token missing device signature"));
        }
        Ok(Self {
            token_nonce: hex::encode(token.token_nonce()),
            expires_bucket: token.expires_bucket(),
            vault_envelope_id: token.vault_envelope_id().to_string(),
            ruleset_hash: hex::encode(token.ruleset_hash()),
            receipt_entry_hash: hex::encode(token.receipt_entry_hash()),
            device_signature: hex::encode(token.device_signature()),
        })
    }

    pub fn into_token(self) -> Result<BreakGlassToken> {
        if self.vault_envelope_id.trim().is_empty() {
            return Err(anyhow!("token file missing vault envelope id"));
        }
        let token_nonce = parse_hex32(&self.token_nonce, "token_nonce")?;
        if token_nonce == [0u8; 32] {
            return Err(anyhow!("token nonce cannot be zero"));
        }
        let ruleset_hash = parse_hex32(&self.ruleset_hash, "ruleset_hash")?;
        let receipt_entry_hash = parse_hex32(&self.receipt_entry_hash, "receipt_entry_hash")?;
        if receipt_entry_hash == [0u8; 32] {
            return Err(anyhow!("receipt_entry_hash cannot be zero"));
        }
        let device_signature = parse_hex64(&self.device_signature, "device_signature")?;
        if device_signature == [0u8; 64] {
            return Err(anyhow!("device_signature cannot be zero"));
        }
        Ok(BreakGlassToken {
            token_nonce,
            expires_bucket: self.expires_bucket,
            vault_envelope_id: self.vault_envelope_id,
            ruleset_hash,
            receipt_entry_hash,
            device_signature,
            consumed: false,
        })
    }
}

fn parse_hex32(value: &str, label: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(value.trim()).map_err(|e| anyhow!("invalid {}: {}", label, e))?;
    // A fallible conversion, not a zeroed buffer filled afterwards: the
    // parsed value (a nonce, a hash) is never a constant at any point.
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
        anyhow!(
            "invalid {} length: expected 32 bytes, got {}",
            label,
            bytes.len()
        )
    })
}

fn parse_hex64(value: &str, label: &str) -> Result<[u8; 64]> {
    let bytes = hex::decode(value.trim()).map_err(|e| anyhow!("invalid {}: {}", label, e))?;
    <[u8; 64]>::try_from(bytes.as_slice()).map_err(|_| {
        anyhow!(
            "invalid {} length: expected 64 bytes, got {}",
            label,
            bytes.len()
        )
    })
}

fn token_signing_hash(
    token_nonce: [u8; 32],
    vault_envelope_id: &str,
    ruleset_hash: [u8; 32],
    expires_bucket: TimeBucket,
    receipt_entry_hash: [u8; 32],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(token_nonce);
    hasher.update(expires_bucket.start_epoch_s.to_le_bytes());
    hasher.update(expires_bucket.size_s.to_le_bytes());
    let envelope_bytes = vault_envelope_id.as_bytes();
    hasher.update((envelope_bytes.len() as u32).to_le_bytes());
    hasher.update(envelope_bytes);
    hasher.update(ruleset_hash);
    hasher.update(receipt_entry_hash);
    hasher.finalize().into()
}

pub struct BreakGlass;

impl BreakGlass {
    pub fn authorize(
        policy: &QuorumPolicy,
        request: &UnlockRequest,
        approvals: &[Approval],
        now_bucket: TimeBucket,
    ) -> (Result<BreakGlassToken>, BreakGlassReceipt) {
        // A denial before any approval is examined: no trustee is "used", but the
        // receipt still commits to what was presented over this request's hash
        // (`recorded_approvals`) — an approval over another hash is no evidence
        // about this request and is neither committed nor stored.
        let denied = |reason: String| {
            let request_hash = request.request_hash();
            let receipt = BreakGlassReceipt {
                vault_envelope_id: request.vault_envelope_id.clone(),
                request_hash,
                ruleset_hash: request.ruleset_hash,
                time_bucket: now_bucket,
                trustees_used: vec![],
                approvals_commitment: approvals_commitment(&recorded_approvals(
                    &request_hash,
                    approvals,
                )),
                policy_commitment: policy.commitment(),
                outcome: BreakGlassOutcome::Denied {
                    reason: reason.clone(),
                },
                purpose: Some(request.purpose.clone()),
                context: request.context.clone(),
                request_bucket: Some(request.time_bucket),
                custody_terms: custody_terms_for(policy, request),
            };
            (Err(anyhow!(reason)), receipt)
        };

        // Validate approval count to prevent DoS via excessive approval processing
        if approvals.len() > MAX_APPROVALS {
            return denied(format!(
                "approval count {} exceeds maximum {}",
                approvals.len(),
                MAX_APPROVALS
            ));
        }

        // Trustees sign a request hash that binds the bucket the request was opened in,
        // and the CLI tells them that is the only window it redeems in. Without this
        // check a request left open in a served session could spend approvals collected
        // in bucket T at any later time, minting a token stamped with whatever "now" is.
        if request.time_bucket != now_bucket {
            return denied(format!(
                "request time window expired: opened in bucket {}+{}s, now {}+{}s",
                request.time_bucket.start_epoch_s,
                request.time_bucket.size_s,
                now_bucket.start_epoch_s,
                now_bucket.size_s
            ));
        }

        let mut trustees_used = Vec::new();
        let mut unknown_trustees = std::collections::BTreeSet::new();
        let request_hash = request.request_hash();
        let mut approved = std::collections::HashSet::new();

        for approval in approvals {
            if approval.request_hash != request_hash {
                continue;
            }
            let Some(trustee) = policy
                .trustees
                .iter()
                .find(|t| t.id.0 == approval.trustee.0)
            else {
                unknown_trustees.insert(approval.trustee.0.clone());
                continue;
            };
            // Domain-separated: rejects a signature that only verifies over
            // the bare request hash or under any other context's domain.
            if !verify_approval(&trustee.public_key, &request_hash, &approval.signature) {
                continue;
            }
            if approved.insert(approval.trustee.0.clone()) {
                trustees_used.push(approval.trustee.clone());
            }
        }

        // Custody epoch: the schedule the trustees signed must be the one
        // the policy implies, and it sets the bar — `n`, or the emergency
        // threshold for the emergency profile (speed costs consensus).
        let required = schedule_mismatch(policy, request);
        let outcome = if !unknown_trustees.is_empty() {
            BreakGlassOutcome::Denied {
                reason: format!(
                    "unrecognized trustee approvals: {}",
                    unknown_trustees
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        } else {
            match required {
                Err(reason) => BreakGlassOutcome::Denied { reason },
                // The n-of-m floor always holds; the emergency profile only
                // raises it (`required` is n, or the emergency threshold > n).
                Ok(required)
                    if trustees_used.len() >= policy.n as usize
                        && trustees_used.len() >= required =>
                {
                    BreakGlassOutcome::Granted
                }
                Ok(required) => BreakGlassOutcome::Denied {
                    reason: format!(
                        "insufficient approvals: {}/{}{}",
                        trustees_used.len(),
                        required,
                        if request
                            .schedule
                            .is_some_and(|s| matches!(s, UnsealSchedule::Emergency { .. }))
                        {
                            " (emergency profile)"
                        } else {
                            ""
                        }
                    ),
                },
            }
        };

        // The receipt commits to the approvals it records: those over this
        // request's hash, the same set `Kernel::append_break_glass_receipt`
        // stores. A stale approval over another hash was skipped above and is
        // no evidence about this request.
        let approvals_commitment =
            approvals_commitment(&recorded_approvals(&request_hash, approvals));
        let receipt = BreakGlassReceipt {
            vault_envelope_id: request.vault_envelope_id.clone(),
            request_hash,
            ruleset_hash: request.ruleset_hash,
            time_bucket: now_bucket,
            trustees_used: trustees_used.clone(),
            approvals_commitment,
            policy_commitment: policy.commitment(),
            outcome: outcome.clone(),
            purpose: Some(request.purpose.clone()),
            context: request.context.clone(),
            request_bucket: Some(request.time_bucket),
            custody_terms: custody_terms_for(policy, request),
        };
        let redemption_bucket = receipt.redemption_bucket();

        match outcome {
            BreakGlassOutcome::Granted => {
                // Minted straight from the OS RNG; never a zeroed array that
                // is filled afterwards, which a scanner reads as a constant.
                let nonce: [u8; 32] = rand::random();
                // A delayed grant's token lives in the one bucket at its
                // not-before; every other grant's in the authorization bucket.
                let token = BreakGlassToken {
                    token_nonce: nonce,
                    expires_bucket: redemption_bucket,
                    vault_envelope_id: request.vault_envelope_id.clone(),
                    ruleset_hash: request.ruleset_hash,
                    receipt_entry_hash: [0u8; 32],
                    device_signature: [0u8; 64],
                    consumed: false,
                };
                (Ok(token), receipt)
            }
            BreakGlassOutcome::Denied { reason } => (Err(anyhow!(reason)), receipt),
            // `authorize` never builds a redemption outcome; the variant is
            // written only by `Kernel::redeem_token_durably`.
            BreakGlassOutcome::TokenRedeemed { .. } => (
                Err(anyhow!("authorize cannot produce a redemption outcome")),
                receipt,
            ),
            BreakGlassOutcome::Unsealed { .. } => (
                Err(anyhow!("authorize cannot produce an unseal outcome")),
                receipt,
            ),
            BreakGlassOutcome::Vetoed { .. } => (
                Err(anyhow!("authorize cannot produce a veto outcome")),
                receipt,
            ),
        }
    }

    pub fn assert_token_valid(
        token: &BreakGlassToken,
        envelope_id: &str,
        expected_ruleset_hash: [u8; 32],
        now_bucket: TimeBucket,
        verifying_key: &VerifyingKey,
        receipt_lookup: impl FnOnce(&[u8; 32]) -> Result<BreakGlassOutcome>,
    ) -> Result<()> {
        if token.token_nonce() == [0u8; 32] {
            return Err(anyhow!("break-glass token nonce invalid"));
        }
        if token.consumed {
            return Err(anyhow!("break-glass token already consumed"));
        }
        if token.vault_envelope_id() != envelope_id {
            return Err(anyhow!("break-glass token envelope mismatch"));
        }
        if token.ruleset_hash() != expected_ruleset_hash {
            return Err(anyhow!("break-glass token ruleset mismatch"));
        }
        let expires_bucket = token.expires_bucket();
        if expires_bucket.start_epoch_s != now_bucket.start_epoch_s
            || expires_bucket.size_s != now_bucket.size_s
        {
            return Err(anyhow!("break-glass token expired"));
        }
        token.verify_signature(verifying_key)?;
        match receipt_lookup(&token.receipt_entry_hash())? {
            BreakGlassOutcome::Granted => Ok(()),
            BreakGlassOutcome::Denied { reason } => {
                Err(anyhow!("break-glass receipt not granted: {}", reason))
            }
            BreakGlassOutcome::TokenRedeemed { .. } => Err(anyhow!(
                "break-glass token points at a redemption record, not a grant"
            )),
            BreakGlassOutcome::Unsealed { .. } => Err(anyhow!(
                "break-glass token points at an unseal record, not a grant"
            )),
            BreakGlassOutcome::Vetoed { .. } => Err(anyhow!(
                "break-glass token points at a veto record, not a grant"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    #[test]
    fn authorize_refuses_a_request_outside_its_own_window() {
        let opened = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:1", [1u8; 32], "incident", opened).unwrap();
        let signing_key = SigningKey::from_bytes(&[1u8; 32]);
        let approval = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            sign_approval(&signing_key, &request.request_hash()).to_vec(),
        );
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: signing_key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();

        // The quorum is complete, but the request's window has rolled over.
        let later = TimeBucket {
            start_epoch_s: 600,
            size_s: 600,
        };
        let (result, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), later);
        assert!(result.is_err());
        assert!(receipt.trustees_used.is_empty());
        match &receipt.outcome {
            BreakGlassOutcome::Denied { reason } => {
                assert!(reason.contains("time window expired"), "{reason}")
            }
            _ => panic!("a stale request must be denied"),
        }
        // The denial still records the request's own context and window,
        // and that record re-derives the hash the approval signed.
        assert_eq!(receipt.purpose.as_deref(), Some("incident"));
        assert_eq!(receipt.request_bucket, Some(opened));
        assert_eq!(receipt.time_bucket, later);
        assert!(receipt.verify_context_binding().unwrap());
        assert!(
            verify_trustee_attribution(&policy, &receipt, std::slice::from_ref(&approval)).is_ok()
        );

        // Same approvals inside the window still grant.
        let (result, _) = BreakGlass::authorize(&policy, &request, &[approval], opened);
        assert!(result.is_ok());
    }

    fn granted_fixture() -> (QuorumPolicy, BreakGlassReceipt, BreakGlassToken) {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:1", [1u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[1u8; 32]);
        let approval = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            sign_approval(&signing_key, &request.request_hash()).to_vec(),
        );
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: signing_key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let (result, receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        let mut token = result.unwrap();
        let device_key = SigningKey::from_bytes(&[2u8; 32]);
        token
            .attach_receipt_signature([0xAAu8; 32], &device_key)
            .unwrap();
        (policy, receipt, token)
    }

    #[test]
    fn redemption_row_restates_its_grant_and_refuses_the_wrong_one() {
        let (policy, granted, token) = granted_fixture();
        let row = BreakGlassReceipt::redemption_of(&granted, [0xAAu8; 32], &token).unwrap();
        assert_eq!(
            row.redeemed_token(),
            Some((token.token_nonce(), [0xAAu8; 32]))
        );
        assert_eq!(row.vault_envelope_id, granted.vault_envelope_id);
        assert_eq!(row.request_hash, granted.request_hash);
        assert_eq!(row.ruleset_hash, granted.ruleset_hash);
        assert_eq!(row.policy_commitment, granted.policy_commitment);
        assert_eq!(row.time_bucket, token.expires_bucket());
        assert!(row.trustees_used.is_empty());
        assert_eq!(row.approvals_commitment, approvals_commitment(&[]));
        assert!(row.purpose.is_none() && row.context.is_none() && row.request_bucket.is_none());
        // It names nobody, so attribution holds with no approvals at all.
        assert!(verify_trustee_attribution(&policy, &row, &[]).is_ok());
        // The rendered record says what was spent and of which grant.
        let human = row.render_human();
        assert!(human.contains("TOKEN REDEEMED"), "{human}");
        assert!(human.contains(&hex::encode(token.token_nonce())), "{human}");
        // Serde round-trips the new variant like the other two.
        let json = serde_json::to_string(&row).unwrap();
        let back: BreakGlassReceipt = serde_json::from_str(&json).unwrap();
        assert_eq!(back.redeemed_token(), row.redeemed_token());

        // The hash the token points at must be the grant's.
        assert!(BreakGlassReceipt::redemption_of(&granted, [0xBBu8; 32], &token).is_err());
        // A denial has no token to redeem.
        let denied = BreakGlassReceipt {
            outcome: BreakGlassOutcome::Denied {
                reason: "no".to_string(),
            },
            ..granted.clone()
        };
        assert!(BreakGlassReceipt::redemption_of(&denied, [0xAAu8; 32], &token).is_err());
        // Nor can a redemption row be redeemed again.
        assert!(BreakGlassReceipt::redemption_of(&row, [0xAAu8; 32], &token).is_err());
        // A token for another envelope does not redeem this grant.
        let other = BreakGlassReceipt {
            vault_envelope_id: "vault:2".to_string(),
            ..granted.clone()
        };
        assert!(BreakGlassReceipt::redemption_of(&other, [0xAAu8; 32], &token).is_err());
    }

    #[test]
    fn gate_refuses_a_token_whose_receipt_is_a_redemption_row() {
        let (_policy, granted, token) = granted_fixture();
        let device_key = SigningKey::from_bytes(&[2u8; 32]);
        let row = BreakGlassReceipt::redemption_of(&granted, [0xAAu8; 32], &token).unwrap();
        let err = BreakGlass::assert_token_valid(
            &token,
            "vault:1",
            [1u8; 32],
            token.expires_bucket(),
            &device_key.verifying_key(),
            |_| Ok(row.outcome.clone()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("redemption record"), "{err}");
    }

    #[test]
    fn core_types_round_trip() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:1", [1u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[1u8; 32]);
        let signature = sign_approval(&signing_key, &request.request_hash());
        let approval = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            signature.to_vec(),
        );
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: signing_key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let (result, receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        assert!(result.is_ok());

        let json = serde_json::to_string(&receipt).unwrap();
        let round_trip: BreakGlassReceipt = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip.vault_envelope_id, "vault:1");
    }

    #[test]
    fn receipt_serialization_minimal() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let receipt = BreakGlassReceipt {
            vault_envelope_id: "vault:min".to_string(),
            request_hash: [0u8; 32],
            ruleset_hash: [1u8; 32],
            time_bucket: bucket,
            trustees_used: vec![],
            approvals_commitment: approvals_commitment(&[]),
            policy_commitment: [0u8; 32],
            outcome: BreakGlassOutcome::Denied {
                reason: "test".to_string(),
            },
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        };

        let json = serde_json::to_string(&receipt).unwrap();
        let round_trip: BreakGlassReceipt = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip.vault_envelope_id, "vault:min");
    }

    #[test]
    fn invalid_signature_does_not_count_toward_quorum() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:2", [2u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[3u8; 32]);
        let other_key = SigningKey::from_bytes(&[4u8; 32]);
        let signature = sign_approval(&other_key, &request.request_hash());
        let approval = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            signature.to_vec(),
        );
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: signing_key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let (result, receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        assert!(result.is_err());
        assert!(matches!(receipt.outcome, BreakGlassOutcome::Denied { .. }));
        assert!(receipt.trustees_used.is_empty());
    }

    #[test]
    fn valid_signature_counts_toward_quorum() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:3", [3u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[5u8; 32]);
        let signature = sign_approval(&signing_key, &request.request_hash());
        let approval = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            signature.to_vec(),
        );
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: signing_key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let (result, receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        assert!(result.is_ok());
        assert_eq!(receipt.trustees_used.len(), 1);
    }

    #[test]
    fn forged_token_file_rejected_by_signature_check() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:4", [4u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[6u8; 32]);
        let signature = sign_approval(&signing_key, &request.request_hash());
        let approval = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            signature.to_vec(),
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
        let mut token = result.expect("token");

        let device_signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let receipt_hash = [8u8; 32];
        token
            .attach_receipt_signature(receipt_hash, &device_signing_key)
            .unwrap();

        let mut token_file = BreakGlassTokenFile::from_token(&token).unwrap();
        token_file.device_signature = hex::encode([1u8; 64]);
        let forged = token_file.into_token().unwrap();

        let verifying_key = device_signing_key.verifying_key();
        let result = BreakGlass::assert_token_valid(
            &forged,
            "vault:4",
            [4u8; 32],
            bucket,
            &verifying_key,
            |_| Ok(BreakGlassOutcome::Granted),
        );
        assert!(result.is_err());
    }

    // ==================== Security Edge Case Tests ====================

    #[test]
    fn quorum_policy_rejects_excessive_trustees() {
        let trustees: Vec<TrusteeEntry> = (0..MAX_TRUSTEES + 1)
            .map(|i| {
                let seed = [i as u8; 32];
                let signing_key = SigningKey::from_bytes(&seed);
                TrusteeEntry {
                    id: TrusteeId::new(&format!("trustee-{}", i)),
                    public_key: signing_key.verifying_key().to_bytes(),
                }
            })
            .collect();

        let result = QuorumPolicy::new(1, trustees);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"));
    }

    #[test]
    fn quorum_policy_accepts_max_trustees() {
        let trustees: Vec<TrusteeEntry> = (0..MAX_TRUSTEES)
            .map(|i| {
                let seed = [i as u8; 32];
                let signing_key = SigningKey::from_bytes(&seed);
                TrusteeEntry {
                    id: TrusteeId::new(&format!("trustee-{}", i)),
                    public_key: signing_key.verifying_key().to_bytes(),
                }
            })
            .collect();

        let result = QuorumPolicy::new(1, trustees);
        assert!(result.is_ok());
    }

    #[test]
    fn authorize_rejects_excessive_approvals() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:excess", [99u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[1u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: signing_key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();

        // Create more approvals than the maximum allowed
        let fake_approvals: Vec<Approval> = (0..MAX_APPROVALS + 1)
            .map(|_| Approval::new(TrusteeId::new("fake"), [0u8; 32], vec![0u8; 64]))
            .collect();

        let (result, receipt) = BreakGlass::authorize(&policy, &request, &fake_approvals, bucket);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("exceeds maximum"));
        assert!(matches!(receipt.outcome, BreakGlassOutcome::Denied { .. }));
    }

    #[test]
    fn duplicate_trustee_approvals_only_count_once() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:dup", [5u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let signature = sign_approval(&signing_key, &request.request_hash());

        // Same trustee signs twice
        let approval1 = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            signature.to_vec(),
        );
        let approval2 = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            signature.to_vec(),
        );

        // Require 2 trustees but only 1 trustee in policy
        let policy = QuorumPolicy::new(
            2,
            vec![
                TrusteeEntry {
                    id: TrusteeId::new("alice"),
                    public_key: signing_key.verifying_key().to_bytes(),
                },
                TrusteeEntry {
                    id: TrusteeId::new("bob"),
                    public_key: SigningKey::from_bytes(&[8u8; 32])
                        .verifying_key()
                        .to_bytes(),
                },
            ],
        )
        .unwrap();

        let (result, receipt) =
            BreakGlass::authorize(&policy, &request, &[approval1, approval2], bucket);
        // Should fail because alice can only count once
        assert!(result.is_err());
        assert!(matches!(receipt.outcome, BreakGlassOutcome::Denied { .. }));
        // Alice should only appear once in trustees_used
        assert_eq!(
            receipt
                .trustees_used
                .iter()
                .filter(|t| t.0 == "alice")
                .count(),
            1
        );
    }

    #[test]
    fn token_consumed_flag_prevents_reuse() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:consume", [10u8; 32], "incident", bucket).unwrap();
        let signing_key = SigningKey::from_bytes(&[11u8; 32]);
        let signature = sign_approval(&signing_key, &request.request_hash());
        let approval = Approval::new(
            TrusteeId::new("alice"),
            request.request_hash(),
            signature.to_vec(),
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
        let mut token = result.expect("token");

        let device_signing_key = SigningKey::from_bytes(&[12u8; 32]);
        let receipt_hash = [13u8; 32];
        token
            .attach_receipt_signature(receipt_hash, &device_signing_key)
            .expect("attach receipt signature");

        // First consume should succeed
        assert!(token.consume().is_ok());
        // Second consume should fail (token already consumed)
        assert!(token.consume().is_err());
    }

    // ─── domain separation for trustee approvals ─────────────────────────

    fn single_trustee_policy(id: &str, key: &SigningKey) -> (QuorumPolicy, UnlockRequest) {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:dom", [7u8; 32], "incident", bucket).unwrap();
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new(id),
                public_key: key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        (policy, request)
    }

    #[test]
    fn domain_separated_approval_verifies() {
        let key = SigningKey::from_bytes(&[1u8; 32]);
        let (policy, request) = single_trustee_policy("alice", &key);
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &key);
        assert!(verify_approval(
            &key.verifying_key().to_bytes(),
            &request.request_hash(),
            &approval.signature
        ));
        let bucket = request.time_bucket;
        let (result, _r) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        assert!(
            result.is_ok(),
            "domain-separated approval must reach quorum"
        );
    }

    #[test]
    fn bare_hash_signature_rejected_as_approval() {
        // A signature over the BARE request hash (the pre-fix construction,
        // and the shape a legacy sealed-log/verify signature would have) must
        // NOT count as a trustee approval now that approvals are domained.
        use ed25519_dalek::Signer;
        let key = SigningKey::from_bytes(&[2u8; 32]);
        let (policy, request) = single_trustee_policy("bob", &key);
        let bare = key.sign(&request.request_hash()).to_bytes().to_vec();
        assert!(!verify_approval(
            &key.verifying_key().to_bytes(),
            &request.request_hash(),
            &bare
        ));
        let approval = Approval::new(TrusteeId::new("bob"), request.request_hash(), bare);
        let bucket = request.time_bucket;
        let (result, _r) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        assert!(
            result.is_err(),
            "a bare-hash signature must not satisfy quorum"
        );
    }

    #[test]
    fn cross_domain_signature_rejected_as_approval() {
        // A signature minted for a DIFFERENT context (the break-glass token
        // domain) over the same request hash must not verify as a trustee
        // approval, and an approval signature must not verify under the token
        // domain — the two domains are disjoint.
        let key = SigningKey::from_bytes(&[3u8; 32]);
        let request_hash = [9u8; 32];
        let token_domain_sig =
            sign_ed25519_only(DOMAIN_BREAK_GLASS_TOKEN, &key, &request_hash).to_vec();
        assert!(!verify_approval(
            &key.verifying_key().to_bytes(),
            &request_hash,
            &token_domain_sig
        ));
        let approval_sig = sign_approval(&key, &request_hash);
        assert!(verify_ed25519_only(
            DOMAIN_TRUSTEE_APPROVAL,
            &key.verifying_key(),
            &request_hash,
            &approval_sig
        )
        .is_ok());
        assert!(verify_ed25519_only(
            DOMAIN_BREAK_GLASS_TOKEN,
            &key.verifying_key(),
            &request_hash,
            &approval_sig
        )
        .is_err());
    }

    // ─── M1: quorum independence is a property of the KEYS ───────────────

    #[test]
    fn validate_rejects_duplicate_public_key() {
        // Two DISTINCT trustee ids sharing ONE key: without this rejection a
        // single key-holder fills two quorum slots and satisfies a 2-of-2
        // quorum alone (Invariant V).
        let shared = SigningKey::from_bytes(&[42u8; 32])
            .verifying_key()
            .to_bytes();
        let result = QuorumPolicy::new(
            2,
            vec![
                TrusteeEntry {
                    id: TrusteeId::new("alice"),
                    public_key: shared,
                },
                TrusteeEntry {
                    id: TrusteeId::new("bob"),
                    public_key: shared,
                },
            ],
        );
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("duplicate trustee public key"));
    }

    // ─── L1: request_hash disambiguates variable-length field boundaries ──

    #[test]
    fn request_hash_length_prefix_disambiguates_boundary() {
        // ("ab", "c") and ("a", "bc") differ only in where the envelope id
        // ends and the purpose begins. Without length prefixes these hash the
        // same concatenation; with them the hashes must differ.
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let a = UnlockRequest::new("ab", [0u8; 32], "c", bucket)
            .unwrap()
            .request_hash();
        let b = UnlockRequest::new("a", [0u8; 32], "bc", bucket)
            .unwrap()
            .request_hash();
        assert_ne!(a, b, "boundary shift must change the request hash");
    }

    // ─── policy-change consent is its own domain and binds every field ───

    fn two_trustee_policy(alice: &SigningKey, bob: &SigningKey, n: u8) -> QuorumPolicy {
        QuorumPolicy::new(
            n,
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
        )
        .unwrap()
    }

    #[test]
    fn full_commitment_binds_vault_crypto_mode() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let bob = SigningKey::from_bytes(&[2u8; 32]);
        let classical = two_trustee_policy(&alice, &bob, 2);
        let mut pq = classical.clone();
        pq.vault.crypto_mode = crate::vault::crypto::VaultCryptoMode::Pq;
        // The quorum-era commitment ignores vault settings by design…
        assert_eq!(classical.commitment(), pq.commitment());
        // …so policy-change consent must use the full commitment, which
        // must not.
        assert_ne!(classical.full_commitment(), pq.full_commitment());
    }

    #[test]
    fn policy_change_hash_binds_prev_new_and_bucket() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let bob = SigningKey::from_bytes(&[2u8; 32]);
        let carol = SigningKey::from_bytes(&[3u8; 32]);
        let bucket = TimeBucket {
            start_epoch_s: 600,
            size_s: 600,
        };
        let old = two_trustee_policy(&alice, &bob, 2);
        let new = two_trustee_policy(&alice, &carol, 2);
        let base = PolicyChangeProposal {
            prev_policy_commitment: old.full_commitment(),
            new_policy: new.clone(),
            time_bucket: bucket,
        };
        let h = base.change_hash();

        let mut other_prev = base.clone();
        other_prev.prev_policy_commitment = [9u8; 32];
        assert_ne!(h, other_prev.change_hash(), "prev commitment must bind");

        let mut other_new = base.clone();
        other_new.new_policy = two_trustee_policy(&alice, &bob, 1);
        assert_ne!(h, other_new.change_hash(), "new policy must bind");

        let mut other_bucket = base;
        other_bucket.time_bucket = TimeBucket {
            start_epoch_s: 1200,
            size_s: 600,
        };
        assert_ne!(h, other_bucket.change_hash(), "time bucket must bind");
    }

    #[test]
    fn policy_change_approval_domain_is_disjoint_from_unlock_approval() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let hash = [5u8; 32];
        let pk = key.verifying_key().to_bytes();

        // An unlock-request approval signature must not count as consent to a
        // policy change…
        let unlock_sig = sign_approval(&key, &hash);
        assert!(!verify_policy_change_approval(&pk, &hash, &unlock_sig));
        // …and policy-change consent must not count as an unlock approval.
        let change_sig = sign_policy_change_approval(&key, &hash);
        assert!(!verify_approval(&pk, &hash, &change_sig));
        // Each verifies only in its own domain.
        assert!(verify_policy_change_approval(&pk, &hash, &change_sig));
        assert!(verify_approval(&pk, &hash, &unlock_sig));
    }

    #[test]
    fn policy_change_count_uses_current_quorum_and_dedupes_by_key() {
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let bob = SigningKey::from_bytes(&[2u8; 32]);
        let mallory = SigningKey::from_bytes(&[6u8; 32]);
        let current = two_trustee_policy(&alice, &bob, 2);
        let proposed = two_trustee_policy(&alice, &mallory, 1);
        let proposal = PolicyChangeProposal {
            prev_policy_commitment: current.full_commitment(),
            new_policy: proposed,
            time_bucket: TimeBucket {
                start_epoch_s: 0,
                size_s: 600,
            },
        };
        let h = proposal.change_hash();

        let a = Approval::new(
            TrusteeId::new("alice"),
            h,
            sign_policy_change_approval(&alice, &h).to_vec(),
        );
        let a_dup = a.clone();
        let b = Approval::new(
            TrusteeId::new("bob"),
            h,
            sign_policy_change_approval(&bob, &h).to_vec(),
        );
        // Mallory is in the PROPOSED roster, not the current one — her
        // consent must not count toward replacing the current quorum.
        let m = Approval::new(
            TrusteeId::new("mallory"),
            h,
            sign_policy_change_approval(&mallory, &h).to_vec(),
        );

        assert_eq!(
            count_valid_distinct_policy_change_approvals(&current, &h, &[a.clone(), a_dup]),
            1,
            "duplicate signer counts once"
        );
        assert_eq!(
            count_valid_distinct_policy_change_approvals(&current, &h, &[a.clone(), m]),
            1,
            "a proposed-roster key is not a current trustee"
        );
        assert_eq!(
            count_valid_distinct_policy_change_approvals(&current, &h, &[a, b]),
            2
        );
    }

    // ─── H1: quorum re-derivation counts distinct valid trustees only ────

    #[test]
    fn count_valid_distinct_approvals_ground_truth() {
        let bucket = TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:count", [1u8; 32], "incident", bucket).unwrap();
        let rh = request.request_hash();
        let alice = SigningKey::from_bytes(&[1u8; 32]);
        let bob = SigningKey::from_bytes(&[2u8; 32]);
        let policy = QuorumPolicy::new(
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
        )
        .unwrap();

        // Empty set → zero (the forged-Granted case).
        assert_eq!(count_valid_distinct_approvals(&policy, &rh, &[]), 0);

        // One valid + one bogus signature → one distinct valid trustee.
        let good = Approval::signed(TrusteeId::new("alice"), rh, &alice);
        let bogus = Approval::new(TrusteeId::new("bob"), rh, vec![0u8; 64]);
        assert_eq!(
            count_valid_distinct_approvals(&policy, &rh, &[good.clone(), bogus]),
            1
        );

        // Alice signing twice still counts once (dedup by key).
        let good2 = Approval::signed(TrusteeId::new("alice"), rh, &alice);
        assert_eq!(
            count_valid_distinct_approvals(&policy, &rh, &[good.clone(), good2]),
            1
        );

        // Two distinct valid trustees → two.
        let bob_ok = Approval::signed(TrusteeId::new("bob"), rh, &bob);
        assert_eq!(
            count_valid_distinct_approvals(&policy, &rh, &[good, bob_ok]),
            2
        );
    }

    // ---------- §3.6 operator context ----------

    fn test_bucket() -> TimeBucket {
        TimeBucket {
            start_epoch_s: 0,
            size_s: 600,
        }
    }

    fn test_context() -> OperatorContext {
        OperatorContext::new(
            "Alice Operator",
            "incident-review",
            Some("case-2026-0042"),
            None,
        )
        .unwrap()
    }

    /// A context-free request must hash byte-identically to the pre-§3.6
    /// derivation — otherwise every approval collected by an older tool (and
    /// every stored request_hash in old receipts) would falsely mismatch.
    #[test]
    fn context_free_request_hash_matches_legacy_framing() {
        let request = UnlockRequest::new("vault:1", [7u8; 32], "incident", test_bucket()).unwrap();
        let mut hasher = Sha256::new();
        let envelope_bytes = request.vault_envelope_id.as_bytes();
        hasher.update((envelope_bytes.len() as u32).to_le_bytes());
        hasher.update(envelope_bytes);
        hasher.update(request.ruleset_hash);
        let purpose_bytes = request.purpose.as_bytes();
        hasher.update((purpose_bytes.len() as u32).to_le_bytes());
        hasher.update(purpose_bytes);
        hasher.update(request.time_bucket.start_epoch_s.to_le_bytes());
        hasher.update(request.time_bucket.size_s.to_le_bytes());
        let legacy: [u8; 32] = hasher.finalize().into();
        assert_eq!(request.request_hash(), legacy);
    }

    #[test]
    fn context_binds_into_request_hash() {
        let bare = UnlockRequest::new("vault:1", [7u8; 32], "incident", test_bucket()).unwrap();
        let with_ctx = bare.clone().with_context(test_context()).unwrap();
        assert_ne!(bare.request_hash(), with_ctx.request_hash());

        // Every context field moves the hash.
        let mut other = test_context();
        other.requester_name = "Mallory Operator".to_string();
        let renamed = bare.clone().with_context(other).unwrap();
        assert_ne!(with_ctx.request_hash(), renamed.request_hash());

        let no_case =
            OperatorContext::new("Alice Operator", "incident-review", None, None).unwrap();
        let without_case = bare.clone().with_context(no_case).unwrap();
        assert_ne!(with_ctx.request_hash(), without_case.request_hash());

        // The requester key is hashed as decoded BYTES: hex case variants of
        // the same key must produce the same consented hash.
        let key_hex = hex::encode([0xABu8; 32]);
        let lower = OperatorContext::new("A", "drill", None, Some(&key_hex)).unwrap();
        let upper =
            OperatorContext::new("A", "drill", None, Some(&key_hex.to_ascii_uppercase())).unwrap();
        let h_lower = bare.clone().with_context(lower).unwrap().request_hash();
        let h_upper = bare.clone().with_context(upper).unwrap().request_hash();
        assert_eq!(h_lower, h_upper);
    }

    #[test]
    fn reason_code_vocabulary_is_closed() {
        // Administrative/observable codes only; anything outside the closed
        // list is refused, so tools cannot invent intent-attributing entries.
        assert!(OperatorContext::new("A", "totally-legit-reason", None, None).is_err());
        assert!(OperatorContext::new("A", "", None, None).is_err());
        assert!(OperatorContext::new("", "drill", None, None).is_err());
        assert!(OperatorContext::new("A", "drill", None, Some("not-hex")).is_err());
        assert!(OperatorContext::new("A", "drill", None, Some("abcd")).is_err());
        for code in REASON_CODES {
            assert!(OperatorContext::new("A", code, None, None).is_ok());
        }
    }

    #[test]
    fn receipt_context_binding_round_trip_and_tamper() {
        let bucket = test_bucket();
        let request = UnlockRequest::new("vault:ctx", [3u8; 32], "incident", bucket)
            .unwrap()
            .with_context(test_context())
            .unwrap();
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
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
        let (result, receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        assert!(result.is_ok());

        // The receipt records the full context, and it re-derives the exact
        // hash the trustee signed.
        assert_eq!(receipt.purpose.as_deref(), Some("incident"));
        assert_eq!(receipt.context.as_ref(), Some(&test_context()));
        assert_eq!(receipt.request_bucket, Some(bucket));
        assert!(receipt.verify_context_binding().unwrap());

        // A swapped narrative no longer re-derives the consented hash.
        let mut tampered = receipt.clone();
        tampered.purpose = Some("routine maintenance, nothing to see".to_string());
        assert!(tampered.verify_context_binding().is_err());

        // A swapped requester likewise.
        let mut renamed = receipt.clone();
        if let Some(ctx) = &mut renamed.context {
            ctx.requester_name = "Someone Else".to_string();
        }
        assert!(renamed.verify_context_binding().is_err());

        // A pre-§3.6 receipt recorded nothing: nothing to bind, not an error.
        let mut legacy = receipt.clone();
        legacy.purpose = None;
        legacy.context = None;
        legacy.request_bucket = None;
        assert!(!legacy.verify_context_binding().unwrap());

        // A partial recording is a defect, never silently accepted.
        let mut partial = receipt.clone();
        partial.request_bucket = None;
        assert!(partial.verify_context_binding().is_err());
    }

    /// The rendered record says "X signed" — so X must actually have signed.
    /// A device-key holder who writes a receipt naming a trustee whose valid
    /// approval does not exist (or omitting one whose approval does) is
    /// refused at every audit surface.
    #[test]
    fn false_trustee_attribution_is_rejected() {
        let bucket = test_bucket();
        let request = UnlockRequest::new("vault:attr", [3u8; 32], "incident", bucket).unwrap();
        let alice_key = SigningKey::from_bytes(&[11u8; 32]);
        let bob_key = SigningKey::from_bytes(&[12u8; 32]);
        let policy = QuorumPolicy::new(
            1,
            vec![
                TrusteeEntry {
                    id: TrusteeId::new("alice"),
                    public_key: alice_key.verifying_key().to_bytes(),
                },
                TrusteeEntry {
                    id: TrusteeId::new("bob"),
                    public_key: bob_key.verifying_key().to_bytes(),
                },
            ],
        )
        .unwrap();
        let alice_approval =
            Approval::signed(TrusteeId::new("alice"), request.request_hash(), &alice_key);
        let approvals = vec![alice_approval];

        let honest = BreakGlassReceipt {
            vault_envelope_id: "vault:attr".to_string(),
            request_hash: request.request_hash(),
            ruleset_hash: [3u8; 32],
            time_bucket: bucket,
            trustees_used: vec![TrusteeId::new("alice")],
            approvals_commitment: approvals_commitment(&approvals),
            policy_commitment: policy.commitment(),
            outcome: BreakGlassOutcome::Granted,
            purpose: None,
            context: None,
            request_bucket: None,
            custody_terms: None,
        };
        assert!(verify_trustee_attribution(&policy, &honest, &approvals).is_ok());

        // Alice's valid approval rendered as Bob's signature: refused.
        let mut misattributed = honest.clone();
        misattributed.trustees_used = vec![TrusteeId::new("bob")];
        let err = verify_trustee_attribution(&policy, &misattributed, &approvals).unwrap_err();
        assert!(
            err.to_string().contains("false signature attribution"),
            "{err}"
        );

        // A Granted receipt that OMITS the trustee whose approval it carries
        // misrepresents the record the other way: refused too.
        let mut understated = honest.clone();
        understated.trustees_used = vec![];
        assert!(verify_trustee_attribution(&policy, &understated, &approvals).is_err());

        // An early DENIAL legitimately credits nobody while still committing
        // to the presented approvals — that stays valid...
        let mut denial = honest.clone();
        denial.outcome = BreakGlassOutcome::Denied {
            reason: "request time window expired".to_string(),
        };
        denial.trustees_used = vec![];
        assert!(verify_trustee_attribution(&policy, &denial, &approvals).is_ok());

        // ...but a denial may never NAME a trustee who did not sign.
        denial.trustees_used = vec![TrusteeId::new("bob")];
        assert!(verify_trustee_attribution(&policy, &denial, &approvals).is_err());
    }

    /// The human rendering is a pure function of the receipt (deterministic)
    /// and carries the 21 CFR 11.50 triad: printed name, UTC time, meaning
    /// of each signature.
    #[test]
    fn render_human_is_deterministic_and_carries_the_triad() {
        let bucket = test_bucket();
        let request = UnlockRequest::new("vault:ctx", [3u8; 32], "incident", bucket)
            .unwrap()
            .with_context(test_context())
            .unwrap();
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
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
        let (_, receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        let rendered = receipt.render_human();
        assert_eq!(rendered, receipt.render_human());
        assert!(rendered.contains("Alice Operator"), "{rendered}");
        assert!(rendered.contains("incident-review"), "{rendered}");
        assert!(rendered.contains("case-2026-0042"), "{rendered}");
        assert!(rendered.contains("1970-01-01 00:00 UTC"), "{rendered}");
        assert!(
            rendered.contains("alice: signed approval of this request as trustee"),
            "{rendered}"
        );
        assert!(
            rendered.contains("device key: sealed this outcome"),
            "{rendered}"
        );
        assert!(rendered.contains("GRANTED"), "{rendered}");
    }

    /// Consent-bound text can forge no lines and hide no characters: control
    /// characters, line/paragraph separators, and bidirectional overrides are
    /// refused at construction; so is anything over the shared byte cap.
    #[test]
    fn text_field_hygiene_rejects_control_and_direction_characters() {
        for bad in [
            "Alice\nRequested by: Mallory",
            "Alice\r\nReason code: drill",
            "Alice\u{1b}[2K",
            "Alice\u{202e}ecilA",
            "Alice\u{2028}x",
            "Alice\u{200b}",
            "\u{feff}Alice",
            "Ali\u{00ad}ce",
            "Alice\u{061c}",
            "Alice\u{e0041}",
            "Alice\u{fe0f}",
            "Alice\u{fff9}",
        ] {
            assert!(
                OperatorContext::new(bad, "drill", None, None).is_err(),
                "requester name {:?} must be refused",
                bad
            );
            assert!(
                OperatorContext::new("Alice", "drill", Some(bad), None).is_err(),
                "case ref {:?} must be refused",
                bad
            );
            assert!(
                UnlockRequest::new(bad, [0u8; 32], "purpose", test_bucket()).is_err(),
                "envelope {:?} must be refused",
                bad
            );
            assert!(
                UnlockRequest::new("vault:1", [0u8; 32], bad, test_bucket()).is_err(),
                "purpose {:?} must be refused",
                bad
            );
        }
        let at_cap = "a".repeat(MAX_FIELD_LEN);
        let over_cap = "a".repeat(MAX_FIELD_LEN + 1);
        assert!(OperatorContext::new(&at_cap, "drill", Some(&at_cap), None).is_ok());
        assert!(OperatorContext::new(&over_cap, "drill", None, None).is_err());
        assert!(OperatorContext::new("Alice", "drill", Some(&over_cap), None).is_err());
        assert!(UnlockRequest::new(&at_cap, [0u8; 32], &at_cap, test_bucket()).is_ok());
        assert!(UnlockRequest::new(&over_cap, [0u8; 32], "p", test_bucket()).is_err());
        assert!(UnlockRequest::new("vault:1", [0u8; 32], &over_cap, test_bucket()).is_err());
        // Ordinary names — accents, spaces, punctuation — are fine.
        assert!(OperatorContext::new("José Álvarez-Núñez, Esq.", "drill", None, None).is_ok());
        // And display_safe neutralizes what a foreign record could carry.
        assert_eq!(display_safe("a\nb\u{202e}c"), "a\u{fffd}b\u{fffd}c");
    }

    /// The expired-window denial is the one receipt shape whose request
    /// bucket differs from its authorization bucket: its recorded context
    /// must still re-derive the consented hash, and the audit must accept
    /// its empty trustee list beside the presented approvals.
    #[test]
    fn cross_bucket_denial_receipt_binds_its_context() {
        let opened = test_bucket();
        let later = TimeBucket {
            start_epoch_s: 600,
            size_s: 600,
        };
        let request = UnlockRequest::new("vault:late", [3u8; 32], "incident", opened)
            .unwrap()
            .with_context(test_context())
            .unwrap();
        let key = SigningKey::from_bytes(&[21u8; 32]);
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &key);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let (result, receipt) =
            BreakGlass::authorize(&policy, &request, std::slice::from_ref(&approval), later);
        assert!(result.is_err());
        match &receipt.outcome {
            BreakGlassOutcome::Denied { reason } => {
                assert!(reason.contains("time window expired"), "{reason}")
            }
            _ => panic!("must be denied"),
        }
        assert_eq!(receipt.request_bucket, Some(opened));
        assert_eq!(receipt.time_bucket, later);
        assert_eq!(receipt.context.as_ref(), Some(&test_context()));
        assert!(receipt.verify_context_binding().unwrap());
        assert!(
            verify_trustee_attribution(&policy, &receipt, std::slice::from_ref(&approval)).is_ok()
        );
        // Serialized and re-read (the audit path), it still binds.
        let json = serde_json::to_string(&receipt).unwrap();
        let reread: BreakGlassReceipt = serde_json::from_str(&json).unwrap();
        assert!(reread.verify_context_binding().unwrap());
    }

    /// Binding is hash equality, not vocabulary membership: a verifier built
    /// before a reason code existed must still re-derive a receipt that used
    /// it (the code is rendered with an advisory, never a tamper alarm).
    #[test]
    fn context_binding_is_independent_of_the_reason_vocabulary() {
        let bucket = test_bucket();
        let mut request = UnlockRequest::new("vault:vocab", [3u8; 32], "incident", bucket).unwrap();
        // Bypass construction to simulate a code this build does not know.
        request.context = Some(OperatorContext {
            requester_name: "Alice Operator".to_string(),
            reason_code: "future-code".to_string(),
            case_ref: None,
            requester_key: None,
        });
        let key = SigningKey::from_bytes(&[22u8; 32]);
        let approval = Approval::signed(TrusteeId::new("alice"), request.request_hash(), &key);
        let policy = QuorumPolicy::new(
            1,
            vec![TrusteeEntry {
                id: TrusteeId::new("alice"),
                public_key: key.verifying_key().to_bytes(),
            }],
        )
        .unwrap();
        let (result, receipt) = BreakGlass::authorize(&policy, &request, &[approval], bucket);
        assert!(result.is_ok());
        assert!(receipt.verify_context_binding().unwrap());
        assert!(receipt
            .render_human()
            .contains("future-code (not in this build's reason vocabulary)"));
        // A malformed recorded key IS structural (hashing depends on it).
        let mut bad_key = receipt.clone();
        if let Some(ctx) = &mut bad_key.context {
            ctx.requester_key = Some("zz".to_string());
        }
        assert!(bad_key.verify_context_binding().is_err());
    }

    /// Hygiene governs what this build ACCEPTS, not what history contains: a
    /// receipt an older build wrote with an over-cap purpose (or a character
    /// this build now refuses) must still re-derive its hash and audit VALID.
    #[test]
    fn historical_receipt_outside_todays_admission_policy_still_binds() {
        let bucket = test_bucket();
        let long_purpose = "p".repeat(MAX_FIELD_LEN + 100);
        // An older build hashed these bytes exactly as given.
        let request = UnlockRequest::from_recorded(
            "vault:old\u{200b}",
            [4u8; 32],
            &long_purpose,
            bucket,
            None,
        );
        let receipt = BreakGlassReceipt {
            vault_envelope_id: "vault:old\u{200b}".to_string(),
            request_hash: request.request_hash(),
            ruleset_hash: [4u8; 32],
            time_bucket: bucket,
            trustees_used: vec![],
            approvals_commitment: [0u8; 32],
            policy_commitment: [0u8; 32],
            outcome: BreakGlassOutcome::Denied {
                reason: "insufficient".to_string(),
            },
            purpose: Some(long_purpose.clone()),
            context: None,
            request_bucket: Some(bucket),
            custody_terms: None,
        };
        assert!(receipt.verify_context_binding().unwrap());
        // ...while the same strings are refused at admission today.
        assert!(UnlockRequest::new("vault:old\u{200b}", [4u8; 32], "p", bucket).is_err());
        assert!(UnlockRequest::new("vault:old", [4u8; 32], &long_purpose, bucket).is_err());
    }

    /// A receipt written by another build could carry forged lines; the
    /// rendering neutralizes them so one field is always one line.
    #[test]
    fn render_human_neutralizes_forged_lines_from_foreign_records() {
        let receipt = BreakGlassReceipt {
            vault_envelope_id: "vault:x".to_string(),
            request_hash: [0u8; 32],
            ruleset_hash: [0u8; 32],
            time_bucket: test_bucket(),
            trustees_used: vec![TrusteeId::new("alice\nbob")],
            approvals_commitment: [0u8; 32],
            policy_commitment: [0u8; 32],
            outcome: BreakGlassOutcome::Denied {
                reason: "unrecognized trustee approvals: mallory\n  Outcome: GRANTED".to_string(),
            },
            purpose: Some("p\n  Requested by: Forged Name".to_string()),
            context: Some(OperatorContext {
                requester_name: "Alice\u{202e}".to_string(),
                reason_code: "drill".to_string(),
                case_ref: Some("T-1\nReason code: drill".to_string()),
                requester_key: None,
            }),
            request_bucket: Some(test_bucket()),
            custody_terms: None,
        };
        let rendered = receipt.render_human();
        // Line-based: the forged text survives as TEXT inside its own field's
        // line (neutralized), but never becomes a line of its own.
        let starts = |prefix: &str| {
            rendered
                .lines()
                .filter(|l| l.trim_start().starts_with(prefix))
                .count()
        };
        assert_eq!(starts("Requested by:"), 1, "{rendered}");
        assert_eq!(starts("Outcome:"), 1, "{rendered}");
        assert_eq!(starts("Reason code:"), 0, "{rendered}");
        assert_eq!(starts("Stated purpose:"), 1, "{rendered}");
        assert!(rendered
            .lines()
            .any(|l| l.contains("Outcome: DENIED") && l.contains("\u{fffd}  Outcome: GRANTED")));
        assert!(!rendered.contains('\u{202e}'));
        assert!(
            !rendered.contains("\n\n"),
            "no blank lines from embedded newlines: {rendered}"
        );
    }

    /// Pinned cross-language vector: the console's trustee signer recomputes
    /// this exact framing in JavaScript (breakglass.test.js asserts the same
    /// constants). If the framing ever changes, both tests move together.
    #[test]
    fn request_hash_vectors_match_the_console_signer() {
        let bucket = TimeBucket {
            start_epoch_s: 1_700_000_000,
            size_s: 600,
        };
        let ruleset_hash: [u8; 32] = Sha256::digest(b"ruleset:test").into();
        let bare = UnlockRequest::new("vault:vector", ruleset_hash, "incident", bucket).unwrap();
        assert_eq!(
            hex::encode(bare.request_hash()),
            "5b53aba1db18b602be473b5b2710805f0ed4874fca5cf7f70b0ec90be9c34f73"
        );
        let with_ctx = bare
            .with_context(
                OperatorContext::new(
                    "Alice Operator",
                    "incident-review",
                    Some("case-2026-0042"),
                    None,
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            hex::encode(with_ctx.request_hash()),
            "d9c3c3667e4176e50c332cec28eae6d8fb04f6c175861a51df77e64be7ef262d"
        );
        let key_hex = hex::encode([0xABu8; 32]);
        let with_key = with_ctx
            .clone()
            .with_context(
                OperatorContext::new(
                    "Alice Operator",
                    "incident-review",
                    Some("case-2026-0042"),
                    Some(&key_hex),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            hex::encode(with_key.request_hash()),
            "cc09f6440b20715a8ea3a19df8652569ac8f338ec2517d245a2db7bdc89fda74"
        );
    }
}
