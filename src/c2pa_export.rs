//! C2PA Content Credentials for export bundles (feature `c2pa-export`).
//!
//! Wraps a witness export bundle in an industry-standard C2PA manifest so the
//! artifact is verifiable by any Content Credentials tool, not only our own
//! `export_verify`. Design doc: `docs/design/c2pa_export.md`.
//!
//! Shape of the integration:
//!
//! - **Sidecar manifest** (`<bundle>.c2pa`): the bundle file is a JSON
//!   artifact, not a C2PA-supported container, so the manifest travels next
//!   to it as an external/remote-style manifest whose `c2pa.hash.data`
//!   assertion covers the *entire* bundle bytes (no exclusions). The bundle
//!   file itself stays byte-identical with or without C2PA.
//! - **Keys derive from the device seed** with HKDF domain separation
//!   (`securacv:c2pa:*:v1`), so the C2PA credential is bound to the same
//!   root secret as the witness chain but never reuses the chain's key.
//! - **The credential chain is reproducible.** Certificates use fixed
//!   validity, key-derived serials, and Ed25519's deterministic signatures,
//!   so `credentials_from_seed` yields byte-identical PEMs on every host —
//!   the trust anchor can always be re-derived, never lost.
//! - **The trust anchor is the device-local CA**, not a public trust list:
//!   a self-signed CA issues a non-CA signing leaf (digitalSignature +
//!   emailProtection EKU + AKI), which is the shape the C2PA certificate
//!   profile requires. Public verifiers will report the manifest as signed
//!   but not on the public trust list; verifiers given the device CA (or the
//!   seed) validate to full trust. The hash-chained witness log remains the
//!   root of trust either way (Principle 4).
//! - **Offline by default**: no HTTP backend is compiled into the `c2pa`
//!   crate, and it never contacts a TSA. An export asks for a claim time
//!   stamp only when the operator names an anchor-policy TSA
//!   ([`sign_export_sidecar_time_stamped`], `export_events --c2pa-tsa`), and
//!   the request goes through the kernel's own RFC 3161 client.
//!
//! A custom witness assertion binds the manifest to the witness chain by
//! embedding the signed export-receipt entry hash, so the C2PA layer and the
//! tamper-evident log corroborate each other.
//!
//! **Profile v1.** Every manifest this module writes follows the frozen
//! C2PA witness-manifest profile v1 (`spec/c2pa_witness_profile_v1.md`):
//! the `org.securacv.witness_v2` assertion ([`WitnessBindingV2`]), a
//! manifest instance id derived from the receipt and the bundle bytes
//! ([`derive_instance_uuid`]), a device-CA binding signed by the device
//! identity key, `c2pa.created` carrying the `ruleset_hash`, typed declared
//! redactions, and nothing else. [`sign_export_sidecar`] runs the profile
//! checker (`crate::c2pa_profile`) on its own output and refuses to return a
//! manifest that fails any rule. Sidecars written before the profile (the
//! `org.securacv.witness` v1 assertion) still verify through
//! [`verify_export_sidecar`]: the v2 assertion is a strict superset of the v1
//! fields, so a v1 reader reads either.

use anyhow::{anyhow, Result};
use c2pa::{
    assertions::DataHash, create_signer, settings::Settings, Builder, Context, Reader, SigningAlg,
    ValidationState,
};
use ed25519_dalek::pkcs8::{spki::der::pem::LineEnding, EncodePrivateKey};
use ed25519_dalek::SigningKey;
use hkdf::Hkdf;
use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SerialNumber, PKCS_ED25519,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use zeroize::Zeroizing;

/// Re-exported so callers (e.g. `export_verify`) can require
/// [`ValidationState::Trusted`] without depending on the `c2pa` crate
/// directly.
pub use c2pa::ValidationState as C2paValidationState;

/// Assertion label binding the manifest to the witness chain (the v1,
/// pre-profile label; a v2 label starts with it, so a v1 reader finds both).
pub const WITNESS_ASSERTION_LABEL: &str = "org.securacv.witness";

/// Assertion label of the profile's witness binding ([`WitnessBindingV2`]).
/// Not `org.securacv.witness.v2`: the `c2pa` crate (0.92) reads a trailing
/// `.vN` as the C2PA version suffix and writes the box label without it, so a
/// distinct label is the only way the two versions stay apart on the wire.
pub const WITNESS_ASSERTION_LABEL_V2: &str = "org.securacv.witness_v2";

/// The profile identifier carried in every [`WitnessBindingV2`].
pub const PROFILE_ID: &str = "securacv-c2pa-witness-profile:v1";

/// The one manifest title the profile allows. Fixed, so a caller's file name
/// (which can carry a date or a case name) never reaches the manifest.
pub const PROFILE_TITLE: &str = "SecuraCV witness export";

/// `claim_generator_info.name` of every profile manifest.
pub const CLAIM_GENERATOR_NAME: &str = "securacv-witness-kernel";

/// The `digitalSourceType` of the profile's `c2pa.created` action (IPTC
/// "data-driven media": the bundle is derived from sensor data by rules).
pub const DIGITAL_SOURCE_TYPE: &str =
    "http://cv.iptc.org/newscodes/digitalsourcetype/dataDrivenMedia";

/// `name` of the profile's one `c2pa.hash.data` hard binding.
pub const HARD_BINDING_NAME: &str = "org.securacv.export_bundle";

/// Key of the `c2pa.created` action parameter that carries the ruleset hash
/// (capture provenance, Invariant VI).
pub const RULESET_HASH_PARAM: &str = "org.securacv.ruleset_hash";

/// Domain of the device-CA binding: the device identity key signs
/// `DOMAIN || 0x00 || sha256(device CA DER)`.
const DEVICE_CA_BINDING_DOMAIN: &[u8] = b"securacv:c2pa:device-ca-binding:v1";

/// Domain of the derived manifest instance id.
const INSTANCE_ID_DOMAIN: &[u8] = b"securacv:c2pa:instance-id:v1";

/// Label of the frame assertion (profile v1 revision 2, the disclosed-frame
/// kind; `crate::c2pa_media` writes it). Not `….disclosed_frame.v1`: the
/// `c2pa` crate reads a trailing `.vN` as a version suffix (the reason the
/// witness assertion is `witness_v2`).
pub const FRAME_ASSERTION_LABEL: &str = "org.securacv.disclosed_frame_v1";
/// The fixed title of every frame manifest (rule 8, frame kind).
pub const FRAME_TITLE: &str = "SecuraCV disclosed frame";
/// The one media format a frame manifest is embedded in.
pub const FRAME_FORMAT_PNG: &str = "image/png";
/// The one pixel layout a disclosed frame has: 8-bit R, G, B, row-major,
/// no padding (what `src/ingest` normalizes every backend to).
pub const PIXEL_FORMAT_RGB24: &str = "rgb24";
/// The name the `c2pa` crate gives the `c2pa.hash.data` it writes for an
/// embedded PNG manifest (rule 11, frame kind).
pub const FRAME_HARD_BINDING_NAME: &str = "jumbf manifest";
/// Domain of a frame manifest's derived instance id.
const FRAME_INSTANCE_ID_DOMAIN: &[u8] = b"securacv:c2pa:frame-instance-id:v1";
/// Domain of a frame's parent ingredient id (the sealed original).
const SEALED_PARENT_DOMAIN: &[u8] = b"securacv:c2pa:sealed-parent:v1";

/// `org.securacv.disclosed_frame_v1`: exactly these fields (rule 27).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisclosedFrame {
    /// Always [`FRAME_FORMAT_PNG`].
    pub format: String,
    /// Always [`PIXEL_FORMAT_RGB24`].
    pub pixel_format: String,
    /// Width in pixels; equals the PNG header's.
    pub width: u32,
    /// Height in pixels; equals the PNG header's.
    pub height: u32,
    /// Lowercase hex SHA-256 of the RGB24 pixels: the bytes `break_glass
    /// unseal` wrote to `<envelope>.raw`, whose handoff sidecar names the
    /// same SHA-256 as its `file.sha256` (rule 28).
    pub frame_sha256: String,
}

/// A frame manifest's instance id: `derived_uuid` over the `Unsealed`
/// row's entry hash and the pixels' SHA-256, under its own domain. The same
/// release of the same pixels always yields the same id.
pub fn derive_frame_instance_uuid(
    unsealed_entry_hash: &[u8; 32],
    frame_sha256: &[u8; 32],
) -> String {
    derived_uuid(
        FRAME_INSTANCE_ID_DOMAIN,
        &[unsealed_entry_hash, frame_sha256],
    )
}

/// A frame's parent ingredient `instanceID`: `xmp.iid:<uuid>`, the uuid
/// derived from the `Unsealed` row's entry hash alone. It names the sealed
/// original as the device recorded its release; the ingredient carries no
/// manifest.
pub fn derive_parent_instance_id(unsealed_entry_hash: &[u8; 32]) -> String {
    format!(
        "xmp.iid:{}",
        derived_uuid(SEALED_PARENT_DOMAIN, &[unsealed_entry_hash])
    )
}

/// HKDF domain-separation contexts. Versioned so a future scheme change can
/// coexist with the old one instead of silently changing keys.
const HKDF_INFO_LEAF: &[u8] = b"securacv:c2pa:signing:v1";
const HKDF_INFO_CA: &[u8] = b"securacv:c2pa:ca:v1";

/// C2PA signing credentials derived from the device key seed.
///
/// Everything here is deterministic in the seed; nothing needs to be stored.
pub struct C2paCredentials {
    /// Signing leaf followed by the issuing device CA (PEM bundle) — the
    /// chain embedded in every manifest.
    pub cert_chain_pem: String,
    /// The device CA alone (PEM) — the trust anchor to hand to verifiers.
    pub ca_cert_pem: String,
    /// The device identity (witness chain) verifying key.
    pub device_public_key: [u8; 32],
    /// The device-CA binding: the device identity key's Ed25519 signature
    /// over [`device_ca_binding_message`] of the CA certificate's SHA-256.
    /// It ties the C2PA credential to the key that signs the witness chain,
    /// so a verifier holding the chain's key can recognize the CA, provided
    /// it checks the binding under *that* key and not under the key a
    /// manifest names (`crate::c2pa_profile`, rule 5).
    pub device_ca_binding: [u8; 64],
    /// PKCS#8 PEM of the leaf private key (zeroized on drop).
    pub(crate) key_pem: Zeroizing<String>,
}

impl C2paCredentials {
    /// Hex SHA-256 fingerprint of the device CA certificate (DER).
    pub fn ca_fingerprint(&self) -> Result<String> {
        let der = pem_to_der(&self.ca_cert_pem)?;
        Ok(hex::encode(Sha256::digest(der)))
    }
}

/// Data bound into the `org.securacv.witness` assertion: enough for a
/// verifier holding the manifest to cross-check the witness chain, and for a
/// verifier holding only the chain to locate this disclosure.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WitnessBinding {
    /// Hex hash of the signed export-receipt entry appended to the sealed
    /// log for this disclosure (Invariant IV).
    pub receipt_entry_hash: String,
    /// Hex hash of the export artifact as committed in that receipt.
    pub artifact_hash: String,
    /// Hex Ed25519 device verifying key for the witness chain itself.
    pub device_public_key: String,
    /// Authorization mode recorded on the receipt (`self_export` /
    /// `break_glass`).
    pub auth_mode: String,
    /// Ruleset identifier the export was interpreted under.
    pub ruleset_id: String,
    /// Kernel version that produced the bundle.
    pub kernel_version: String,
}

/// The profile's witness assertion (`org.securacv.witness_v2`,
/// `spec/c2pa_witness_profile_v1.md` §4). Its first six fields are the v1
/// [`WitnessBinding`] fields, unchanged, so a v1 reader reads a v2 manifest;
/// unknown fields are refused, so the checker reads it strictly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WitnessBindingV2 {
    /// Hex hash of the signed export-receipt entry (as in v1).
    pub receipt_entry_hash: String,
    /// Hex hash of the export artifact as committed in that receipt (as in v1).
    pub artifact_hash: String,
    /// Hex Ed25519 device verifying key of the witness chain (as in v1).
    pub device_public_key: String,
    /// `self_export` or `break_glass` (as in v1).
    pub auth_mode: String,
    /// Ruleset identifier the export was interpreted under (as in v1).
    pub ruleset_id: String,
    /// Kernel version that produced the bundle (as in v1).
    pub kernel_version: String,
    /// Always [`PROFILE_ID`].
    pub profile: String,
    /// Always 2.
    pub binding_version: u32,
    /// Hex `ruleset_hash` the events were produced under; equal to the
    /// `c2pa.created` action's [`RULESET_HASH_PARAM`].
    pub ruleset_hash: String,
    /// The derived manifest instance id ([`derive_instance_uuid`]), the UUID
    /// the claim's `instanceID` and the manifest label both carry.
    pub instance_id: String,
    /// Hex SHA-256 of the device CA certificate (DER) in the signing chain.
    pub device_ca_sha256: String,
    /// Hex device-CA binding signature ([`C2paCredentials::device_ca_binding`]).
    pub device_ca_binding: String,
}

/// The authorization recorded on the export receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthMode {
    /// The device-key holder exported (`self_export`).
    SelfExport,
    /// A trustee quorum authorized the export (`break_glass`).
    BreakGlass,
}

impl AuthMode {
    /// The receipt's wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            AuthMode::SelfExport => "self_export",
            AuthMode::BreakGlass => "break_glass",
        }
    }
}

/// The closed set of redaction types (the C2PA redaction reason codes,
/// `spec/c2pa_witness_profile_v1.md` §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedactionReason {
    /// `c2pa.PII.present` — privacy filtering.
    PiiPresent,
    /// `c2pa.invalid.data`.
    InvalidData,
    /// `c2pa.trade-secret.present`.
    TradeSecretPresent,
    /// `c2pa.government.confidentiality`.
    GovernmentConfidentiality,
}

/// Every redaction reason code the profile admits, in wire form.
pub const REDACTION_REASONS: [&str; 4] = [
    "c2pa.PII.present",
    "c2pa.invalid.data",
    "c2pa.trade-secret.present",
    "c2pa.government.confidentiality",
];

/// Every region range type the profile admits in a redaction's region map.
/// `temporal` is refused: a media-relative time range can be anchored to a
/// wall clock, and the profile carries no precise time.
pub const REGION_RANGE_TYPES: [&str; 4] = ["spatial", "frame", "textual", "identified"];

impl RedactionReason {
    /// The C2PA reason code.
    pub fn as_str(self) -> &'static str {
        match self {
            RedactionReason::PiiPresent => REDACTION_REASONS[0],
            RedactionReason::InvalidData => REDACTION_REASONS[1],
            RedactionReason::TradeSecretPresent => REDACTION_REASONS[2],
            RedactionReason::GovernmentConfidentiality => REDACTION_REASONS[3],
        }
    }
}

/// A typed declared redaction: what was removed (the reason) and where (the
/// region map, C2PA region-of-interest ranges). Written as a `c2pa.redacted`
/// action with `reason` and one `changes` entry; never with `parameters`.
#[derive(Debug, Clone, PartialEq)]
pub struct DeclaredRedaction {
    /// The redaction type.
    pub reason: RedactionReason,
    /// The region map: one or more C2PA `Range` objects, each with a `type`
    /// in [`REGION_RANGE_TYPES`] (for a JSON bundle, an `identified` range
    /// whose `item` names a JSON Pointer).
    pub region: Vec<serde_json::Value>,
}

/// Everything the profile writer needs beyond the bundle bytes and the
/// credentials.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileInputs {
    /// The signed export-receipt entry hash embedded in the bundle.
    pub receipt_entry_hash: [u8; 32],
    /// The artifact hash that receipt committed to.
    pub artifact_hash: [u8; 32],
    /// The receipt's authorization.
    pub auth_mode: AuthMode,
    /// Ruleset identifier.
    pub ruleset_id: String,
    /// Ruleset hash the events were produced under.
    pub ruleset_hash: [u8; 32],
    /// Kernel version that produced the bundle.
    pub kernel_version: String,
    /// Declared redactions (empty for an event export, which removes
    /// nothing after the fact).
    pub redactions: Vec<DeclaredRedaction>,
}

/// The message the device identity key signs for the device-CA binding.
pub fn device_ca_binding_message(ca_sha256: &[u8; 32]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(DEVICE_CA_BINDING_DOMAIN.len() + 33);
    msg.extend_from_slice(DEVICE_CA_BINDING_DOMAIN);
    msg.push(0);
    msg.extend_from_slice(ca_sha256);
    msg
}

/// The derived manifest instance id: the first 16 bytes of
/// `SHA-256(DOMAIN || 0x00 || receipt_entry_hash || bundle_sha256)`, with the
/// UUID version nibble set to 4 and the variant bits to `10`, printed as a
/// lowercase hyphenated UUID. It is not random: the version-4 shape is what
/// the `c2pa` crate requires of a caller-chosen manifest label. The same
/// disclosure always yields the same id, and a different receipt or
/// different bundle bytes a different one.
pub fn derive_instance_uuid(receipt_entry_hash: &[u8; 32], bundle_sha256: &[u8; 32]) -> String {
    derived_uuid(INSTANCE_ID_DOMAIN, &[receipt_entry_hash, bundle_sha256])
}

/// `SHA-256(domain || 0x00 || parts...)[0..16]` in the UUID version-4 shape
/// (version nibble 4, variant bits `10`), lowercase and hyphenated: every
/// derived id the profile uses ([`derive_instance_uuid`], and the frame
/// kind's instance and parent ids in `crate::c2pa_media`).
pub(crate) fn derived_uuid(domain: &[u8], parts: &[&[u8; 32]]) -> String {
    let mut h = Sha256::new();
    h.update(domain);
    h.update([0u8]);
    for p in parts {
        h.update(p);
    }
    let d = h.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let x = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &x[0..8],
        &x[8..12],
        &x[12..16],
        &x[16..20],
        &x[20..32]
    )
}

/// Derive a domain-separated Ed25519 key from the device seed. Seed policy
/// (length, placeholder rejection) is enforced by `signing_key_from_seed`;
/// the device identity key is the HKDF input keying material, so C2PA keys
/// rotate together with device identity but never equal it.
fn derived_key(seed: &str, info: &[u8]) -> Result<SigningKey> {
    let device = crate::signing_key_from_seed(seed)?;
    let hk = Hkdf::<Sha256>::new(None, device.to_bytes().as_ref());
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(info, okm.as_mut())
        .expect("HKDF-SHA256 expand with 32-byte output cannot fail");
    Ok(SigningKey::from_bytes(&okm))
}

/// A serial number derived from the public key: deterministic, unique per
/// key, and masked positive so the DER integer never reads as negative.
fn serial_from_key(key: &SigningKey) -> SerialNumber {
    let digest = Sha256::digest(key.verifying_key().as_bytes());
    let mut serial = digest[..16].to_vec();
    serial[0] &= 0x7f;
    SerialNumber::from(serial)
}

fn rcgen_keypair(key: &SigningKey) -> Result<KeyPair> {
    let pem = key
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| anyhow!("PKCS#8 encoding failed: {e}"))?;
    KeyPair::from_pkcs8_pem_and_sign_algo(&pem, &PKCS_ED25519)
        .map_err(|e| anyhow!("rcgen key import failed: {e}"))
}

/// Short fingerprint of the *device* verifying key, used in subject CNs so
/// certificates from different devices are distinguishable at a glance.
fn device_fp(seed: &str) -> Result<String> {
    let vk = crate::verifying_key_from_seed(seed)?;
    Ok(hex::encode(Sha256::digest(vk.as_bytes()))[..12].to_string())
}

/// Build the reproducible device credential chain from the seed.
pub fn credentials_from_seed(seed: &str) -> Result<C2paCredentials> {
    let fp = device_fp(seed)?;
    let ca_key = derived_key(seed, HKDF_INFO_CA)?;
    let leaf_key = derived_key(seed, HKDF_INFO_LEAF)?;

    // Fixed validity keeps the chain reproducible and spares devices an
    // expiry-rotation ceremony; the C2PA validator checks validity against
    // the claim, and the witness chain is the real freshness signal.
    let not_before = date_time_ymd(2026, 1, 1);
    let not_after = date_time_ymd(2126, 1, 1);

    let mut ca_params = CertificateParams::default();
    ca_params.distinguished_name = DistinguishedName::new();
    ca_params
        .distinguished_name
        .push(DnType::CommonName, format!("SecuraCV Device CA {fp}"));
    ca_params
        .distinguished_name
        .push(DnType::OrganizationName, "SecuraCV");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.serial_number = Some(serial_from_key(&ca_key));
    ca_params.not_before = not_before;
    ca_params.not_after = not_after;

    let ca_keypair = rcgen_keypair(&ca_key)?;
    let ca_cert = ca_params
        .self_signed(&ca_keypair)
        .map_err(|e| anyhow!("device CA generation failed: {e}"))?;
    let ca_cert_pem = ca_cert.pem();

    // The signing leaf follows the C2PA certificate profile: non-CA,
    // digitalSignature key usage, an allowed EKU (emailProtection), and an
    // authority key identifier pointing at the device CA.
    let mut leaf_params = CertificateParams::default();
    leaf_params.distinguished_name = DistinguishedName::new();
    leaf_params.distinguished_name.push(
        DnType::CommonName,
        format!("SecuraCV Witness Export Signer {fp}"),
    );
    leaf_params
        .distinguished_name
        .push(DnType::OrganizationName, "SecuraCV");
    leaf_params.is_ca = IsCa::ExplicitNoCa;
    leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::EmailProtection];
    leaf_params.use_authority_key_identifier_extension = true;
    leaf_params.serial_number = Some(serial_from_key(&leaf_key));
    leaf_params.not_before = not_before;
    leaf_params.not_after = not_after;

    let leaf_keypair = rcgen_keypair(&leaf_key)?;
    let issuer = Issuer::new(ca_params, ca_keypair);
    let leaf_cert = leaf_params
        .signed_by(&leaf_keypair, &issuer)
        .map_err(|e| anyhow!("signing-leaf generation failed: {e}"))?;

    let key_pem = leaf_key
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| anyhow!("PKCS#8 encoding failed: {e}"))?;

    // The device-CA binding: the witness chain's own key vouches for this CA.
    let device = crate::signing_key_from_seed(seed)?;
    let ca_sha256: [u8; 32] = Sha256::digest(ca_cert.der()).into();
    let device_ca_binding = {
        use ed25519_dalek::Signer;
        device
            .sign(&device_ca_binding_message(&ca_sha256))
            .to_bytes()
    };

    Ok(C2paCredentials {
        cert_chain_pem: format!("{}{}", leaf_cert.pem(), ca_cert_pem),
        ca_cert_pem,
        device_public_key: device.verifying_key().to_bytes(),
        device_ca_binding,
        key_pem: Zeroizing::new(key_pem.to_string()),
    })
}

/// Decode one PEM block to DER.
pub(crate) fn pem_to_der(pem: &str) -> Result<Vec<u8>> {
    let body: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    base64_decode(&body).ok_or_else(|| anyhow!("invalid PEM"))
}

/// Minimal strict base64 decoder (standard alphabet, `=` padding). Avoids a
/// new dependency for the one PEM-body decode a fingerprint needs.
pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let trimmed = bytes
        .strip_suffix(b"==")
        .unwrap_or_else(|| bytes.strip_suffix(b"=").unwrap_or(&bytes));
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    for chunk in trimmed.chunks(4) {
        let mut acc: u32 = 0;
        for &c in chunk {
            acc = (acc << 6) | val(c)?;
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]),
            3 => {
                acc <<= 6;
                out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8]);
            }
            2 => {
                acc <<= 12;
                out.push((acc >> 16) as u8);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Sign a profile-v1 sidecar C2PA manifest over the exact bundle bytes.
///
/// Returns the raw JUMBF manifest store, to be written as `<bundle>.c2pa`.
/// The manifest is checked against every rule of the profile before it is
/// returned (`crate::c2pa_profile::check_manifest`, anchored on the
/// credentials' own CA and held to their own device key); a manifest that
/// fails any rule is an error, never written.
pub fn sign_export_sidecar(
    bundle_bytes: &[u8],
    credentials: &C2paCredentials,
    inputs: &ProfileInputs,
) -> Result<Vec<u8>> {
    let (definition, extra) = profile_definition(bundle_bytes, credentials, inputs)?;
    let manifest = sign_definition(bundle_bytes, credentials, definition, &extra, 1)?;

    let report = crate::c2pa_profile::check_manifest(
        &manifest,
        bundle_bytes,
        Some(&credentials.ca_cert_pem),
        Some(&credentials.device_public_key),
    )?;
    if !report.conforms {
        return Err(anyhow!(
            "refusing to write a manifest outside the witness-manifest profile v1: {}",
            report.failures().join("; ")
        ));
    }
    Ok(manifest)
}

/// The profile manifest definition and the witness assertion, before
/// signing: what [`sign_export_sidecar`] signs. Shared with the tests, which
/// alter one part to build a manifest outside the profile.
pub(crate) fn profile_definition(
    bundle_bytes: &[u8],
    credentials: &C2paCredentials,
    inputs: &ProfileInputs,
) -> Result<(serde_json::Value, Vec<(String, serde_json::Value)>)> {
    let bundle_sha256: [u8; 32] = Sha256::digest(bundle_bytes).into();
    let uuid = derive_instance_uuid(&inputs.receipt_entry_hash, &bundle_sha256);
    let ca_sha256 = hex::encode(Sha256::digest(pem_to_der(&credentials.ca_cert_pem)?));
    let binding = WitnessBindingV2 {
        receipt_entry_hash: hex::encode(inputs.receipt_entry_hash),
        artifact_hash: hex::encode(inputs.artifact_hash),
        device_public_key: hex::encode(credentials.device_public_key),
        auth_mode: inputs.auth_mode.as_str().to_string(),
        ruleset_id: inputs.ruleset_id.clone(),
        kernel_version: inputs.kernel_version.clone(),
        profile: PROFILE_ID.to_string(),
        binding_version: 2,
        ruleset_hash: hex::encode(inputs.ruleset_hash),
        instance_id: uuid.clone(),
        device_ca_sha256: ca_sha256,
        device_ca_binding: hex::encode(credentials.device_ca_binding),
    };

    let mut actions = vec![serde_json::json!({
        "action": "c2pa.created",
        "digitalSourceType": DIGITAL_SOURCE_TYPE,
        "parameters": { RULESET_HASH_PARAM: binding.ruleset_hash },
    })];
    for r in &inputs.redactions {
        actions.push(serde_json::json!({
            "action": "c2pa.redacted",
            "reason": r.reason.as_str(),
            "changes": [{ "region": r.region }],
        }));
    }
    let definition = serde_json::json!({
        "claim_generator_info": [{
            "name": CLAIM_GENERATOR_NAME,
            "version": inputs.kernel_version,
        }],
        "title": PROFILE_TITLE,
        "format": "application/json",
        "instance_id": format!("xmp.iid:{uuid}"),
        "label": format!("urn:c2pa:{uuid}"),
        "assertions": [{
            "label": "c2pa.actions",
            "data": { "actions": actions }
        }]
    });
    let binding_value = serde_json::to_value(&binding)?;
    Ok((
        definition,
        vec![(WITNESS_ASSERTION_LABEL_V2.to_string(), binding_value)],
    ))
}

/// Sign `definition` plus `extra` assertions and `hard_bindings` copies of
/// the whole-file data hash, with no profile check. The profile writer and
/// the tests (which build manifests outside the profile on purpose) share it.
pub(crate) fn sign_definition(
    bundle_bytes: &[u8],
    credentials: &C2paCredentials,
    definition: serde_json::Value,
    extra: &[(String, serde_json::Value)],
    hard_bindings: usize,
) -> Result<Vec<u8>> {
    sign_definition_with(
        bundle_bytes,
        credentials,
        definition,
        extra,
        hard_bindings,
        None,
    )
}

/// [`sign_definition`], with the claim signature time-stamped through
/// `requester` when one is given.
pub(crate) fn sign_definition_with(
    bundle_bytes: &[u8],
    credentials: &C2paCredentials,
    definition: serde_json::Value,
    extra: &[(String, serde_json::Value)],
    hard_bindings: usize,
    requester: Option<TimeStampRequester>,
) -> Result<Vec<u8>> {
    let signer = create_signer::from_keys(
        credentials.cert_chain_pem.as_bytes(),
        credentials.key_pem.as_bytes(),
        SigningAlg::Ed25519,
        None, // the crate never contacts a TSA itself; see `StampingSigner`
    )
    .map_err(|e| anyhow!("C2PA signer construction failed: {e}"))?;

    // The builder signs with the signer its context carries.
    let context = match requester {
        None => Context::new().with_signer(signer),
        Some(request) => Context::new().with_signer(StampingSigner {
            inner: signer,
            request,
        }),
    };
    let mut builder = Builder::from_context(context)
        .with_definition(definition.to_string())
        .map_err(|e| anyhow!("C2PA manifest definition rejected: {e}"))?;
    builder.set_no_embed(true);
    for (label, value) in extra {
        builder
            .add_assertion(label.as_str(), value)
            .map_err(|e| anyhow!("assertion {label} rejected: {e}"))?;
    }

    // Sidecar binding: hash the complete bundle file, no exclusions — the
    // manifest lives outside the asset, so every byte is covered. A sidecar
    // reserves no space in the asset, so it takes the direct (no-placeholder)
    // signing path, which needs this real hard binding in place first.
    for _ in 0..hard_bindings {
        let mut data_hash = DataHash::new(HARD_BINDING_NAME, "sha256");
        data_hash.set_hash(Sha256::digest(bundle_bytes).to_vec());
        builder
            .add_assertion(DataHash::LABEL, &data_hash)
            .map_err(|e| anyhow!("C2PA data-hash binding rejected: {e}"))?;
    }

    builder
        .sign_embeddable("application/c2pa")
        .map_err(|e| anyhow!("C2PA signing failed: {e}"))
}

/// Asks a Time Stamping Authority to time-stamp a SHA-256 digest and returns
/// its DER `TimeStampResp`. The kernel's own client is
/// [`kernel_tsa_requester`] (feature `tsa`); tests pass a local TSA. Nothing
/// in the `c2pa` crate contacts a TSA: the C2PA signer hands this function
/// the digest of what it wants stamped, and that is the only network path.
pub type TimeStampRequester = std::sync::Arc<dyn Fn(&[u8; 32]) -> Result<Vec<u8>> + Send + Sync>;

/// What [`sign_export_sidecar_time_stamped`] needs: a requester, and the TSA
/// anchor (PEM) the token it brings back must chain to.
#[derive(Clone)]
pub struct ClaimTimeStamp {
    /// Fetches the token.
    pub request: TimeStampRequester,
    /// The TSA anchor the writer checks the token against before it writes
    /// it (profile rule 24, anchored).
    pub tsa_anchor_pem: String,
}

/// A C2PA signer that time-stamps its claim signature through a
/// [`TimeStampRequester`]. The `c2pa` crate asks for the time stamp after it
/// has signed (the C2PA v2 countersignature form, `sigTst2`), passing the
/// COSE `CounterSignature` structure over the signature; this signer sends
/// its SHA-256 and hands the reply back for the crate to embed.
pub(crate) struct StampingSigner {
    pub(crate) inner: c2pa::BoxedSigner,
    pub(crate) request: TimeStampRequester,
}

impl c2pa::Signer for StampingSigner {
    fn sign(&self, data: &[u8]) -> c2pa::Result<Vec<u8>> {
        self.inner.sign(data)
    }
    fn alg(&self) -> SigningAlg {
        self.inner.alg()
    }
    fn certs(&self) -> c2pa::Result<Vec<Vec<u8>>> {
        self.inner.certs()
    }
    fn reserve_size(&self) -> usize {
        self.inner.reserve_size() + crate::c2pa_time_stamp::TIME_STAMP_RESERVE
    }
    fn send_timestamp_request(
        &self,
        message: &[u8],
        _context: &Context,
    ) -> Option<c2pa::Result<Vec<u8>>> {
        let digest: [u8; 32] = Sha256::digest(message).into();
        Some((self.request)(&digest).map_err(|e| c2pa::Error::OtherError(e.into())))
    }
}

/// [`sign_export_sidecar`], with the claim signature carrying an RFC 3161
/// time stamp (profile v1 revision 1, `spec/c2pa_witness_profile_v1.md`
/// §12). The manifest is checked against every rule, with rule 24 anchored
/// on `time_stamp.tsa_anchor_pem`: a token that does not cover the claim
/// signature, or whose TSA does not chain to that anchor, is an error and no
/// manifest is returned. The caller decides what to do then;
/// `export_events` writes the sidecar without a token and says so.
pub fn sign_export_sidecar_time_stamped(
    bundle_bytes: &[u8],
    credentials: &C2paCredentials,
    inputs: &ProfileInputs,
    time_stamp: &ClaimTimeStamp,
) -> Result<Vec<u8>> {
    let (definition, extra) = profile_definition(bundle_bytes, credentials, inputs)?;
    let manifest = sign_definition_with(
        bundle_bytes,
        credentials,
        definition,
        &extra,
        1,
        Some(time_stamp.request.clone()),
    )?;
    let report = crate::c2pa_profile::check_manifest_with(
        &manifest,
        bundle_bytes,
        &crate::c2pa_profile::CheckInputs {
            anchor_pem: Some(&credentials.ca_cert_pem),
            device_key: Some(&credentials.device_public_key),
            tsa_anchor_pem: Some(&time_stamp.tsa_anchor_pem),
            detached_time_stamp: None,
        },
    )?;
    if !report.conforms {
        return Err(anyhow!(
            "refusing to write a time-stamped manifest outside the witness-manifest profile \
             v1: {}",
            report.failures().join("; ")
        ));
    }
    if !carries_checked_claim_time_stamp(&report) {
        return Err(anyhow!(
            "the time-stamped manifest carries no token checked against the TSA anchor"
        ));
    }
    Ok(manifest)
}

/// Whether a report shows exactly one time stamp, on the claim signature,
/// whose TSA chained to the supplied TSA anchor, with rule 24 passing.
/// Rule 24's verdict alone does not say so: a time stamp is optional, so
/// the rule also passes a manifest that carries none.
fn carries_checked_claim_time_stamp(report: &crate::c2pa_profile::ProfileReport) -> bool {
    let [only] = report.time_stamps.as_slice() else {
        return false;
    };
    only.placement == crate::c2pa_time_stamp::PLACEMENT_CLAIM_SIGNATURE
        && only.tsa_trust.as_deref() == Some("trusted")
        && report.time_stamp_verdict() == Some(crate::c2pa_profile::Verdict::Pass)
}

/// The kernel's RFC 3161 client as a [`TimeStampRequester`]: a fresh nonce,
/// `crate::tsa::build_request` (certificate requested), a POST through
/// `crate::tsa::fetch_timestamp` (https unless `allow_http`), and the reply
/// held to the digest, the nonce and, when given, the anchor policy entry's
/// `cert_sha256` pins (`crate::c2pa_time_stamp::check_reply`) before the
/// C2PA signer sees it. Network use is this call and nothing else.
#[cfg(feature = "tsa")]
pub fn kernel_tsa_requester(
    url: String,
    allow_http: bool,
    cert_sha256_pins: Vec<String>,
) -> TimeStampRequester {
    std::sync::Arc::new(move |digest: &[u8; 32]| {
        let nonce = crate::tsa::random_nonce();
        let query = crate::tsa::build_request(digest, Some(&nonce), true);
        let reply = crate::tsa::fetch_timestamp(&url, &query, allow_http)?;
        crate::c2pa_time_stamp::check_reply(&reply, digest, Some(&nonce), &cert_sha256_pins)?;
        Ok(reply)
    })
}

/// Outcome of verifying a sidecar manifest against bundle bytes.
#[derive(Debug)]
pub struct SidecarReport {
    /// Overall C2PA validation state (`Trusted` when the chain roots in the
    /// supplied anchor, `Valid` when consistent but unanchored).
    pub state: ValidationState,
    /// Manifest title, when present.
    pub title: Option<String>,
    /// The recovered witness binding (its v1 fields), when present and
    /// well-formed — from a v1 or a v2 witness assertion.
    pub binding: Option<WitnessBinding>,
    /// The full profile-v1 witness binding, when the manifest carries one.
    /// `None` for a pre-profile (v1) sidecar.
    pub binding_v2: Option<WitnessBindingV2>,
    /// Signature issuer common name, when present.
    pub issuer: Option<String>,
}

/// Verify `manifest_bytes` (a sidecar JUMBF store) against `bundle_bytes`,
/// trusting `ca_anchor_pem` as the root. Hard-fails on any validation error
/// (hash mismatch, bad signature, malformed manifest); an untrusted-but-
/// consistent manifest is returned with `state == ValidationState::Valid`
/// so the caller can decide how to present it.
pub fn verify_export_sidecar(
    manifest_bytes: &[u8],
    bundle_bytes: &[u8],
    ca_anchor_pem: &str,
) -> Result<SidecarReport> {
    let settings = Settings::new()
        .with_json(
            &serde_json::json!({
                "trust": { "user_anchors": ca_anchor_pem },
                "verify": { "verify_trust": true },
            })
            .to_string(),
        )
        .map_err(|e| anyhow!("C2PA trust settings rejected: {e}"))?;
    let context = Context::new()
        .with_settings(settings)
        .map_err(|e| anyhow!("C2PA context rejected: {e}"))?;

    let reader = Reader::from_context(context)
        .with_manifest_data_and_stream(
            manifest_bytes,
            "application/json",
            Cursor::new(bundle_bytes),
        )
        .map_err(|e| anyhow!("C2PA validation failed: {e}"))?;

    let state = reader.validation_state();
    if state == ValidationState::Invalid {
        let detail = reader
            .validation_status()
            .map(|statuses| {
                statuses
                    .iter()
                    .map(|s| s.code().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|| "unknown".to_string());
        return Err(anyhow!("TAMPER: C2PA validation failed: {detail}"));
    }

    let manifest = reader
        .active_manifest()
        .ok_or_else(|| anyhow!("C2PA manifest store has no active manifest"))?;
    let binding = manifest
        .assertions()
        .iter()
        .find(|a| a.label().starts_with(WITNESS_ASSERTION_LABEL))
        .and_then(|a| a.to_assertion::<WitnessBinding>().ok());
    // Whether the profile applies is decided by the label, never by whether
    // the v2 fields happen to parse: a `witness_v2` assertion that is missing
    // a v2 field, or carries one this build does not know, is refused rather
    // than read as a pre-profile sidecar (which would skip every profile rule).
    let binding_v2 = match manifest
        .assertions()
        .iter()
        .find(|a| a.label() == WITNESS_ASSERTION_LABEL_V2)
    {
        None => None,
        Some(a) => Some(a.to_assertion::<WitnessBindingV2>().map_err(|e| {
            anyhow!(
                "TAMPER: C2PA manifest carries a malformed {WITNESS_ASSERTION_LABEL_V2} \
                 assertion: {e}"
            )
        })?),
    };

    Ok(SidecarReport {
        state,
        title: manifest.title().map(str::to_string),
        binding,
        binding_v2,
        issuer: manifest.signature_info().and_then(|s| s.issuer.clone()),
    })
}

/// Convenience: derive the CA anchor PEM straight from a seed (what
/// `export_verify --device-key-seed` uses when no anchor file is given).
pub fn ca_anchor_from_seed(seed: &str) -> Result<String> {
    Ok(credentials_from_seed(seed)?.ca_cert_pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "devkey:test:c2pa-0123456789abcdef0123456789abcdef";
    const OTHER_SEED: &str = "devkey:test:c2pa-fedcba9876543210fedcba9876543210";

    /// Test hashes derived at runtime (never a literal that reads as key
    /// material).
    fn h(tag: &str) -> [u8; 32] {
        Sha256::digest(tag.as_bytes()).into()
    }

    fn test_inputs() -> ProfileInputs {
        ProfileInputs {
            receipt_entry_hash: h("receipt"),
            artifact_hash: h("artifact"),
            auth_mode: AuthMode::SelfExport,
            ruleset_id: "ruleset:v0.1".to_string(),
            ruleset_hash: h("ruleset"),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
            redactions: Vec::new(),
        }
    }

    fn v1_binding() -> WitnessBinding {
        WitnessBinding {
            receipt_entry_hash: hex::encode(h("receipt")),
            artifact_hash: hex::encode(h("artifact")),
            device_public_key: hex::encode(h("device")),
            auth_mode: "self_export".to_string(),
            ruleset_id: "ruleset:v0.1".to_string(),
            kernel_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    #[test]
    fn credentials_are_deterministic_and_domain_separated() {
        let a = credentials_from_seed(SEED).expect("credentials");
        let b = credentials_from_seed(SEED).expect("credentials");
        // Reproducible: the anchor can always be re-derived from the seed.
        assert_eq!(a.cert_chain_pem, b.cert_chain_pem);
        assert_eq!(a.ca_cert_pem, b.ca_cert_pem);
        assert_eq!(a.ca_fingerprint().unwrap(), b.ca_fingerprint().unwrap());
        assert_eq!(a.device_ca_binding, b.device_ca_binding);
        // Different seed → different chain.
        let c = credentials_from_seed(OTHER_SEED).expect("credentials");
        assert_ne!(a.ca_cert_pem, c.ca_cert_pem);
        // Domain separation: no C2PA key ever equals the device identity key.
        let device = crate::signing_key_from_seed(SEED).unwrap();
        for info in [HKDF_INFO_LEAF, HKDF_INFO_CA] {
            let derived = derived_key(SEED, info).unwrap();
            assert_ne!(derived.to_bytes(), device.to_bytes());
        }
        assert_ne!(
            derived_key(SEED, HKDF_INFO_LEAF).unwrap().to_bytes(),
            derived_key(SEED, HKDF_INFO_CA).unwrap().to_bytes()
        );
    }

    #[test]
    fn device_ca_binding_verifies_under_the_device_key() {
        use ed25519_dalek::Verifier;
        let creds = credentials_from_seed(SEED).expect("credentials");
        let device = crate::verifying_key_from_seed(SEED).unwrap();
        assert_eq!(creds.device_public_key, device.to_bytes());
        let ca: [u8; 32] = hex::decode(creds.ca_fingerprint().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let sig = ed25519_dalek::Signature::from_bytes(&creds.device_ca_binding);
        assert!(device.verify(&device_ca_binding_message(&ca), &sig).is_ok());
        // Another device's CA is not vouched for.
        let other = credentials_from_seed(OTHER_SEED).unwrap();
        let other_ca: [u8; 32] = hex::decode(other.ca_fingerprint().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        assert!(device
            .verify(&device_ca_binding_message(&other_ca), &sig)
            .is_err());
    }

    #[test]
    fn instance_id_is_derived_and_uuid_v4_shaped() {
        let a = derive_instance_uuid(&h("receipt"), &h("bundle"));
        assert_eq!(a, derive_instance_uuid(&h("receipt"), &h("bundle")));
        assert_ne!(a, derive_instance_uuid(&h("receipt2"), &h("bundle")));
        assert_ne!(a, derive_instance_uuid(&h("receipt"), &h("bundle2")));
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4", "version nibble");
        assert!("89ab".contains(&a[19..20]), "variant bits");
    }

    #[test]
    fn sidecar_roundtrip_verifies_trusted() {
        let creds = credentials_from_seed(SEED).expect("credentials");
        let bundle = br#"{"artifact":{"batches":[]},"note":"test bundle"}"#;
        let manifest = sign_export_sidecar(bundle, &creds, &test_inputs()).expect("sign sidecar");

        let report =
            verify_export_sidecar(&manifest, bundle, &creds.ca_cert_pem).expect("verify sidecar");
        assert_eq!(report.state, ValidationState::Trusted);
        // A v1 reader reads the v2 assertion's v1 fields.
        let binding = report.binding.expect("witness binding present");
        assert_eq!(binding.receipt_entry_hash, hex::encode(h("receipt")));
        assert_eq!(binding.artifact_hash, hex::encode(h("artifact")));
        assert_eq!(binding.auth_mode, "self_export");
        let v2 = report.binding_v2.expect("profile binding present");
        assert_eq!(v2.profile, PROFILE_ID);
        assert_eq!(v2.ruleset_hash, hex::encode(h("ruleset")));
        assert_eq!(report.title.as_deref(), Some(PROFILE_TITLE));
    }

    #[test]
    fn a_manifest_with_no_token_is_not_a_time_stamped_one() {
        // Rule 24 passes a manifest that carries no time stamp (one is
        // optional), with or without a TSA anchor. The time-stamped writer's
        // own acceptance check must not read that pass as "stamped".
        let creds = credentials_from_seed(SEED).expect("credentials");
        let bundle = br#"{"artifact":{"batches":[]},"note":"test bundle"}"#;
        let manifest = sign_export_sidecar(bundle, &creds, &test_inputs()).expect("sign sidecar");
        let report = crate::c2pa_profile::check_manifest_with(
            &manifest,
            bundle,
            &crate::c2pa_profile::CheckInputs {
                anchor_pem: Some(&creds.ca_cert_pem),
                device_key: Some(&creds.device_public_key),
                // Any certificate: with no token there is nothing to chain.
                tsa_anchor_pem: Some(&creds.ca_cert_pem),
                detached_time_stamp: None,
            },
        )
        .expect("check");
        assert!(report.conforms, "{:?}", report.failures());
        assert!(report.time_stamps.is_empty());
        assert_eq!(
            report.time_stamp_verdict(),
            Some(crate::c2pa_profile::Verdict::Pass),
            "rule 24 passes with nothing to check"
        );
        assert!(!carries_checked_claim_time_stamp(&report));
    }

    #[test]
    fn pre_profile_v1_sidecar_still_verifies() {
        // A sidecar as the pre-profile writer made it: the v1 assertion
        // label, a caller title, no instance id derivation.
        let creds = credentials_from_seed(SEED).expect("credentials");
        let bundle = br#"{"artifact":{"batches":[]}}"#;
        let definition = serde_json::json!({
            "claim_generator_info": [{"name": CLAIM_GENERATOR_NAME, "version": "0.1"}],
            "title": "legacy export",
            "format": "application/json",
            "assertions": [{"label": "c2pa.actions", "data": {"actions": [{
                "action": "c2pa.created",
                "digitalSourceType": DIGITAL_SOURCE_TYPE,
            }]}}]
        });
        let manifest = sign_definition(
            bundle,
            &creds,
            definition,
            &[(
                WITNESS_ASSERTION_LABEL.to_string(),
                serde_json::to_value(v1_binding()).unwrap(),
            )],
            1,
        )
        .expect("sign v1");
        let report = verify_export_sidecar(&manifest, bundle, &creds.ca_cert_pem).expect("verify");
        assert_eq!(report.state, ValidationState::Trusted);
        assert_eq!(report.binding, Some(v1_binding()));
        assert!(report.binding_v2.is_none());
        // And the profile checker refuses it as outside the profile.
        let check = crate::c2pa_profile::check_manifest(
            &manifest,
            bundle,
            Some(&creds.ca_cert_pem),
            Some(&creds.device_public_key),
        )
        .unwrap();
        assert!(!check.conforms);
        assert!(check.failed_names().contains(&"witness_binding_v2"));
    }

    #[test]
    fn malformed_profile_binding_is_refused_not_read_as_v1() {
        // The v1 fields under the profile's label: a reader that let the v2
        // parse failure fall back to "pre-profile" would skip every rule.
        let creds = credentials_from_seed(SEED).expect("credentials");
        let bundle = br#"{"artifact":{"batches":[]}}"#;
        let definition = serde_json::json!({
            "claim_generator_info": [{"name": CLAIM_GENERATOR_NAME, "version": "0.1"}],
            "title": PROFILE_TITLE,
            "format": "application/json",
            "assertions": [{"label": "c2pa.actions", "data": {"actions": [{
                "action": "c2pa.created",
                "digitalSourceType": DIGITAL_SOURCE_TYPE,
            }]}}]
        });
        let manifest = sign_definition(
            bundle,
            &creds,
            definition,
            &[(
                WITNESS_ASSERTION_LABEL_V2.to_string(),
                serde_json::to_value(v1_binding()).unwrap(),
            )],
            1,
        )
        .expect("sign");
        let err = verify_export_sidecar(&manifest, bundle, &creds.ca_cert_pem)
            .unwrap_err()
            .to_string();
        assert!(err.contains("malformed org.securacv.witness_v2"), "{err}");
    }

    #[test]
    fn tampered_bundle_is_rejected() {
        let creds = credentials_from_seed(SEED).expect("credentials");
        let bundle = br#"{"artifact":{"batches":[]},"note":"test bundle"}"#.to_vec();
        let manifest = sign_export_sidecar(&bundle, &creds, &test_inputs()).expect("sign sidecar");

        let mut tampered = bundle.clone();
        *tampered.last_mut().unwrap() ^= 0x01;
        let err = verify_export_sidecar(&manifest, &tampered, &creds.ca_cert_pem)
            .expect_err("tamper must fail");
        assert!(err.to_string().contains("TAMPER"), "got: {err}");
    }

    #[test]
    fn wrong_anchor_is_not_trusted() {
        let creds = credentials_from_seed(SEED).expect("credentials");
        let wrong = credentials_from_seed(OTHER_SEED).expect("credentials");
        let bundle = br#"{"artifact":{"batches":[]}}"#;
        let manifest = sign_export_sidecar(bundle, &creds, &test_inputs()).expect("sign sidecar");

        // Consistent manifest, wrong root: must not report Trusted. (An Err
        // outcome — validators that treat an unanchored chain as a hard
        // failure — is also an acceptable non-Trusted result.)
        if let Ok(report) = verify_export_sidecar(&manifest, bundle, &wrong.ca_cert_pem) {
            assert_ne!(report.state, ValidationState::Trusted);
        }
    }

    #[test]
    fn base64_decoder_matches_expectations() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVsbG8h").unwrap(), b"hello!");
        assert_eq!(base64_decode("aA==").unwrap(), b"h");
        assert!(base64_decode("a!b").is_none());
    }
}
