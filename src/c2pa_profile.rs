//! The C2PA witness-manifest profile v1 checker (feature `c2pa-export`).
//!
//! Normative text: `spec/c2pa_witness_profile_v1.md`. Every rule there has a
//! number and a stable failure name, listed once in [`RULES`]; this module
//! checks a manifest against all of them and reports each verdict.
//!
//! The check runs in two layers:
//!
//! 1. [`inspect`] hands the manifest and the bundle bytes to the `c2pa`
//!    crate's reader (signature, hashed-URI and data-hash validation) and
//!    reduces the result to a [`ProfileView`]: the claim's fields, every
//!    assertion label and its decoded data, the signature algorithm, the
//!    certificate chain and the reader's verdict. The view is deterministic
//!    for a given manifest (the per-assertion salts the crate writes are not
//!    in it), which is what the committed fixture pins.
//! 2. [`check_view`] applies the profile rules to the view. It is pure, so
//!    every rule's negative test mutates a conforms view and checks one
//!    rule fails.
//!
//! [`check_manifest`] runs both. The `c2pa_profile` binary refuses (exit 1)
//! anything that is not conforms, and anything the reader cannot read.
//!
//! What this does not establish: that a stock C2PA validator reads the
//! manifest the same way. No other validator was run against these rules;
//! the spec says which C2PA version the rules were written against and what
//! was not checked.

use crate::c2pa_export::{
    base64_decode, derive_frame_instance_uuid, derive_instance_uuid, device_ca_binding_message,
    pem_to_der, DisclosedFrame as FrameAssertion, WitnessBindingV2, CLAIM_GENERATOR_NAME,
    DIGITAL_SOURCE_TYPE, FRAME_ASSERTION_LABEL, FRAME_HARD_BINDING_NAME, FRAME_TITLE,
    HARD_BINDING_NAME, PROFILE_ID, PROFILE_TITLE, REDACTION_REASONS, REGION_RANGE_TYPES,
    RULESET_HASH_PARAM, WITNESS_ASSERTION_LABEL_V2,
};
use crate::c2pa_time_stamp::{self, TimeStampView};
use anyhow::{anyhow, Result};
use c2pa::{settings::Settings, Context, Reader};
use ed25519_dalek::Signature;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Cursor;

/// Every profile rule: number, stable failure name, one-line statement. The
/// spec's §9 table and the checker's output use exactly these numbers and
/// names; the spec words some statements at more length.
pub const RULES: [(u8, &str, &str); 29] = [
    (1, "single_manifest", "the store holds exactly one manifest"),
    (2, "claim_v2", "the claim is a C2PA v2 claim"),
    (
        3,
        "signature_valid",
        "the claim signature, hashed URIs and data hash validate",
    ),
    (
        4,
        "device_chain",
        "Ed25519, signed by a two-certificate chain: a non-CA leaf issued by a self-signed device CA",
    ),
    (
        5,
        "device_ca_binding",
        "the device identity key signed the device CA's SHA-256",
    ),
    (
        6,
        "anchor_trusted",
        "with an anchor supplied, the chain validates to Trusted",
    ),
    (
        7,
        "fixed_generator",
        "claim_generator_info is the kernel's name and the bound kernel version",
    ),
    (
        8,
        "fixed_title",
        "the title is the fixed title of the manifest's kind",
    ),
    (
        9,
        "instance_id_derived",
        "instanceID, the manifest label and the binding carry the derived instance id",
    ),
    (
        10,
        "single_hard_binding",
        "exactly one hard binding, and it is c2pa.hash.data",
    ),
    (
        11,
        "whole_file_binding",
        "the hard binding is SHA-256 over the whole bundle with no exclusion, or over the whole PNG but its one manifest chunk; no other key, its padding zero bytes",
    ),
    (
        12,
        "no_metadata",
        "no EXIF, GPS, IPTC, XMP or other metadata assertion",
    ),
    (13, "no_thumbnail", "no thumbnail of any kind"),
    (14, "no_soft_binding", "no soft binding"),
    (
        15,
        "countersignature_absent",
        "at most one time stamp: one RFC 3161 token in sigTst2 on the claim signature, or one detached; no time-stamp assertion",
    ),
    (
        16,
        "closed_assertion_set",
        "no assertion outside the profile's set, and no redacted assertion",
    ),
    (
        17,
        "created_with_ruleset",
        "the first action is c2pa.created (export) or c2pa.opened (frame) carrying the bound ruleset_hash",
    ),
    (
        18,
        "closed_actions",
        "one actions assertion, holding its actions and no other key; only the kind's first action, c2pa.converted (frame, second, once) and c2pa.redacted, with the profile's keys",
    ),
    (
        19,
        "redaction_typed",
        "every declared redaction carries a reason from the closed set",
    ),
    (
        20,
        "redaction_region_map",
        "every declared redaction carries a region map of admitted range types",
    ),
    (
        21,
        "no_precise_time",
        "no time field, and no date-time off a 10-minute boundary, in any assertion",
    ),
    (
        22,
        "witness_binding_v2",
        "exactly one org.securacv.witness_v2 assertion, well-formed",
    ),
    (
        23,
        "ingredient_by_hash_only",
        "at most one ingredient: parentOf, carrying no manifest (export: by claim-signature hash; frame: by its derived instance id)",
    ),
    (
        24,
        "time_stamp_checked",
        "a time stamp present covers its bytes, its TSA signature checks, its genTime is in bounds; with a TSA anchor, its TSA chains to it",
    ),
    (
        25,
        "frame_png_well_formed",
        "frame: a PNG of IHDR, one caBX, IDAT..., IEND, every CRC intact, 8-bit RGB, not interlaced, nothing after IEND, the IDAT data one zlib stream of exactly the image",
    ),
    (
        26,
        "frame_no_metadata_chunks",
        "frame: no PNG chunk but IHDR, caBX, IDAT and IEND (no text, time, EXIF or other ancillary chunk)",
    ),
    (
        27,
        "frame_declared",
        "frame: exactly one org.securacv.disclosed_frame_v1, well-formed, its format, pixel format and size the PNG's",
    ),
    (
        28,
        "frame_pixels_bound",
        "frame: the decoded pixels hash to the declared frame_sha256",
    ),
    (
        29,
        "frame_parent_bound",
        "frame: one parentOf ingredient, its instance id derived from the binding's receipt_entry_hash, opened by the first action by the claim's own reference; auth_mode break_glass",
    ),
];

/// How many rules apply to an export manifest (the sidecar kind): rules 1
/// to 24. Rules 25 to 29 apply to a frame only and are not reported for an
/// export, so an export report is the one a revision-1 checker wrote.
pub const EXPORT_RULE_COUNT: usize = 24;

/// The revision whose rules an export report applies (the last revision
/// that changed what an export manifest is checked by). Revision 2 added a
/// manifest kind and changed nothing an export is checked by.
pub const EXPORT_RULES_REVISION: u32 = 1;

/// The `kind` a frame report carries (an export report carries none).
pub const KIND_DISCLOSED_FRAME: &str = "disclosed_frame";

/// The profile revision this checker implements. Revision 1 (item 6's CC3)
/// admits one RFC 3161 time stamp (rules 15 and 24,
/// `spec/c2pa_witness_profile_v1.md` §12); revision 2 (item 6's CC4) adds
/// the disclosed-frame kind (rules 25 to 29, §13). Every manifest that
/// conformed to an earlier revision conforms to the later ones, and an
/// export manifest's report is unchanged by revision 2
/// ([`EXPORT_RULES_REVISION`]). Rule numbers never move: a revision appends
/// rules and may only widen what an existing rule admits.
pub const PROFILE_REVISION: u32 = 2;

/// The verdict of one rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Verdict {
    /// The rule holds.
    Pass,
    /// The rule is broken: the manifest is outside the profile.
    Fail,
    /// Rule 6, when no anchor was supplied, and rule 24, when a time stamp
    /// is present but no TSA anchor was supplied: not a failure, and not a
    /// claim of trust either.
    NotAnchored,
    /// Rule 5 only, when no device key was supplied: the device-CA binding
    /// verifies under the key the manifest itself names, which shows the
    /// manifest agrees with itself and nothing about whose device it is.
    /// Not a failure, and not a claim of identity.
    NotPinned,
}

/// One rule's outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleOutcome {
    /// Rule number (spec §9).
    pub number: u8,
    /// Stable failure name.
    pub name: String,
    /// The verdict.
    pub verdict: Verdict,
    /// Why, in one line (deterministic for a given manifest).
    pub detail: String,
}

/// The checker's report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileReport {
    /// Always [`PROFILE_ID`].
    pub profile: String,
    /// True when no rule failed.
    pub conforms: bool,
    /// The profile revision whose rules this report applied: the last
    /// revision that changed the rules of the manifest's kind
    /// ([`EXPORT_RULES_REVISION`] for an export, [`PROFILE_REVISION`] for a
    /// frame). Absent (read as 0) in a report written before revision 1.
    #[serde(default)]
    pub revision: u32,
    /// The manifest kind, for a kind other than the export sidecar:
    /// [`KIND_DISCLOSED_FRAME`]. Absent for an export.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub kind: Option<String>,
    /// Whether a trust anchor was supplied (rule 6).
    pub anchored: bool,
    /// Set when the witness binding names a later profile than this build
    /// knows (`securacv-c2pa-witness-profile:v2` or later): such a manifest
    /// is not checked here, `rules` is empty and `conforms` is false.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub newer_profile: Option<String>,
    /// Every rule, in number order.
    pub rules: Vec<RuleOutcome>,
    /// The time stamps rule 24 read (on the claim signature, or detached),
    /// as the checker saw them. Empty, and left out of the JSON, when there
    /// is none.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub time_stamps: Vec<TimeStampView>,
}

impl ProfileReport {
    /// Rule 24's verdict, when the report has one.
    pub fn time_stamp_verdict(&self) -> Option<Verdict> {
        self.rules
            .iter()
            .find(|r| r.number == 24)
            .map(|r| r.verdict)
    }

    /// The time-stamp line: one line saying whether the manifest carries a
    /// time stamp, its `genTime` and TSA, and how far it was checked. It
    /// says "checked against the pinned TSA certificate" when rule 24 passed
    /// anchored, never "verified": a TSA signs with RSA or ECDSA over X.509.
    pub fn time_stamp_line(&self) -> String {
        let verdict = self.time_stamp_verdict();
        let Some(ts) = self.time_stamps.first() else {
            return "time stamp: none (no RFC 3161 token on the claim signature and none \
                    supplied detached; the profile does not require one)"
                .to_string();
        };
        let place = if ts.placement == crate::c2pa_time_stamp::PLACEMENT_DETACHED {
            "detached, over the sidecar bytes"
        } else {
            "on the claim signature"
        };
        let (when, tsa) = match &ts.token {
            Some(t) => (
                iso_gen_time(&t.gen_time),
                format!(
                    "TSA {:?}{}",
                    t.tsa_common_name.as_deref().unwrap_or("(no common name)"),
                    t.tsa_signer_sha256
                        .as_deref()
                        .map(|h| format!(", signer certificate sha256:{}…", &h[..16]))
                        .unwrap_or_default()
                ),
            ),
            None => ("unreadable".to_string(), "TSA unknown".to_string()),
        };
        let more = if self.time_stamps.len() > 1 {
            format!(" (and {} more: rule 15)", self.time_stamps.len() - 1)
        } else {
            String::new()
        };
        let state = match verdict {
            Some(Verdict::Pass) => "checked against the pinned TSA certificate".to_string(),
            Some(Verdict::NotAnchored) => "TSA not anchored: the token's signature checks \
                 under the certificate it carries, and no TSA anchor was given to pin it"
                .to_string(),
            _ => "FAILED (rule 24)".to_string(),
        };
        format!("time stamp: genTime {when}, {tsa}, {place}{more} — {state}")
    }
}

/// `YYYYMMDDHHMMSS[.f]Z` as `YYYY-MM-DDTHH:MM:SS[.f]Z`; anything else as is.
fn iso_gen_time(g: &str) -> String {
    let b = g.as_bytes();
    if b.len() >= 15 && b[..14].iter().all(u8::is_ascii_digit) && g.is_ascii() {
        format!(
            "{}-{}-{}T{}:{}:{}{}",
            &g[0..4],
            &g[4..6],
            &g[6..8],
            &g[8..10],
            &g[10..12],
            &g[12..14],
            &g[14..]
        )
    } else {
        g.to_string()
    }
}

impl ProfileReport {
    /// `"<number> <name>: <detail>"` for every failed rule.
    pub fn failures(&self) -> Vec<String> {
        if let Some(newer) = &self.newer_profile {
            return vec![format!(
                "the manifest names {newer}, newer than this build: not checked"
            )];
        }
        self.rules
            .iter()
            .filter(|r| r.verdict == Verdict::Fail)
            .map(|r| format!("{} {}: {}", r.number, r.name, r.detail))
            .collect()
    }

    /// The names of the failed rules.
    pub fn failed_names(&self) -> Vec<&str> {
        self.rules
            .iter()
            .filter(|r| r.verdict == Verdict::Fail)
            .map(|r| r.name.as_str())
            .collect()
    }
}

/// What the profile rules read from a manifest: deterministic for a given
/// manifest, so the fixture can pin it. Byte strings the crate reports in
/// its `b64'…'` form are kept in that form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileView {
    /// Number of manifests in the store.
    pub manifest_count: usize,
    /// The active manifest's label (`urn:c2pa:<uuid>`).
    pub manifest_label: String,
    /// The claim version.
    pub claim_version: u64,
    /// The claim's `instanceID`.
    pub instance_id: String,
    /// The claim's `dc:title`.
    pub title: Option<String>,
    /// The claim's `claim_generator_info`, without the `c2pa` crate's own
    /// `org.contentauth.c2pa_rs` version key (which the crate adds to every
    /// claim it writes, and which would tie the fixture to a crate release).
    pub claim_generator_info: Value,
    /// Labels of every assertion the claim references, in claim order.
    pub assertion_refs: Vec<String>,
    /// Every assertion in the store, by label, decoded.
    pub assertion_store: BTreeMap<String, Value>,
    /// The claim's `redacted_assertions`.
    pub redacted_assertions: Vec<String>,
    /// The signature algorithm, as the crate names it.
    pub signature_alg: Option<String>,
    /// A time on the signature (a time-stamp token), if any.
    pub signature_time: Option<String>,
    /// The signing certificate chain, leaf first, hex DER.
    pub cert_chain: Vec<String>,
    /// The crate's validation state (`Invalid`, `Valid`, `Trusted`).
    pub validation_state: String,
    /// The crate's failure codes for the active manifest.
    pub failure_codes: Vec<String>,
    /// Every RFC 3161 time stamp on the claim signature, then a detached
    /// one when supplied (rules 15 and 24). Empty, and left out of the JSON
    /// (so a view written before revision 1 reads the same), when there is
    /// none.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub time_stamps: Vec<TimeStampView>,
    /// The PNG a frame manifest is embedded in, as rules 11 and 25 to 29
    /// read it ([`inspect_png`]). Absent, and left out of the JSON (so an
    /// export view reads as it did before revision 2), for a sidecar.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub frame: Option<FrameView>,
}

/// What the frame rules read from the PNG itself (rules 11, 25 to 29):
/// deterministic for a given file, so the frame fixture can pin it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameView {
    /// The chunk types, in file order.
    pub chunks: Vec<String>,
    /// The `IHDR` fields, when the header parses.
    pub ihdr: Option<crate::png_chunks::Ihdr>,
    /// The one `caBX` chunk: offset and the bytes it occupies (length field,
    /// type, data, CRC). Absent unless there is exactly one.
    pub manifest_chunk: Option<ByteRange>,
    /// Lowercase hex SHA-256 over every byte of the PNG outside the manifest
    /// chunk: what the hard binding must equal (rule 11).
    pub sha256_outside_manifest_chunk: Option<String>,
    /// What keeps the file from being a frame's PNG (rule 25): the chunk
    /// layout's problems, then, when the layout has none, what keeps the
    /// `IDAT` data from being exactly the image.
    pub png_problems: Vec<String>,
    /// Chunks outside IHDR, caBX, IDAT and IEND (rule 26).
    pub metadata_chunks: Vec<String>,
    /// Lowercase hex SHA-256 of the decoded RGB24 pixels (rule 28).
    pub pixel_sha256: Option<String>,
    /// Why the pixels did not decode, when they did not.
    pub pixel_error: Option<String>,
}

/// A byte range in a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    /// First byte.
    pub start: usize,
    /// Number of bytes.
    pub length: usize,
}

/// The text that stands, in a frame view, for an action's ingredient
/// reference hash equal to the claim's own hashed URI for that ingredient
/// (which the reader validated). The crate salts every assertion box, so the
/// hash itself would make the view differ on every signing.
pub const HASH_EQUALS_CLAIM_REFERENCE: &str = "=claim";

/// The text that stands for any other value there: a hash that is not the
/// claim's for that URL, a URL the claim holds no reference for, or a value
/// that is not a hash. Both texts are the checker's verdict, written over
/// whatever the manifest holds, so a manifest that spells
/// [`HASH_EQUALS_CLAIM_REFERENCE`] itself reads as this one.
pub const HASH_NOT_CLAIM_REFERENCE: &str = "!=claim";

/// What the rules need besides the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckContext {
    /// SHA-256 of the bundle the manifest was read against.
    pub bundle_sha256: [u8; 32],
    /// Whether a trust anchor was supplied to the reader.
    pub anchored: bool,
    /// The witness chain's device verifying key, when the caller holds it
    /// from somewhere other than this manifest: rule 5 is then held to it.
    /// With `None` the binding can only be checked under the key the
    /// manifest names for itself, and rule 5 reads
    /// [`Verdict::NotPinned`].
    pub device_key: Option<[u8; 32]>,
    /// Whether a TSA anchor was supplied to the time-stamp check (rule 24).
    pub tsa_anchored: bool,
    /// The checker's clock (Unix seconds): rule 24 refuses a `genTime` more
    /// than [`MAX_FUTURE_SKEW_S`](crate::c2pa_time_stamp::MAX_FUTURE_SKEW_S)
    /// past it.
    pub now_unix: i64,
}

/// Everything [`check_manifest_with`] takes besides the two files.
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckInputs<'a> {
    /// The device CA (PEM) to judge trust against (rule 6).
    pub anchor_pem: Option<&'a str>,
    /// The device key to hold rule 5 to.
    pub device_key: Option<&'a [u8; 32]>,
    /// The TSA anchor (PEM) to hold a time stamp's TSA to (rule 24).
    pub tsa_anchor_pem: Option<&'a str>,
    /// A detached time stamp over the sidecar bytes (a `TimeStampResp` or a
    /// bare token, DER), when one is supplied.
    pub detached_time_stamp: Option<&'a [u8]>,
}

/// The checker's clock, Unix seconds.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The code the reader reports for a chain not rooted in a supplied anchor;
/// rule 6 judges trust, so rule 3 sets it aside.
const UNTRUSTED_CODE: &str = "signingCredential.untrusted";

/// Read a sidecar manifest against the bundle bytes and reduce it to a
/// [`ProfileView`]. With `anchor_pem`, the reader also judges trust against
/// that anchor. An error means the reader could not read the manifest at
/// all; a manifest it reads but finds invalid comes back as a view whose
/// rule 3 fails.
pub fn inspect(
    manifest_bytes: &[u8],
    bundle_bytes: &[u8],
    anchor_pem: Option<&str>,
) -> Result<ProfileView> {
    inspect_with(manifest_bytes, bundle_bytes, anchor_pem, None, None)
}

/// [`inspect`], and the time stamps: every token on the claim signature,
/// then `detached` (a token over the sidecar bytes) when given, each checked
/// against `tsa_anchor_pem` when given (`crate::c2pa_time_stamp`).
pub fn inspect_with(
    manifest_bytes: &[u8],
    bundle_bytes: &[u8],
    anchor_pem: Option<&str>,
    tsa_anchor_pem: Option<&str>,
    detached: Option<&[u8]>,
) -> Result<ProfileView> {
    let reader = Reader::from_context(reader_context(anchor_pem)?)
        .with_manifest_data_and_stream(
            manifest_bytes,
            "application/json",
            Cursor::new(bundle_bytes),
        )
        .map_err(|e| anyhow!("C2PA manifest unreadable: {e}"))?;
    view_from_reader(&reader, manifest_bytes, detached, tsa_anchor_pem)
}

/// A reader context: trust judged against `anchor_pem` when given.
fn reader_context(anchor_pem: Option<&str>) -> Result<Context> {
    let settings_json = match anchor_pem {
        Some(anchor) => serde_json::json!({
            "trust": { "user_anchors": anchor },
            "verify": { "verify_trust": true },
        }),
        None => serde_json::json!({ "verify": { "verify_trust": false } }),
    };
    let settings = Settings::new()
        .with_json(&settings_json.to_string())
        .map_err(|e| anyhow!("C2PA settings rejected: {e}"))?;
    Context::new()
        .with_settings(settings)
        .map_err(|e| anyhow!("C2PA context rejected: {e}"))
}

/// The view of what `reader` read; `manifest_bytes` is the JUMBF store
/// (the sidecar, or a frame's `caBX` data) the time stamps are read from.
fn view_from_reader(
    reader: &Reader,
    manifest_bytes: &[u8],
    detached: Option<&[u8]>,
    tsa_anchor_pem: Option<&str>,
) -> Result<ProfileView> {
    let detailed: Value = serde_json::from_str(&reader.detailed_json())
        .map_err(|e| anyhow!("C2PA report unreadable: {e}"))?;
    let active = detailed["active_manifest"]
        .as_str()
        .ok_or_else(|| anyhow!("C2PA manifest store has no active manifest"))?
        .to_string();
    let manifests = detailed["manifests"]
        .as_object()
        .ok_or_else(|| anyhow!("C2PA report has no manifests"))?;
    let m = manifests
        .get(&active)
        .ok_or_else(|| anyhow!("C2PA active manifest missing from the store"))?;
    let claim = &m["claim"];

    let mut claim_generator_info = claim["claim_generator_info"].clone();
    if let Some(obj) = claim_generator_info.as_object_mut() {
        obj.remove("org.contentauth.c2pa_rs");
    }
    let mut assertion_refs = Vec::new();
    for key in ["created_assertions", "gathered_assertions", "assertions"] {
        for r in claim[key].as_array().into_iter().flatten() {
            if let Some(url) = r["url"].as_str() {
                let label = url.rsplit_once("c2pa.assertions/").map_or(url, |(_, l)| l);
                assertion_refs.push(label.to_string());
            }
        }
    }
    let assertion_store = m["assertion_store"]
        .as_object()
        .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    let redacted_assertions = claim["redacted_assertions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| match v.as_str() {
            Some(s) => s.to_string(),
            None => v.to_string(),
        })
        .collect();

    let cert_chain = reader
        .active_manifest()
        .and_then(|am| am.signature_info())
        .map(|si| split_pem(&si.cert_chain))
        .unwrap_or_default()
        .into_iter()
        .map(hex::encode)
        .collect();

    let failure_codes = detailed["validation_results"]["activeManifest"]["failure"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["code"].as_str().map(str::to_string))
        .collect();

    Ok(ProfileView {
        manifest_count: manifests.len(),
        manifest_label: active,
        claim_version: claim["claim_version"].as_u64().unwrap_or(0),
        instance_id: claim["instanceID"].as_str().unwrap_or_default().to_string(),
        title: claim["dc:title"].as_str().map(str::to_string),
        claim_generator_info,
        assertion_refs,
        assertion_store,
        redacted_assertions,
        signature_alg: m["signature"]["alg"].as_str().map(str::to_string),
        signature_time: m["signature"]["time"].as_str().map(str::to_string),
        cert_chain,
        validation_state: detailed["validation_state"]
            .as_str()
            .unwrap_or("Invalid")
            .to_string(),
        failure_codes,
        time_stamps: crate::c2pa_time_stamp::view_time_stamps(
            manifest_bytes,
            detached,
            tsa_anchor_pem,
        )?,
        frame: None,
    })
}

/// Read a frame manifest embedded in a PNG (profile v1 revision 2, the
/// frame kind, spec §13) and reduce it to a [`ProfileView`] whose `frame`
/// holds what the frame rules read from the PNG itself: its chunk layout
/// ([`crate::png_chunks::frame_structure`]), the hash outside the manifest
/// chunk and the SHA-256 of the decoded pixels. An error means the reader
/// could not read a manifest in the file at all.
#[cfg(feature = "c2pa-media")]
pub fn inspect_png(
    png_bytes: &[u8],
    anchor_pem: Option<&str>,
    tsa_anchor_pem: Option<&str>,
) -> Result<ProfileView> {
    use crate::png_chunks;
    let structure = png_chunks::frame_structure(png_bytes);
    let reader = Reader::from_context(reader_context(anchor_pem)?)
        .with_stream(crate::c2pa_media::FRAME_FORMAT, Cursor::new(png_bytes))
        .map_err(|e| anyhow!("C2PA manifest unreadable: {e}"))?;
    let store = png_chunks::manifest_store(png_bytes, &structure)
        .ok_or_else(|| anyhow!("the PNG holds no single caBX manifest chunk"))?;
    let mut view = view_from_reader(&reader, store, None, tsa_anchor_pem)?;

    // An action's ingredient reference carries the salted box hash: keep
    // the verdict (equal to the claim's own reference, which the reader
    // validated) in place of the bytes, so the view is deterministic.
    let detailed: Value = serde_json::from_str(&reader.detailed_json()).unwrap_or(Value::Null);
    let claim = &detailed["manifests"][&view.manifest_label]["claim"];
    let claim_hashes: BTreeMap<String, String> = ["created_assertions", "gathered_assertions"]
        .iter()
        .flat_map(|k| claim[*k].as_array().cloned().unwrap_or_default())
        .filter_map(|r| {
            Some((
                r["url"].as_str()?.to_string(),
                r["hash"].as_str()?.to_string(),
            ))
        })
        .collect();
    mark_claim_references(&mut view.assertion_store, &claim_hashes);

    let (pixel_sha256, pixel_error) = match crate::c2pa_media::decode_png_rgb24(png_bytes) {
        Ok((_, _, pixels)) => (Some(hex::encode(Sha256::digest(&pixels[..]))), None),
        Err(e) => (None, Some(e.to_string())),
    };
    // The decoder stops once it has the image; rule 25 also holds the IDAT
    // data to exactly the image (nothing after the stream, nothing inflated
    // past the last row, a correct checksum).
    let mut png_problems = structure.problems.clone();
    png_problems.extend(crate::c2pa_media::image_data_problems(
        png_bytes, &structure,
    ));
    view.frame = Some(FrameView {
        chunks: structure.chunk_types.clone(),
        ihdr: structure.ihdr,
        manifest_chunk: structure
            .manifest_chunk
            .map(|(start, length)| ByteRange { start, length }),
        sha256_outside_manifest_chunk: structure
            .manifest_chunk
            .and_then(|(start, length)| png_chunks::sha256_outside(png_bytes, start, length))
            .map(hex::encode),
        png_problems,
        metadata_chunks: structure.metadata_chunks.clone(),
        pixel_sha256,
        pixel_error,
    });
    Ok(view)
}

/// In every actions assertion of `store`, write the checker's verdict over
/// each ingredient reference's hash: [`HASH_EQUALS_CLAIM_REFERENCE`] when
/// the claim holds a hashed reference for the same URL and the two hashes
/// are the same text, [`HASH_NOT_CLAIM_REFERENCE`] for anything else.
/// `claim_hashes` maps each claim reference's URL to its hash as the reader
/// prints it. A reference with no `hash` key is left as it is (rule 29
/// fails it), and nothing is added to the store.
#[cfg(any(feature = "c2pa-media", test))]
fn mark_claim_references(
    store: &mut BTreeMap<String, Value>,
    claim_hashes: &BTreeMap<String, String>,
) {
    for (label, value) in store.iter_mut() {
        if !is_actions(base_label(label)) {
            continue;
        }
        for action in value
            .get_mut("actions")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            // `get_mut`, not `IndexMut`: indexing a missing key would
            // insert a null into the view.
            let refs = action
                .get_mut("parameters")
                .and_then(|p| p.get_mut("ingredients"))
                .and_then(Value::as_array_mut);
            for r in refs.into_iter().flatten() {
                let url = r.get("url").and_then(Value::as_str).unwrap_or_default();
                let claim = claim_hashes.get(url).map(String::as_str);
                if let Some(h) = r.get_mut("hash") {
                    // Equal only when both are there and the same. Two
                    // absent values are not an equality, and the manifest's
                    // own text never survives as the verdict.
                    let equal = matches!((claim, h.as_str()), (Some(c), Some(a)) if c == a);
                    *h = Value::String(
                        if equal {
                            HASH_EQUALS_CLAIM_REFERENCE
                        } else {
                            HASH_NOT_CLAIM_REFERENCE
                        }
                        .to_string(),
                    );
                }
            }
        }
    }
}

/// [`inspect_png`] then [`check_view`]: every rule of the frame kind. A
/// detached time stamp is not admitted on a frame (rule 15 reads the one on
/// the claim signature), so `inputs.detached_time_stamp` must be `None`.
#[cfg(feature = "c2pa-media")]
pub fn check_png(png_bytes: &[u8], inputs: &CheckInputs<'_>) -> Result<ProfileReport> {
    if inputs.detached_time_stamp.is_some() {
        return Err(anyhow!(
            "a detached time stamp is not admitted on a frame; its time stamp, if any, is on \
             the claim signature"
        ));
    }
    let view = inspect_png(png_bytes, inputs.anchor_pem, inputs.tsa_anchor_pem)?;
    Ok(check_view(
        &view,
        &CheckContext {
            bundle_sha256: Sha256::digest(png_bytes).into(),
            anchored: inputs.anchor_pem.is_some(),
            device_key: inputs.device_key.copied(),
            tsa_anchored: inputs.tsa_anchor_pem.is_some(),
            now_unix: now_unix(),
        },
    ))
}

/// [`inspect`] then [`check_view`].
///
/// `device_key` is the witness chain's device verifying key as the caller
/// holds it apart from the manifest (the key a receipt chain was verified
/// under, a pinned key, the writer's own). Rule 5 is held to it. Pass
/// `None` only when there is no such key: rule 5 then reads
/// [`Verdict::NotPinned`], because a binding checked under the key the
/// manifest names says nothing about whose device signed it.
pub fn check_manifest(
    manifest_bytes: &[u8],
    bundle_bytes: &[u8],
    anchor_pem: Option<&str>,
    device_key: Option<&[u8; 32]>,
) -> Result<ProfileReport> {
    check_manifest_with(
        manifest_bytes,
        bundle_bytes,
        &CheckInputs {
            anchor_pem,
            device_key,
            ..CheckInputs::default()
        },
    )
}

/// [`inspect_with`] then [`check_view`], with every input the rules take.
pub fn check_manifest_with(
    manifest_bytes: &[u8],
    bundle_bytes: &[u8],
    inputs: &CheckInputs<'_>,
) -> Result<ProfileReport> {
    let view = inspect_with(
        manifest_bytes,
        bundle_bytes,
        inputs.anchor_pem,
        inputs.tsa_anchor_pem,
        inputs.detached_time_stamp,
    )?;
    Ok(check_view(
        &view,
        &CheckContext {
            bundle_sha256: Sha256::digest(bundle_bytes).into(),
            anchored: inputs.anchor_pem.is_some(),
            device_key: inputs.device_key.copied(),
            tsa_anchored: inputs.tsa_anchor_pem.is_some(),
            now_unix: now_unix(),
        },
    ))
}

fn split_pem(chain: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut block = String::new();
    for line in chain.lines() {
        block.push_str(line);
        block.push('\n');
        if line.starts_with("-----END") {
            if let Ok(der) = pem_to_der(&block) {
                out.push(der);
            }
            block.clear();
        }
    }
    out
}

/// A store key without the crate's `__N` duplicate suffix.
fn base_label(label: &str) -> &str {
    match label.rsplit_once("__") {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => label,
    }
}

fn is_hard_binding(base: &str) -> bool {
    base.starts_with("c2pa.hash.")
}

fn is_metadata(base: &str) -> bool {
    let lower = base.to_ascii_lowercase();
    base.starts_with("stds.")
        || base.starts_with("c2pa.metadata")
        || base.starts_with("cawg.metadata")
        || lower.contains("exif")
        || lower.contains("gps")
        || lower.contains("location")
}

fn is_thumbnail(base: &str) -> bool {
    base.starts_with("c2pa.thumbnail")
}

fn is_soft_binding(base: &str) -> bool {
    base.starts_with("c2pa.soft-binding")
}

fn is_time_stamp(base: &str) -> bool {
    base.starts_with("c2pa.time-stamp")
}

fn is_ingredient(base: &str) -> bool {
    base.starts_with("c2pa.ingredient")
}

fn is_actions(base: &str) -> bool {
    base == "c2pa.actions" || base.starts_with("c2pa.actions.")
}

fn is_witness(base: &str) -> bool {
    base.starts_with(crate::c2pa_export::WITNESS_ASSERTION_LABEL)
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| is_lower_hex(p, *n))
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    hex::decode(s).ok()?.try_into().ok()
}

/// Decode the crate's `b64'…'` byte-string form.
fn b64_bytes(v: &Value) -> Option<Vec<u8>> {
    let s = v.as_str()?;
    let inner = s.strip_prefix("b64'")?.strip_suffix('\'')?;
    base64_decode(inner)
}

const TIME_KEYS: [&str; 8] = [
    "when",
    "date",
    "time",
    "datetime",
    "timestamp",
    "created",
    "modified",
    "sigtst",
];

/// Collect every key that names a time (`when`, `dateTime`, an EXIF
/// `DateTimeOriginal`, …) and every string holding a date-time
/// (`YYYY-MM-DDTHH:MM`) off a 10-minute boundary or with non-zero seconds.
fn find_precise_time(v: &Value, path: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                let lower = k.to_ascii_lowercase();
                let p = format!("{path}/{k}");
                if TIME_KEYS.contains(&lower.as_str())
                    || lower.contains("datetime")
                    || lower.contains("timestamp")
                {
                    out.push(format!("time field {p}"));
                }
                find_precise_time(child, &p, out);
            }
        }
        Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                find_precise_time(child, &format!("{path}/{i}"), out);
            }
        }
        Value::String(s) => {
            if let Some(off) = precise_datetime(s) {
                out.push(format!("date-time {off} at {path}"));
            }
        }
        _ => {}
    }
}

/// `Some(text)` when `s` contains a date-time off a 10-minute boundary.
fn precise_datetime(s: &str) -> Option<String> {
    let b = s.as_bytes();
    for i in 0..b.len().saturating_sub(15) {
        let w = &b[i..i + 16];
        let digits = |r: std::ops::Range<usize>| w[r].iter().all(u8::is_ascii_digit);
        if digits(0..4)
            && w[4] == b'-'
            && digits(5..7)
            && w[7] == b'-'
            && digits(8..10)
            && (w[10] == b'T' || w[10] == b' ')
            && digits(11..13)
            && w[13] == b':'
            && digits(14..16)
        {
            let minute_ok = w[15] == b'0';
            let secs_ok = match b.get(i + 16) {
                Some(b':') => b.get(i + 17..i + 19) == Some(b"00") && b.get(i + 19) != Some(&b'.'),
                _ => true,
            };
            if !(minute_ok && secs_ok) {
                let end = (i + 19).min(b.len());
                return Some(String::from_utf8_lossy(&b[i..end]).into_owned());
            }
        }
    }
    None
}

struct Rules {
    out: Vec<RuleOutcome>,
}

impl Rules {
    fn put(&mut self, number: u8, verdict: Verdict, detail: impl Into<String>) {
        let name = RULES[(number - 1) as usize].1;
        self.out.push(RuleOutcome {
            number,
            name: name.to_string(),
            verdict,
            detail: detail.into(),
        });
    }
    fn check(&mut self, number: u8, problems: Vec<String>, ok: &str) {
        if problems.is_empty() {
            self.put(number, Verdict::Pass, ok);
        } else {
            self.put(number, Verdict::Fail, problems.join("; "));
        }
    }
}

const NO_BINDING: &str = "no readable org.securacv.witness_v2 binding (rule 22)";

/// Verify an Ed25519 X.509 signature: `issuer_key` over `cert`'s TBS bytes.
fn x509_ed25519_signed_by(
    cert: &x509_parser::certificate::X509Certificate<'_>,
    issuer_key: &[u8],
) -> bool {
    let Ok(key_bytes) = <[u8; 32]>::try_from(issuer_key) else {
        return false;
    };
    // Strict, as rule 5: under a weak key every certificate is "signed".
    let Ok(key) = crate::crypto::signatures::verifying_key_strict(&key_bytes) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(&cert.signature_value.data) else {
        return false;
    };
    key.verify_strict(cert.tbs_certificate.as_ref(), &sig)
        .is_ok()
}

const ED25519_OID: &str = "1.3.101.112";

fn check_chain(view: &ProfileView) -> Vec<String> {
    use x509_parser::prelude::FromDer;
    let mut p = Vec::new();
    if !view
        .signature_alg
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case("ed25519"))
    {
        p.push(format!(
            "signature algorithm {:?}, not Ed25519",
            view.signature_alg
        ));
    }
    if view.cert_chain.len() != 2 {
        p.push(format!(
            "chain holds {} certificate(s), not exactly the leaf and the device CA",
            view.cert_chain.len()
        ));
        return p;
    }
    let ders: Vec<Vec<u8>> = view
        .cert_chain
        .iter()
        .map(|h| hex::decode(h).unwrap_or_default())
        .collect();
    let parsed: Vec<_> = ders
        .iter()
        .map(|d| x509_parser::certificate::X509Certificate::from_der(d))
        .collect();
    let (Ok((_, leaf)), Ok((_, ca))) = (&parsed[0], &parsed[1]) else {
        p.push("a chain certificate does not parse".to_string());
        return p;
    };
    for (name, c) in [("leaf", leaf), ("device CA", ca)] {
        if c.public_key().algorithm.algorithm.to_id_string() != ED25519_OID {
            p.push(format!("{name} key is not Ed25519"));
        }
    }
    if leaf.is_ca() {
        p.push("leaf is a CA".to_string());
    }
    if !ca.is_ca() {
        p.push("device CA is not a CA".to_string());
    }
    if ca.issuer() != ca.subject() {
        p.push("device CA is not self-issued".to_string());
    }
    let ca_key = &ca.public_key().subject_public_key.data;
    if !x509_ed25519_signed_by(ca, ca_key) {
        p.push("device CA is not self-signed".to_string());
    }
    if leaf.issuer() != ca.subject() || !x509_ed25519_signed_by(leaf, ca_key) {
        p.push("leaf is not issued by the device CA".to_string());
    }
    p
}

/// The later profile a manifest's witness binding names, if any: the
/// binding's `profile` is `securacv-c2pa-witness-profile:v<n>` with n > 1.
fn newer_profile(view: &ProfileView) -> Option<String> {
    let prefix = PROFILE_ID.trim_end_matches(char::is_numeric);
    view.assertion_store
        .iter()
        .filter(|(k, _)| base_label(k) == WITNESS_ASSERTION_LABEL_V2)
        .filter_map(|(_, v)| v.get("profile")?.as_str())
        .find(|p| {
            p.strip_prefix(prefix)
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| n > 1)
        })
        .map(str::to_string)
}

/// Apply every profile rule to `view`. A manifest whose binding names a
/// later profile is not checked: the report says so and does not conform.
pub fn check_view(view: &ProfileView, ctx: &CheckContext) -> ProfileReport {
    if let Some(newer) = newer_profile(view) {
        return ProfileReport {
            profile: PROFILE_ID.to_string(),
            // The revision this build holds the manifest's kind to, as in a
            // checked report: an export's is the one a revision-1 checker
            // wrote.
            revision: if view.frame.is_some() {
                PROFILE_REVISION
            } else {
                EXPORT_RULES_REVISION
            },
            kind: view
                .frame
                .as_ref()
                .map(|_| KIND_DISCLOSED_FRAME.to_string()),
            conforms: false,
            anchored: ctx.anchored,
            newer_profile: Some(newer),
            rules: Vec::new(),
            time_stamps: Vec::new(),
        };
    }
    let mut r = Rules { out: Vec::new() };

    // Labels: the store keys and the claim's references, together.
    let mut labels: Vec<String> = view.assertion_store.keys().cloned().collect();
    for l in &view.assertion_refs {
        if !labels.contains(l) {
            labels.push(l.clone());
        }
    }
    let bases: Vec<&str> = labels.iter().map(|l| base_label(l)).collect();
    let store_by_base = |pred: &dyn Fn(&str) -> bool| -> Vec<(&String, &Value)> {
        view.assertion_store
            .iter()
            .filter(|(k, _)| pred(base_label(k)))
            .collect()
    };

    // The witness binding (rule 22), read first: rules 5, 7, 9 and 17 use it.
    let witness = store_by_base(&|b| b == WITNESS_ASSERTION_LABEL_V2);
    let binding: Option<WitnessBindingV2> = match witness.as_slice() {
        [(_, v)] => serde_json::from_value((*v).clone()).ok(),
        _ => None,
    };
    // The manifest kind is the asset's: a view read from a PNG is a frame.
    let frame_view = view.frame.as_ref();
    let is_frame = frame_view.is_some();
    let frame_assertions = store_by_base(&|b| b == FRAME_ASSERTION_LABEL);
    let frame: Option<FrameAssertion> = match frame_assertions.as_slice() {
        [(_, v)] => serde_json::from_value((*v).clone()).ok(),
        _ => None,
    };
    let hard = store_by_base(&|b| b == "c2pa.hash.data");
    let hard_hash: Option<Vec<u8>> = match hard.as_slice() {
        [(_, v)] => b64_bytes(&v["hash"]),
        _ => None,
    };

    // 1
    r.check(
        1,
        if view.manifest_count == 1 {
            vec![]
        } else {
            vec![format!(
                "store holds {} manifests (an ingredient is referenced by hash, never carried)",
                view.manifest_count
            )]
        },
        "one manifest",
    );
    // 2
    r.check(
        2,
        if view.claim_version == 2 {
            vec![]
        } else {
            vec![format!("claim version {}", view.claim_version)]
        },
        "claim v2",
    );
    // 3
    let failures: Vec<&String> = view
        .failure_codes
        .iter()
        .filter(|c| c.as_str() != UNTRUSTED_CODE)
        .collect();
    let mut p3 = Vec::new();
    if view.validation_state == "Invalid" {
        p3.push("validation state Invalid".to_string());
    }
    if !failures.is_empty() {
        p3.push(format!(
            "validation failures: {}",
            failures
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    r.check(3, p3, "signature, hashed URIs and data hash validate");
    // 4
    r.check(
        4,
        check_chain(view),
        "Ed25519; leaf issued by a self-signed device CA",
    );
    // 5. Two questions, kept apart: does the binding verify under the key
    // the manifest names, and is that key the device's. The second can only
    // be answered with a key from outside the manifest (`ctx.device_key`);
    // the manifest's own `device_public_key` is whatever its signer wrote.
    match &binding {
        None => r.put(5, Verdict::Fail, NO_BINDING),
        Some(b) => {
            let mut p = Vec::new();
            let ca_sha = view
                .cert_chain
                .get(1)
                .and_then(|h| hex::decode(h).ok())
                .map(|der| hex::encode(Sha256::digest(der)));
            if ca_sha.as_deref() != Some(b.device_ca_sha256.as_str()) {
                p.push("device_ca_sha256 is not the chain's device CA".to_string());
            }
            let named = hex32(&b.device_public_key);
            // Strict on both sides: a weak (small-order) key verifies
            // `(R = identity, s = 0)` for every message, so a binding under
            // one proves no act of signing.
            let ok = (|| {
                let key = crate::crypto::signatures::verifying_key_strict(&named?).ok()?;
                let sig_bytes: [u8; 64] =
                    hex::decode(&b.device_ca_binding).ok()?.try_into().ok()?;
                let ca = hex32(&b.device_ca_sha256)?;
                key.verify_strict(
                    &device_ca_binding_message(&ca),
                    &Signature::from_bytes(&sig_bytes),
                )
                .ok()
            })();
            if ok.is_none() {
                p.push("device_ca_binding does not verify under device_public_key".to_string());
            }
            match ctx.device_key {
                Some(expected) => {
                    if named != Some(expected) {
                        p.push(
                            "device_public_key is not the device key this check was given"
                                .to_string(),
                        );
                    }
                    r.check(5, p, "device key vouches for the device CA");
                }
                None if p.is_empty() => r.put(
                    5,
                    Verdict::NotPinned,
                    "no device key supplied: the binding verifies under the key the manifest \
                     names (not a failure, not an identity claim)",
                ),
                None => r.put(5, Verdict::Fail, p.join("; ")),
            }
        }
    }
    // 6
    if ctx.anchored {
        if view.validation_state == "Trusted" {
            r.put(6, Verdict::Pass, "Trusted against the supplied anchor");
        } else {
            r.put(
                6,
                Verdict::Fail,
                format!(
                    "state {} against the supplied anchor, not Trusted",
                    view.validation_state
                ),
            );
        }
    } else {
        r.put(
            6,
            Verdict::NotAnchored,
            "no anchor supplied: not anchored (not a failure, not a trust claim)",
        );
    }
    // 7
    let gen = match &view.claim_generator_info {
        Value::Array(a) if a.len() == 1 => a[0].clone(),
        other => other.clone(),
    };
    let mut p7 = Vec::new();
    match gen.as_object() {
        Some(o) => {
            let mut keys: Vec<&str> = o.keys().map(String::as_str).collect();
            keys.sort_unstable();
            if keys != ["name", "version"] {
                p7.push(format!("claim_generator_info keys {keys:?}"));
            }
            if o.get("name").and_then(Value::as_str) != Some(CLAIM_GENERATOR_NAME) {
                p7.push("claim generator name is not the kernel's".to_string());
            }
            match &binding {
                Some(b) => {
                    if o.get("version").and_then(Value::as_str) != Some(b.kernel_version.as_str()) {
                        p7.push("claim generator version is not the bound kernel_version".into());
                    }
                }
                None => p7.push(NO_BINDING.to_string()),
            }
        }
        None => p7.push("claim_generator_info is not one entry".to_string()),
    }
    r.check(7, p7, "kernel generator, bound version");
    // 8
    let title = if is_frame { FRAME_TITLE } else { PROFILE_TITLE };
    r.check(
        8,
        if view.title.as_deref() == Some(title) {
            vec![]
        } else {
            vec![format!("title {:?}", view.title)]
        },
        "fixed title",
    );
    // 9
    // A frame's id derives from the unseal record and the pixels' SHA-256
    // (its data hash is not known before the manifest is embedded).
    let id_source: Option<Vec<u8>> = if is_frame {
        frame
            .as_ref()
            .and_then(|f| hex32(&f.frame_sha256))
            .map(|h| h.to_vec())
    } else {
        hard_hash.clone()
    };
    let derive = |receipt: &[u8; 32], other: &[u8; 32]| {
        if is_frame {
            derive_frame_instance_uuid(receipt, other)
        } else {
            derive_instance_uuid(receipt, other)
        }
    };
    let p9 = match (&binding, &id_source) {
        (None, _) => vec![NO_BINDING.to_string()],
        (_, None) if is_frame => vec![NO_FRAME.to_string()],
        (_, None) => vec!["no single readable c2pa.hash.data to derive from".to_string()],
        (Some(b), Some(h)) => {
            let mut p = Vec::new();
            match (
                hex32(&b.receipt_entry_hash),
                <[u8; 32]>::try_from(h.as_slice()),
            ) {
                (Some(receipt), Ok(bundle)) => {
                    let uuid = derive(&receipt, &bundle);
                    if view.instance_id != format!("xmp.iid:{uuid}") {
                        p.push("instanceID is not the derived instance id".to_string());
                    }
                    if view.manifest_label != format!("urn:c2pa:{uuid}") {
                        p.push("manifest label is not the derived instance id".to_string());
                    }
                    if b.instance_id != uuid {
                        p.push("binding instance_id is not the derived instance id".to_string());
                    }
                }
                _ => p.push("receipt or bundle hash unreadable".to_string()),
            }
            p
        }
    };
    r.check(9, p9, "derived instance id");
    // 10
    let hard_labels: Vec<&str> = bases
        .iter()
        .copied()
        .filter(|b| is_hard_binding(b))
        .collect();
    r.check(
        10,
        if hard_labels == ["c2pa.hash.data"]
            && labels
                .iter()
                .filter(|l| is_hard_binding(base_label(l)))
                .count()
                == 1
        {
            vec![]
        } else {
            vec![format!("hard bindings {hard_labels:?}")]
        },
        "one c2pa.hash.data",
    );
    // 11
    let p11 = match (hard.as_slice(), frame_view) {
        ([(_, v)], Some(f)) => {
            let mut p = Vec::new();
            if v.get("alg").and_then(Value::as_str) != Some("sha256") {
                p.push("alg is not sha256".to_string());
            }
            if v.get("name").and_then(Value::as_str) != Some(FRAME_HARD_BINDING_NAME) {
                p.push("name is not the embedded-manifest name".to_string());
            }
            let exclusions: Vec<(u64, u64)> = v["exclusions"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| {
                    (
                        e["start"].as_u64().unwrap_or(u64::MAX),
                        e["length"].as_u64().unwrap_or(u64::MAX),
                    )
                })
                .collect();
            let chunk = f.manifest_chunk.map(|c| (c.start as u64, c.length as u64));
            if chunk.is_none() || exclusions != chunk.into_iter().collect::<Vec<_>>() {
                p.push(format!(
                    "exclusions {exclusions:?}, not exactly the manifest chunk {chunk:?}"
                ));
            }
            match (&hard_hash, &f.sha256_outside_manifest_chunk) {
                (Some(h), Some(want)) if hex::encode(h) == *want => {}
                _ => p.push("hash is not SHA-256 of the PNG outside its manifest chunk".into()),
            }
            p.extend(hard_binding_extras(v));
            p
        }
        ([(_, v)], None) => {
            let mut p = Vec::new();
            if v.get("alg").and_then(Value::as_str) != Some("sha256") {
                p.push("alg is not sha256".to_string());
            }
            if v.get("name").and_then(Value::as_str) != Some(HARD_BINDING_NAME) {
                p.push("name is not the export-bundle name".to_string());
            }
            if v.get("exclusions")
                .is_some_and(|e| e.as_array().is_none_or(|a| !a.is_empty()))
            {
                p.push("exclusions present".to_string());
            }
            if hard_hash.as_deref() != Some(&ctx.bundle_sha256[..]) {
                p.push("hash is not SHA-256 of the bundle".to_string());
            }
            p.extend(hard_binding_extras(v));
            p
        }
        _ => vec!["no single c2pa.hash.data (rule 10)".to_string()],
    };
    r.check(
        11,
        p11,
        if is_frame {
            "SHA-256 of the whole PNG but its manifest chunk"
        } else {
            "SHA-256 of the whole bundle"
        },
    );
    // 12-15
    let named = |pred: fn(&str) -> bool| -> Vec<String> {
        labels
            .iter()
            .filter(|l| pred(base_label(l)))
            .map(|l| format!("assertion {l}"))
            .collect()
    };
    r.check(12, named(is_metadata), "no metadata");
    r.check(13, named(is_thumbnail), "no thumbnail");
    r.check(14, named(is_soft_binding), "no soft binding");
    // 15: at most one time stamp, and only where revision 1 admits one.
    let mut p15 = named(is_time_stamp);
    let stamps = &view.time_stamps;
    if stamps.len() > 1 {
        p15.push(format!(
            "{} time stamps (at most one: on the claim signature, or detached)",
            stamps.len()
        ));
    }
    for ts in stamps {
        if let Some(h) = ts
            .header
            .as_deref()
            .filter(|h| *h != c2pa_time_stamp::HEADER_V2)
        {
            p15.push(format!(
                "a token under {h} (a v2 claim's time stamp is {})",
                c2pa_time_stamp::HEADER_V2
            ));
        }
    }
    let embedded = stamps
        .iter()
        .any(|t| t.placement == c2pa_time_stamp::PLACEMENT_CLAIM_SIGNATURE);
    if let (Some(t), false) = (&view.signature_time, embedded) {
        p15.push(format!(
            "signature time {t} with no token on the claim signature the checker reads"
        ));
    }
    let ok15 = match stamps.first() {
        None => "no time stamp".to_string(),
        Some(t) if t.placement == c2pa_time_stamp::PLACEMENT_DETACHED => {
            "one time stamp, detached".to_string()
        }
        Some(_) => "one time stamp, sigTst2 on the claim signature".to_string(),
    };
    r.check(15, p15, &ok15);
    // 16
    let mut p16: Vec<String> = labels
        .iter()
        .filter(|l| {
            let b = base_label(l);
            !(is_hard_binding(b)
                || is_metadata(b)
                || is_thumbnail(b)
                || is_soft_binding(b)
                || is_time_stamp(b)
                || is_ingredient(b)
                || is_actions(b)
                || b == WITNESS_ASSERTION_LABEL_V2
                || (is_frame && b == FRAME_ASSERTION_LABEL))
        })
        .map(|l| format!("assertion {l}"))
        .collect();
    for l in &view.assertion_refs {
        if !view.assertion_store.contains_key(l) {
            p16.push(format!("referenced assertion {l} missing from the store"));
        }
    }
    for l in view.assertion_store.keys() {
        if !view.assertion_refs.contains(l) {
            p16.push(format!("assertion {l} not referenced by the claim"));
        }
    }
    if !view.redacted_assertions.is_empty() {
        p16.push("claim redacts assertions".to_string());
    }
    r.check(16, p16, "closed assertion set");
    // 17-20: the actions
    let actions_store = store_by_base(&is_actions);
    let actions: Vec<Value> = match actions_store.as_slice() {
        [(label, v)] if base_label(label) == "c2pa.actions.v2" => {
            v["actions"].as_array().cloned().unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let p17 = {
        let mut p = Vec::new();
        match actions.first() {
            None => p.push("no c2pa.actions.v2 with actions".to_string()),
            Some(a) if is_frame => {
                if a["action"].as_str() != Some("c2pa.opened") {
                    p.push("first action is not c2pa.opened".to_string());
                }
                let params = a["parameters"].as_object();
                let mut keys: Vec<&str> = params
                    .map(|o| o.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                keys.sort_unstable();
                if keys != ["ingredients", RULESET_HASH_PARAM] {
                    p.push(format!("opened parameters {keys:?}"));
                }
                let rh = params
                    .and_then(|o| o.get(RULESET_HASH_PARAM))
                    .and_then(Value::as_str);
                match &binding {
                    None => p.push(NO_BINDING.to_string()),
                    Some(b) => {
                        if rh != Some(b.ruleset_hash.as_str()) {
                            p.push("ruleset_hash is not the bound ruleset_hash".to_string());
                        }
                    }
                }
            }
            Some(a) => {
                if a["action"].as_str() != Some("c2pa.created") {
                    p.push("first action is not c2pa.created".to_string());
                }
                if a["digitalSourceType"].as_str() != Some(DIGITAL_SOURCE_TYPE) {
                    p.push("digitalSourceType is not dataDrivenMedia".to_string());
                }
                let params = a["parameters"].as_object();
                let keys: Vec<&str> = params
                    .map(|o| o.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                if keys != [RULESET_HASH_PARAM] {
                    p.push(format!("created parameters {keys:?}"));
                }
                let rh = params
                    .and_then(|o| o.get(RULESET_HASH_PARAM))
                    .and_then(Value::as_str);
                match &binding {
                    None => p.push(NO_BINDING.to_string()),
                    Some(b) => {
                        if rh != Some(b.ruleset_hash.as_str()) {
                            p.push("ruleset_hash is not the bound ruleset_hash".to_string());
                        }
                    }
                }
            }
        }
        p
    };
    r.check(
        17,
        p17,
        if is_frame {
            "c2pa.opened bound to ruleset_hash"
        } else {
            "c2pa.created bound to ruleset_hash"
        },
    );
    let p18 = {
        let mut p = Vec::new();
        if actions_store.len() != 1 {
            p.push(format!("{} actions assertions", actions_store.len()));
        } else if base_label(actions_store[0].0) != "c2pa.actions.v2" {
            p.push(format!("actions label {}", actions_store[0].0));
        }
        // The assertion is its list of actions and nothing beside it (no
        // template, no metadata block, no free field).
        for (_, v) in &actions_store {
            for k in v.as_object().into_iter().flatten().map(|(k, _)| k) {
                if k != "actions" {
                    p.push(format!("actions assertion key {k}"));
                }
            }
        }
        for (i, a) in actions.iter().enumerate() {
            let name = a["action"].as_str().unwrap_or("");
            let allowed: &[&str] = match (i, name, is_frame) {
                (0, "c2pa.created", false) => &["action", "digitalSourceType", "parameters"],
                (0, "c2pa.opened", true) => &["action", "parameters"],
                (1, "c2pa.converted", true) => &["action"],
                (_, "c2pa.redacted", _) => &["action", "reason", "changes"],
                _ => {
                    p.push(format!("action {i} {name:?} is outside the profile"));
                    continue;
                }
            };
            if let Some(o) = a.as_object() {
                for k in o.keys() {
                    // `when` is rule 21's.
                    if !allowed.contains(&k.as_str()) && k != "when" {
                        p.push(format!("action {i} key {k}"));
                    }
                }
            }
        }
        if is_frame && actions.get(1).and_then(|a| a["action"].as_str()) != Some("c2pa.converted") {
            p.push("the second action is not c2pa.converted".to_string());
        }
        p
    };
    r.check(18, p18, "closed actions");
    let redactions: Vec<(usize, &Value)> = actions
        .iter()
        .enumerate()
        .filter(|(_, a)| a["action"].as_str() == Some("c2pa.redacted"))
        .collect();
    let p19: Vec<String> = redactions
        .iter()
        .filter(|(_, a)| {
            !a["reason"]
                .as_str()
                .is_some_and(|s| REDACTION_REASONS.contains(&s))
        })
        .map(|(i, a)| format!("redaction {i} reason {}", a["reason"]))
        .collect();
    r.check(
        19,
        p19,
        &format!("{} redaction(s), each typed", redactions.len()),
    );
    let p20: Vec<String> = redactions
        .iter()
        .filter_map(|(i, a)| {
            let changes = a["changes"].as_array()?;
            let ok = changes.len() == 1
                && changes[0]["region"].as_array().is_some_and(|region| {
                    !region.is_empty()
                        && region.iter().all(|range| {
                            range["type"]
                                .as_str()
                                .is_some_and(|t| REGION_RANGE_TYPES.contains(&t))
                        })
                });
            (!ok).then(|| format!("redaction {i} region map"))
        })
        .chain(
            redactions
                .iter()
                .filter(|(_, a)| a["changes"].as_array().is_none())
                .map(|(i, _)| format!("redaction {i} has no region map")),
        )
        .collect();
    r.check(
        20,
        p20,
        &format!("{} redaction(s), each with a region map", redactions.len()),
    );
    // 21
    let mut p21 = Vec::new();
    for (label, v) in &view.assertion_store {
        find_precise_time(v, label, &mut p21);
    }
    r.check(21, p21, "no precise time");
    // 22
    let p22 = {
        let mut p = Vec::new();
        let any_witness: Vec<&String> = labels
            .iter()
            .filter(|l| is_witness(base_label(l)))
            .collect();
        if witness.len() != 1 || any_witness.len() != 1 {
            p.push(format!(
                "witness assertions {:?}, not exactly one {WITNESS_ASSERTION_LABEL_V2}",
                any_witness
            ));
        } else {
            match &binding {
                None => p.push("binding does not parse (unknown or missing field)".to_string()),
                Some(b) => {
                    if b.profile != PROFILE_ID {
                        p.push(format!("profile {:?}", b.profile));
                    }
                    if b.binding_version != 2 {
                        p.push(format!("binding_version {}", b.binding_version));
                    }
                    for (n, v) in [
                        ("receipt_entry_hash", &b.receipt_entry_hash),
                        ("artifact_hash", &b.artifact_hash),
                        ("device_public_key", &b.device_public_key),
                        ("ruleset_hash", &b.ruleset_hash),
                        ("device_ca_sha256", &b.device_ca_sha256),
                    ] {
                        if !is_lower_hex(v, 64) {
                            p.push(format!("{n} is not 64 lowercase hex"));
                        }
                    }
                    if !is_lower_hex(&b.device_ca_binding, 128) {
                        p.push("device_ca_binding is not 128 lowercase hex".to_string());
                    }
                    if !["self_export", "break_glass"].contains(&b.auth_mode.as_str()) {
                        p.push(format!("auth_mode {:?}", b.auth_mode));
                    }
                    if !is_uuid(&b.instance_id) {
                        p.push("instance_id is not a lowercase UUID".to_string());
                    }
                    for (n, v) in [
                        ("ruleset_id", &b.ruleset_id),
                        ("kernel_version", &b.kernel_version),
                    ] {
                        if v.is_empty() || v.len() > 128 || v.chars().any(char::is_control) {
                            p.push(format!(
                                "{n} empty, over 128 bytes or with a control character"
                            ));
                        }
                    }
                }
            }
        }
        p
    };
    r.check(22, p22, "one well-formed witness binding v2");
    // 23
    let ingredients: Vec<(&String, Option<&Value>)> = labels
        .iter()
        .filter(|l| is_ingredient(base_label(l)))
        .map(|l| (l, view.assertion_store.get(l)))
        .collect();
    let p23 = {
        let mut p = Vec::new();
        if ingredients.len() > 1 {
            p.push(format!("{} ingredients", ingredients.len()));
        }
        for (label, v) in &ingredients {
            if base_label(label) != "c2pa.ingredient.v3" {
                p.push(format!("ingredient label {label}"));
                continue;
            }
            let Some(o) = v.and_then(Value::as_object) else {
                p.push(format!("ingredient {label} unreadable"));
                continue;
            };
            let mut keys: Vec<&str> = o.keys().map(String::as_str).collect();
            keys.sort_unstable();
            if o.get("relationship").and_then(Value::as_str) != Some("parentOf") {
                p.push("ingredient relationship is not parentOf".to_string());
            }
            if is_frame {
                // The manifest-less form the `c2pa` crate writes for an
                // ingredient it can link an action to (spec §13).
                if keys != ["instanceID", "relationship"] {
                    p.push(format!(
                        "ingredient keys {keys:?} (only relationship and instanceID)"
                    ));
                }
                if !o
                    .get("instanceID")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.strip_prefix("xmp.iid:").is_some_and(is_uuid))
                {
                    p.push("ingredient instanceID is not xmp.iid:<uuid>".to_string());
                }
                continue;
            }
            if keys != ["claimSignature", "relationship"] {
                p.push(format!(
                    "ingredient keys {keys:?} (only relationship and claimSignature)"
                ));
            }
            let cs = o.get("claimSignature").and_then(Value::as_object);
            let cs_ok = cs.is_some_and(|c| {
                c.get("url").and_then(Value::as_str).is_some()
                    && c.get("hash")
                        .and_then(b64_bytes)
                        .is_some_and(|h| h.len() == 32)
                    && c.keys()
                        .all(|k| ["url", "hash", "alg"].contains(&k.as_str()))
            });
            if !cs_ok {
                p.push("ingredient claimSignature is not a url and a 32-byte hash".to_string());
            }
        }
        p
    };
    r.check(
        23,
        p23,
        &if is_frame {
            format!(
                "{} ingredient(s), by derived instance id",
                ingredients.len()
            )
        } else {
            format!("{} ingredient(s), by hash only", ingredients.len())
        },
    );

    // 24
    check_time_stamps(&mut r, stamps, ctx);

    // 25-29: the frame kind only.
    if let Some(f) = frame_view {
        check_frame(
            &mut r,
            f,
            &FrameRuleInputs {
                frame: frame.as_ref(),
                frame_count: frame_assertions.len(),
                binding: binding.as_ref(),
                ingredients: &ingredients,
                actions: &actions,
            },
        );
    }

    let conforms = r.out.iter().all(|o| o.verdict != Verdict::Fail);
    ProfileReport {
        profile: PROFILE_ID.to_string(),
        revision: if is_frame {
            PROFILE_REVISION
        } else {
            EXPORT_RULES_REVISION
        },
        kind: frame_view.map(|_| KIND_DISCLOSED_FRAME.to_string()),
        conforms,
        anchored: ctx.anchored,
        newer_profile: None,
        rules: r.out,
        time_stamps: view.time_stamps.clone(),
    }
}

const NO_FRAME: &str = "no readable org.securacv.disclosed_frame_v1 (rule 27)";

/// What rules 25 to 29 read besides the PNG facts.
struct FrameRuleInputs<'a> {
    frame: Option<&'a FrameAssertion>,
    frame_count: usize,
    binding: Option<&'a WitnessBindingV2>,
    ingredients: &'a [(&'a String, Option<&'a Value>)],
    actions: &'a [Value],
}

/// Rules 25 to 29, the frame kind's (spec §13).
fn check_frame(r: &mut Rules, f: &FrameView, i: &FrameRuleInputs<'_>) {
    // 25
    r.check(
        25,
        f.png_problems.clone(),
        "IHDR, caBX, IDAT, IEND; CRCs intact; 8-bit RGB; the IDAT data exactly the image",
    );
    // 26
    r.check(
        26,
        f.metadata_chunks
            .iter()
            .map(|c| format!("chunk {c}"))
            .collect(),
        "no metadata chunk",
    );
    // 27
    let mut p27 = Vec::new();
    match i.frame {
        None => p27.push(format!(
            "{} frame assertion(s), none well-formed (exactly the profile's fields)",
            i.frame_count
        )),
        Some(fa) => {
            if i.frame_count != 1 {
                p27.push(format!("{} frame assertions", i.frame_count));
            }
            if fa.format != crate::c2pa_export::FRAME_FORMAT_PNG {
                p27.push(format!("format {:?}", fa.format));
            }
            if fa.pixel_format != crate::c2pa_export::PIXEL_FORMAT_RGB24 {
                p27.push(format!("pixel_format {:?}", fa.pixel_format));
            }
            if !is_lower_hex(&fa.frame_sha256, 64) {
                p27.push("frame_sha256 is not 64 lowercase hex".to_string());
            }
            match f.ihdr {
                Some(h) if (h.width, h.height) == (fa.width, fa.height) => {}
                h => p27.push(format!(
                    "declared {}x{}, the PNG header {:?}",
                    fa.width,
                    fa.height,
                    h.map(|h| (h.width, h.height))
                )),
            }
        }
    }
    r.check(27, p27, "format, pixel format and size declared, the PNG's");
    // 28
    let p28 = match (i.frame, &f.pixel_sha256) {
        (None, _) => vec![NO_FRAME.to_string()],
        (_, None) => vec![format!(
            "the pixels do not decode: {}",
            f.pixel_error.as_deref().unwrap_or("unknown")
        )],
        (Some(fa), Some(px)) if *px == fa.frame_sha256 => vec![],
        (Some(_), Some(_)) => vec!["the decoded pixels do not hash to frame_sha256".to_string()],
    };
    r.check(28, p28, "decoded pixels hash to frame_sha256");
    // 29
    let mut p29 = Vec::new();
    match i.binding {
        None => p29.push(NO_BINDING.to_string()),
        Some(b) => {
            if b.auth_mode != "break_glass" {
                p29.push(format!("auth_mode {:?}, not break_glass", b.auth_mode));
            }
            match i.ingredients {
                [(label, v)] => {
                    let want = hex32(&b.receipt_entry_hash)
                        .map(|h| crate::c2pa_export::derive_parent_instance_id(&h));
                    let got = v.and_then(|v| v.get("instanceID")).and_then(Value::as_str);
                    if want.is_none() || got != want.as_deref() {
                        p29.push(
                            "the ingredient's instanceID is not derived from the binding's \
                             receipt_entry_hash"
                                .to_string(),
                        );
                    }
                    let refs: Vec<&Value> = i
                        .actions
                        .first()
                        .and_then(|a| a["parameters"]["ingredients"].as_array())
                        .map(|a| a.iter().collect())
                        .unwrap_or_default();
                    let names = |r: &&Value| {
                        r["url"].as_str().is_some_and(|u| {
                            u.rsplit_once("c2pa.assertions/").map(|(_, l)| l)
                                == Some(label.as_str())
                        }) && r["hash"].as_str() == Some(HASH_EQUALS_CLAIM_REFERENCE)
                    };
                    if refs.len() != 1 || !refs.iter().all(names) {
                        p29.push(
                            "the first action does not open exactly the parent ingredient by \
                             the claim's own hashed reference"
                                .to_string(),
                        );
                    }
                    // The writer's reference is a URL and a hash; any other
                    // key in it is signed content the profile did not list.
                    for k in refs
                        .iter()
                        .flat_map(|r| r.as_object().into_iter().flatten())
                        .map(|(k, _)| k)
                        .filter(|k| !["url", "hash"].contains(&k.as_str()))
                    {
                        p29.push(format!(
                            "the opened ingredient reference holds {k} (only url and hash)"
                        ));
                    }
                }
                other => p29.push(format!(
                    "{} ingredients, not exactly one parent",
                    other.len()
                )),
            }
        }
    }
    r.check(
        29,
        p29,
        "parent id derived from the binding's receipt_entry_hash, opened by the first action",
    );
}

/// What a hard binding holds beyond what rule 11 reads, for either kind: a
/// key that is not the assertion's own, an exclusion entry with a key
/// besides `start` and `length`, or padding that is not zero bytes. The
/// `c2pa` crate pads the assertion (`pad`, and `pad2` when the sizes fall
/// that way) so its length does not move when the hash is filled in, and it
/// pads with zeros. The padding is signed content, so anything else in it
/// is something the profile did not list. How many zero bytes there are is
/// the crate's choice and is not held.
fn hard_binding_extras(v: &Value) -> Vec<String> {
    let mut p = Vec::new();
    for (k, value) in v.as_object().into_iter().flatten() {
        match k.as_str() {
            "alg" | "name" | "hash" => {}
            "exclusions" => {
                let foreign = value.as_array().into_iter().flatten().any(|e| {
                    e.as_object()
                        .is_none_or(|o| o.keys().any(|k| k != "start" && k != "length"))
                });
                if foreign {
                    p.push("an exclusion holds more than start and length".to_string());
                }
            }
            "pad" | "pad2" => {
                if !b64_bytes(value).is_some_and(|b| b.iter().all(|x| *x == 0)) {
                    p.push(format!("{k} is not zero bytes"));
                }
            }
            other => p.push(format!("hard binding key {other}")),
        }
    }
    p
}

/// Rule 24: every time stamp present is held to what it must cover, to its
/// TSA signature, to the `genTime` bounds and, with a TSA anchor, to that
/// anchor. With no time stamp there is nothing to check, and the rule
/// passes: the profile does not require one.
fn check_time_stamps(r: &mut Rules, stamps: &[TimeStampView], ctx: &CheckContext) {
    use c2pa_time_stamp::{EARLIEST_GEN_TIME_UNIX, MAX_FUTURE_SKEW_S, PLACEMENT_DETACHED};
    if stamps.is_empty() {
        r.put(
            24,
            Verdict::Pass,
            "no time stamp (optional; nothing to check)",
        );
        return;
    }
    let mut p = Vec::new();
    for (i, ts) in stamps.iter().enumerate() {
        let what = if ts.placement == PLACEMENT_DETACHED {
            format!("time stamp {i} (detached)")
        } else {
            format!("time stamp {i} (claim signature)")
        };
        let Some(t) = &ts.token else {
            p.push(format!(
                "{what} unreadable: {}",
                ts.unreadable.as_deref().unwrap_or("no token")
            ));
            continue;
        };
        if !ts.covers() {
            let covered = if ts.placement == PLACEMENT_DETACHED {
                "the sidecar bytes"
            } else {
                "the claim signature"
            };
            // The verifier stops at the imprint, so its signature and trust
            // verdicts say the same thing again: one problem, not three.
            p.push(format!("{what} covers other bytes, not {covered}"));
            continue;
        }
        if ts.signature != "validated" {
            p.push(format!(
                "{what}: the TSA signature does not check ({})",
                ts.signature
            ));
        }
        match t.gen_time_unix {
            None => p.push(format!("{what}: genTime {:?} does not parse", t.gen_time)),
            Some(g) if g < EARLIEST_GEN_TIME_UNIX => p.push(format!(
                "{what}: genTime {} is before 2026-01-01T00:00:00Z, the earliest a profile \
                 manifest can be signed",
                t.gen_time
            )),
            Some(g) if g > ctx.now_unix.saturating_add(MAX_FUTURE_SKEW_S) => p.push(format!(
                "{what}: genTime {} is more than {MAX_FUTURE_SKEW_S} s past this checker's clock",
                t.gen_time
            )),
            Some(_) => {}
        }
        if ctx.tsa_anchored && ts.tsa_trust.as_deref() != Some("trusted") {
            p.push(format!(
                "{what}: the TSA does not chain to the supplied TSA anchor ({})",
                ts.tsa_trust.as_deref().unwrap_or("not checked")
            ));
        }
    }
    if !p.is_empty() {
        r.put(24, Verdict::Fail, p.join("; "));
        return;
    }
    let gen = stamps
        .iter()
        .filter_map(|t| t.token.as_ref())
        .map(|t| t.gen_time.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if ctx.tsa_anchored {
        r.put(
            24,
            Verdict::Pass,
            format!("genTime {gen}; the TSA chains to the supplied TSA anchor"),
        );
    } else {
        r.put(
            24,
            Verdict::NotAnchored,
            format!(
                "genTime {gen}; time stamp present, TSA not anchored: no TSA anchor supplied \
                 (not a failure, not a trust claim)"
            ),
        );
    }
}

/// The committed fixture, `spec/fixtures/c2pa_witness_profile_v1/`.
///
/// `bundle.json` is written by the stdlib-only generator
/// (`spec/fixtures/gen_c2pa_witness_profile_v1.py`), which also re-checks
/// the committed manifest's structure on its own. This module writes the
/// rest from it: `manifest.c2pa` (the profile writer's output under a
/// published test seed), `view.json` (the manifest's [`ProfileView`]) and
/// `report.json` (the checker report, anchored on the seed's device CA and
/// pinned to the seed's device key, both re-derived rather than committed).
///
/// The manifest bytes are not reproducible: the `c2pa` crate salts every
/// assertion box with random bytes. So [`check_fixture`](fixture::check_fixture) does not
/// regenerate them; it checks that a freshly signed manifest has exactly the
/// committed view, and that the committed manifest still reads to that view
/// and that report.
pub mod fixture {
    use super::*;
    use crate::c2pa_export::{
        credentials_from_seed, sign_export_sidecar, AuthMode, DeclaredRedaction, ProfileInputs,
        RedactionReason,
    };
    use std::path::Path;

    /// The fixture's device seed: a published test seed, never a device's.
    pub const SEED: &str = "devkey:test:c2pa-witness-profile-v1-fixture-0123456789";
    /// Ruleset identifier of the fixture.
    pub const RULESET_ID: &str = "ruleset:fixture-v1";
    /// Kernel version of the fixture (fixed, so a release bump does not move it).
    pub const KERNEL_VERSION: &str = "0.0.0-fixture";

    /// The profile inputs of the fixture, every hash derived from a label.
    pub fn inputs() -> ProfileInputs {
        let h = |tag: &str| -> [u8; 32] { Sha256::digest(tag.as_bytes()).into() };
        ProfileInputs {
            receipt_entry_hash: h("c2pa_witness_profile_v1 fixture receipt entry"),
            artifact_hash: h("c2pa_witness_profile_v1 fixture artifact"),
            auth_mode: AuthMode::SelfExport,
            ruleset_id: RULESET_ID.to_string(),
            ruleset_hash: h(RULESET_ID),
            kernel_version: KERNEL_VERSION.to_string(),
            redactions: vec![DeclaredRedaction {
                reason: RedactionReason::PiiPresent,
                region: vec![serde_json::json!({
                    "type": "identified",
                    "item": { "identifier": "json-pointer", "value": "/operator_note" }
                })],
            }],
        }
    }

    fn pretty(v: &impl Serialize) -> Result<Vec<u8>> {
        let mut out = serde_json::to_vec_pretty(v)?;
        out.push(b'\n');
        Ok(out)
    }

    /// A freshly signed fixture manifest, its view, and what the fixture is
    /// checked against: the seed's device CA and the seed's device key.
    fn fresh_view(bundle: &[u8]) -> Result<(Vec<u8>, String, [u8; 32], ProfileView)> {
        let creds = credentials_from_seed(SEED)?;
        let manifest = sign_export_sidecar(bundle, &creds, &inputs())?;
        let view = inspect(&manifest, bundle, Some(&creds.ca_cert_pem))?;
        let device_key = creds.device_public_key;
        Ok((manifest, creds.ca_cert_pem, device_key, view))
    }

    /// Write every Rust-owned fixture file into `dir` from its `bundle.json`.
    pub fn write_fixture(dir: &Path) -> Result<()> {
        let bundle = std::fs::read(dir.join("bundle.json"))
            .map_err(|e| anyhow!("read bundle.json (run the generator first): {e}"))?;
        let (manifest, ca_pem, device_key, view) = fresh_view(&bundle)?;
        let report = check_manifest(&manifest, &bundle, Some(&ca_pem), Some(&device_key))?;
        if !report.conforms {
            return Err(anyhow!("fixture manifest outside the profile"));
        }
        std::fs::write(dir.join("manifest.c2pa"), &manifest)?;
        std::fs::write(dir.join("view.json"), pretty(&view)?)?;
        std::fs::write(dir.join("report.json"), pretty(&report)?)?;
        Ok(())
    }

    /// Every way the committed fixture in `dir` differs from what this build
    /// produces; empty when it is current.
    pub fn check_fixture(dir: &Path) -> Result<Vec<String>> {
        let read =
            |name: &str| std::fs::read(dir.join(name)).map_err(|e| anyhow!("read {name}: {e}"));
        let bundle = read("bundle.json")?;
        let mut problems = Vec::new();
        let (_, ca_pem, device_key, view) = fresh_view(&bundle)?;
        let committed_view = read("view.json")?;
        if pretty(&view)? != committed_view {
            problems.push("view.json: a freshly signed manifest reads differently".to_string());
        }
        let manifest = read("manifest.c2pa")?;
        let committed = inspect(&manifest, &bundle, Some(&ca_pem))?;
        if pretty(&committed)? != committed_view {
            problems.push("manifest.c2pa: does not read to view.json".to_string());
        }
        let report = check_manifest(&manifest, &bundle, Some(&ca_pem), Some(&device_key))?;
        if !report.conforms {
            problems.push(format!(
                "manifest.c2pa: outside the profile: {}",
                report.failures().join("; ")
            ));
        }
        if pretty(&report)? != read("report.json")? {
            problems.push("report.json: not the checker's report on manifest.c2pa".to_string());
        }
        Ok(problems)
    }

    /// The time-stamped fixture, `spec/fixtures/c2pa_witness_profile_v1_time_stamp/`
    /// (profile v1 revision 1, spec §12), beside the base fixture `base`
    /// (whose `bundle.json` and `manifest.c2pa` it reads and never writes):
    ///
    /// - `manifest.c2pa`: the profile writer's output over the base
    ///   `bundle.json`, under the same seed and inputs, its claim signature
    ///   time-stamped by a throwaway test TSA;
    /// - `tsa_anchor.crt`: that TSA's root certificate, PEM (its key was
    ///   discarded when the fixture was written);
    /// - `detached.tsr`: the same TSA's reply over SHA-256 of the base
    ///   fixture's `manifest.c2pa`, which stays byte-identical;
    /// - `view.json`, `report.json`, `detached_report.json`: the checker's
    ///   reading, anchored on the seed's device CA and on `tsa_anchor.crt`.
    ///
    /// A token carries the TSA's clock, so the fixture cannot be re-signed
    /// to the same view; [`check_time_stamped_fixture`] checks that the
    /// committed files still read and check to the committed JSON. It is
    /// written by an ignored test in `tests/c2pa_time_stamp.rs`, which runs
    /// a local TSA under `openssl`.
    pub fn write_time_stamped_fixture(
        dir: &Path,
        base: &Path,
        time_stamp: &crate::c2pa_export::ClaimTimeStamp,
    ) -> Result<()> {
        let bundle = std::fs::read(base.join("bundle.json"))?;
        let base_manifest = std::fs::read(base.join("manifest.c2pa"))?;
        let creds = credentials_from_seed(SEED)?;
        let manifest = crate::c2pa_export::sign_export_sidecar_time_stamped(
            &bundle,
            &creds,
            &inputs(),
            time_stamp,
        )?;
        let (digest, _) = c2pa_time_stamp::detached_request(&base_manifest);
        let detached = (time_stamp.request)(&digest)?;
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join("manifest.c2pa"), &manifest)?;
        std::fs::write(dir.join("tsa_anchor.crt"), &time_stamp.tsa_anchor_pem)?;
        std::fs::write(dir.join("detached.tsr"), &detached)?;
        let (view, report, detached_report) = time_stamped_readings(dir, base)?;
        if !report.conforms || !detached_report.conforms {
            return Err(anyhow!("time-stamped fixture outside the profile"));
        }
        std::fs::write(dir.join("view.json"), pretty(&view)?)?;
        std::fs::write(dir.join("report.json"), pretty(&report)?)?;
        std::fs::write(dir.join("detached_report.json"), pretty(&detached_report)?)?;
        Ok(())
    }

    /// The view and report of the time-stamped manifest, and the report of
    /// the base manifest with the detached token, as this build reads them.
    fn time_stamped_readings(
        dir: &Path,
        base: &Path,
    ) -> Result<(ProfileView, ProfileReport, ProfileReport)> {
        let read = |d: &Path, name: &str| {
            std::fs::read(d.join(name)).map_err(|e| anyhow!("read {name}: {e}"))
        };
        let bundle = read(base, "bundle.json")?;
        let base_manifest = read(base, "manifest.c2pa")?;
        let manifest = read(dir, "manifest.c2pa")?;
        let tsa_anchor = String::from_utf8(read(dir, "tsa_anchor.crt")?)?;
        let detached = read(dir, "detached.tsr")?;
        let creds = credentials_from_seed(SEED)?;
        let device_key = creds.device_public_key;
        let view = inspect_with(
            &manifest,
            &bundle,
            Some(&creds.ca_cert_pem),
            Some(&tsa_anchor),
            None,
        )?;
        let anchored = |detached_time_stamp| CheckInputs {
            anchor_pem: Some(&creds.ca_cert_pem),
            device_key: Some(&device_key),
            tsa_anchor_pem: Some(&tsa_anchor),
            detached_time_stamp,
        };
        let report = check_manifest_with(&manifest, &bundle, &anchored(None))?;
        let detached_report =
            check_manifest_with(&base_manifest, &bundle, &anchored(Some(&detached)))?;
        Ok((view, report, detached_report))
    }

    /// Every way the committed time-stamped fixture in `dir` differs from
    /// what this build reads; empty when it is current.
    pub fn check_time_stamped_fixture(dir: &Path, base: &Path) -> Result<Vec<String>> {
        let (view, report, detached_report) = time_stamped_readings(dir, base)?;
        let mut problems = Vec::new();
        for (name, value, ok) in [
            ("view.json", pretty(&view)?, true),
            ("report.json", pretty(&report)?, report.conforms),
            (
                "detached_report.json",
                pretty(&detached_report)?,
                detached_report.conforms,
            ),
        ] {
            let committed =
                std::fs::read(dir.join(name)).map_err(|e| anyhow!("read {name}: {e}"))?;
            if value != committed {
                problems.push(format!("{name}: the committed files read differently"));
            }
            if !ok {
                problems.push(format!("{name}: outside the profile"));
            }
        }
        Ok(problems)
    }

    /// Width of the frame fixture's synthetic test pattern.
    #[cfg(feature = "c2pa-media")]
    pub const FRAME_WIDTH: u32 = 48;
    /// Height of the frame fixture's synthetic test pattern.
    #[cfg(feature = "c2pa-media")]
    pub const FRAME_HEIGHT: u32 = 32;

    /// The frame fixture's inputs, every hash derived from a label (the
    /// unseal record and its commitment are labels, not a real unseal).
    #[cfg(feature = "c2pa-media")]
    pub fn frame_inputs() -> crate::c2pa_media::FrameInputs {
        let h = |tag: &str| -> [u8; 32] { Sha256::digest(tag.as_bytes()).into() };
        crate::c2pa_media::FrameInputs {
            unsealed_entry_hash: h("c2pa_witness_profile_v1 frame fixture unsealed entry"),
            plaintext_commitment: h("c2pa_witness_profile_v1 frame fixture plaintext commitment"),
            ruleset_id: RULESET_ID.to_string(),
            ruleset_hash: h(RULESET_ID),
            kernel_version: KERNEL_VERSION.to_string(),
        }
    }

    /// A freshly rendered frame fixture PNG, its view, and the CA and
    /// device key it is checked against.
    #[cfg(feature = "c2pa-media")]
    fn fresh_frame() -> Result<(Vec<u8>, String, [u8; 32], ProfileView)> {
        let creds = credentials_from_seed(SEED)?;
        let pixels = crate::c2pa_media::test_pattern(FRAME_WIDTH, FRAME_HEIGHT);
        let png = crate::c2pa_media::render_disclosed_frame(
            &pixels,
            FRAME_WIDTH,
            FRAME_HEIGHT,
            &creds,
            &frame_inputs(),
        )?;
        let view = inspect_png(&png, Some(&creds.ca_cert_pem), None)?;
        Ok((png, creds.ca_cert_pem, creds.device_public_key, view))
    }

    #[cfg(feature = "c2pa-media")]
    fn frame_report(png: &[u8], ca_pem: &str, device_key: &[u8; 32]) -> Result<ProfileReport> {
        check_png(
            png,
            &CheckInputs {
                anchor_pem: Some(ca_pem),
                device_key: Some(device_key),
                tsa_anchor_pem: None,
                detached_time_stamp: None,
            },
        )
    }

    /// The disclosed-frame fixture,
    /// `spec/fixtures/c2pa_witness_profile_v1_frame/` (profile v1 revision
    /// 2, spec §13): `frame.png`, the renderer's output over a synthetic
    /// test pattern under [`SEED`] and [`frame_inputs`]; `view.json`, its
    /// reading anchored on the seed's device CA; `report.json`, the
    /// checker's report, also held to the seed's device key. The assertion
    /// salts and the signature differ on every signing, so the bytes are
    /// not pinned; the view is (the action's ingredient reference reads as
    /// [`HASH_EQUALS_CLAIM_REFERENCE`]).
    #[cfg(feature = "c2pa-media")]
    pub fn write_frame_fixture(dir: &Path) -> Result<()> {
        let (png, ca_pem, device_key, view) = fresh_frame()?;
        let report = frame_report(&png, &ca_pem, &device_key)?;
        if !report.conforms {
            return Err(anyhow!("frame fixture outside the profile"));
        }
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join("frame.png"), &png)?;
        std::fs::write(dir.join("view.json"), pretty(&view)?)?;
        std::fs::write(dir.join("report.json"), pretty(&report)?)?;
        Ok(())
    }

    /// Every way the committed frame fixture in `dir` differs from what this
    /// build produces; empty when it is current.
    #[cfg(feature = "c2pa-media")]
    pub fn check_frame_fixture(dir: &Path) -> Result<Vec<String>> {
        let read =
            |name: &str| std::fs::read(dir.join(name)).map_err(|e| anyhow!("read {name}: {e}"));
        let mut problems = Vec::new();
        let (_, ca_pem, device_key, view) = fresh_frame()?;
        let committed_view = read("view.json")?;
        if pretty(&view)? != committed_view {
            problems.push("view.json: a freshly rendered frame reads differently".to_string());
        }
        let png = read("frame.png")?;
        let committed = inspect_png(&png, Some(&ca_pem), None)?;
        if pretty(&committed)? != committed_view {
            problems.push("frame.png: does not read to view.json".to_string());
        }
        let report = frame_report(&png, &ca_pem, &device_key)?;
        if !report.conforms {
            problems.push(format!(
                "frame.png: outside the profile: {}",
                report.failures().join("; ")
            ));
        }
        if pretty(&report)? != read("report.json")? {
            problems.push("report.json: not the checker's report on frame.png".to_string());
        }
        Ok(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c2pa_export::{
        credentials_from_seed, profile_definition, sign_definition, sign_export_sidecar, AuthMode,
        C2paCredentials, DeclaredRedaction, ProfileInputs, RedactionReason,
    };

    const SEED: &str = "devkey:test:c2pa-0123456789abcdef0123456789abcdef";
    const OTHER_SEED: &str = "devkey:test:c2pa-fedcba9876543210fedcba9876543210";
    const BUNDLE: &[u8] = br#"{"artifact":{"batches":[]},"operator_note":"[redacted]"}"#;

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
            redactions: vec![DeclaredRedaction {
                reason: RedactionReason::PiiPresent,
                region: vec![serde_json::json!({
                    "type": "identified",
                    "item": { "identifier": "json-pointer", "value": "/operator_note" }
                })],
            }],
        }
    }

    fn creds() -> C2paCredentials {
        credentials_from_seed(SEED).expect("credentials")
    }

    /// The device key `SEED` derives: what a verifier holds apart from the
    /// manifest.
    fn device_key() -> [u8; 32] {
        crate::signing_key_from_seed(SEED)
            .expect("seed")
            .verifying_key()
            .to_bytes()
    }

    /// Anchored, and pinned to the device key.
    fn ctx() -> CheckContext {
        CheckContext {
            bundle_sha256: Sha256::digest(BUNDLE).into(),
            anchored: true,
            device_key: Some(device_key()),
            tsa_anchored: false,
            now_unix: now_unix(),
        }
    }

    fn witness_mut(view: &mut ProfileView) -> &mut Value {
        view.assertion_store
            .get_mut(WITNESS_ASSERTION_LABEL_V2)
            .unwrap()
    }

    /// A conforms view: the profile writer's output, read anchored.
    fn good_view() -> ProfileView {
        let c = creds();
        let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).expect("sign");
        inspect(&manifest, BUNDLE, Some(&c.ca_cert_pem)).expect("inspect")
    }

    /// Sign the profile definition after `alter` changed it, with no
    /// profile check, and check the result anchored.
    fn signed_variant(
        alter: impl FnOnce(&mut Value, &mut Vec<(String, Value)>),
        hard_bindings: usize,
    ) -> Result<ProfileReport> {
        let c = creds();
        let (mut def, mut extra) = profile_definition(BUNDLE, &c, &inputs())?;
        alter(&mut def, &mut extra);
        let manifest = sign_definition(BUNDLE, &c, def, &extra, hard_bindings)?;
        check_manifest(
            &manifest,
            BUNDLE,
            Some(&c.ca_cert_pem),
            Some(&c.device_public_key),
        )
    }

    fn failed(view: &ProfileView) -> Vec<String> {
        check_view(view, &ctx())
            .failed_names()
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    #[track_caller]
    fn assert_only(report: &ProfileReport, name: &str) {
        assert_eq!(
            report.failed_names(),
            vec![name],
            "{:#?}",
            report.failures()
        );
        assert!(!report.conforms);
    }

    #[track_caller]
    fn assert_view_only(view: &ProfileView, name: &str) {
        assert_only(&check_view(view, &ctx()), name);
    }

    fn add_assertion(view: &mut ProfileView, label: &str, data: Value) {
        view.assertion_store.insert(label.to_string(), data);
        view.assertion_refs.push(label.to_string());
    }

    fn actions_mut(view: &mut ProfileView) -> &mut Vec<Value> {
        view.assertion_store
            .get_mut("c2pa.actions.v2")
            .unwrap()
            .get_mut("actions")
            .unwrap()
            .as_array_mut()
            .unwrap()
    }

    // Reading a PNG into a view needs `c2pa-media`; holding a view to the
    // rules does not. The frame tests here start from the committed fixture
    // view, so they run in every build that has the checker; the tests in
    // `c2pa_media` sign real frames where the file itself is the subject.
    const FRAME_VIEW: &str =
        include_str!("../spec/fixtures/c2pa_witness_profile_v1_frame/view.json");
    const FRAME_REPORT: &str =
        include_str!("../spec/fixtures/c2pa_witness_profile_v1_frame/report.json");

    fn frame_view() -> ProfileView {
        serde_json::from_str(FRAME_VIEW).expect("the committed frame view")
    }

    /// What `check_png` checks the fixture under: anchored, and pinned to
    /// the fixture seed's device key. A frame's rule 11 reads the hash the
    /// view carries, so `bundle_sha256` is not read.
    fn frame_ctx() -> CheckContext {
        CheckContext {
            bundle_sha256: [0u8; 32],
            anchored: true,
            device_key: Some(
                credentials_from_seed(fixture::SEED)
                    .expect("credentials")
                    .device_public_key,
            ),
            tsa_anchored: false,
            now_unix: now_unix(),
        }
    }

    #[track_caller]
    fn assert_frame_only(view: &ProfileView, name: &str) {
        assert_only(&check_view(view, &frame_ctx()), name);
    }

    /// The one ingredient reference of a frame's first action.
    fn opened_reference_mut(view: &mut ProfileView) -> &mut Value {
        &mut actions_mut(view)[0]["parameters"]["ingredients"][0]
    }

    fn hard_binding_mut(view: &mut ProfileView) -> &mut Value {
        view.assertion_store.get_mut("c2pa.hash.data").unwrap()
    }

    // ── Positive ───────────────────────────────────────────────────────────

    #[test]
    fn writer_output_passes_every_rule_anchored() {
        let view = good_view();
        let report = check_view(&view, &ctx());
        assert!(report.conforms, "{:#?}", report.failures());
        assert_eq!(report.rules.len(), EXPORT_RULE_COUNT);
        assert_eq!(report.revision, EXPORT_RULES_REVISION);
        assert_eq!(report.kind, None);
        for (rule, (n, name, _)) in report.rules.iter().zip(RULES) {
            assert_eq!((rule.number, rule.name.as_str()), (n, name));
            assert_eq!(rule.verdict, Verdict::Pass, "{name}: {}", rule.detail);
        }
        assert_eq!(view.validation_state, "Trusted");
        assert!(view
            .assertion_store
            .contains_key(WITNESS_ASSERTION_LABEL_V2));
        // The declared redaction survived the crate's encoding.
        assert_eq!(report.rules[18].detail, "1 redaction(s), each typed");
    }

    #[test]
    fn unanchored_check_reports_not_anchored_not_failure() {
        let c = creds();
        let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
        let report = check_manifest(&manifest, BUNDLE, None, Some(&c.device_public_key)).unwrap();
        assert!(report.conforms, "{:#?}", report.failures());
        assert!(!report.anchored);
        assert_eq!(report.rules[5].verdict, Verdict::NotAnchored);
        // The pin does not depend on the anchor.
        assert_eq!(report.rules[4].verdict, Verdict::Pass);
    }

    #[test]
    fn unpinned_check_reports_not_pinned_not_failure() {
        let c = creds();
        let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
        let report = check_manifest(&manifest, BUNDLE, Some(&c.ca_cert_pem), None).unwrap();
        assert!(report.conforms, "{:#?}", report.failures());
        for rule in &report.rules {
            let want = if rule.number == 5 {
                Verdict::NotPinned
            } else {
                Verdict::Pass
            };
            assert_eq!(rule.verdict, want, "{}: {}", rule.name, rule.detail);
        }
        assert!(
            report.rules[4]
                .detail
                .contains("the key the manifest names"),
            "{}",
            report.rules[4].detail
        );
    }

    #[test]
    fn a_hash_only_ingredient_is_inside_the_profile() {
        let mut view = good_view();
        add_assertion(
            &mut view,
            "c2pa.ingredient.v3",
            serde_json::json!({
                "relationship": "parentOf",
                "claimSignature": {
                    "url": "self#jumbf=/c2pa/urn:c2pa:sealed/c2pa.signature",
                    "hash": format!("b64'{}'", b64(&h("sealed original"))),
                }
            }),
        );
        assert!(failed(&view).is_empty(), "{:?}", failed(&view));
    }

    #[test]
    fn bucket_aligned_date_times_pass_and_precise_ones_do_not() {
        assert_eq!(precise_datetime("2026-12-26T13:00:00Z"), None);
        assert_eq!(precise_datetime("2026-12-26T13:10"), None);
        assert!(precise_datetime("2026-12-26T13:05:00Z").is_some());
        assert!(precise_datetime("2026-12-26T13:00:07Z").is_some());
        assert!(precise_datetime("2026-12-26T13:00:00.5Z").is_some());
        assert_eq!(precise_datetime("no date here"), None);
    }

    fn b64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n =
                chunk.iter().fold(0u32, |acc, &b| (acc << 8) | b as u32) << (8 * (3 - chunk.len()));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    // ── One negative per rule ─────────────────────────────────────────────

    #[test]
    fn rule_01_a_second_manifest_in_the_store() {
        let mut view = good_view();
        view.manifest_count = 2;
        assert_view_only(&view, "single_manifest");
    }

    #[test]
    fn rule_02_a_v1_claim() {
        let mut view = good_view();
        view.claim_version = 1;
        assert_view_only(&view, "claim_v2");
    }

    #[test]
    fn rule_03_a_tampered_bundle_fails_validation() {
        let c = creds();
        let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
        let mut tampered = BUNDLE.to_vec();
        tampered[3] ^= 1;
        match check_manifest(
            &manifest,
            &tampered,
            Some(&c.ca_cert_pem),
            Some(&c.device_public_key),
        ) {
            Ok(report) => assert!(
                report.failed_names().contains(&"signature_valid"),
                "{:#?}",
                report.failures()
            ),
            Err(e) => assert!(e.to_string().contains("unreadable"), "{e}"),
        }
        let mut view = good_view();
        view.failure_codes
            .push("claimSignature.mismatch".to_string());
        assert_view_only(&view, "signature_valid");
    }

    #[test]
    fn rule_04_a_non_ed25519_signature() {
        let mut view = good_view();
        view.signature_alg = Some("Es256".to_string());
        assert_view_only(&view, "device_chain");
        let mut view = good_view();
        view.cert_chain.reverse();
        assert!(failed(&view).contains(&"device_chain".to_string()));
    }

    /// A stated limit, pinned so that the spec's sentence about it stays
    /// true ("What the checker does not read"). The checker judges what the
    /// reader reports, and the reader does not report bytes the claim
    /// signature does not cover: the `pad` of the signature's COSE
    /// unprotected header is such bytes. The day this fails, the limit was
    /// closed: make it the refusal and strike the sentence (backlog A161).
    #[test]
    fn unsigned_pad_bytes_are_not_read_a_stated_limit() {
        let c = creds();
        let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
        // CBOR: the text key "pad", then a byte string. The longest one is
        // the signature's (the hard binding carries a short, signed one).
        let key = b"\x63pad";
        let body = (0..manifest.len() - key.len())
            .filter(|i| manifest[*i..].starts_with(key))
            .filter_map(|i| {
                let at = i + key.len();
                let (start, len) = match manifest[at] {
                    0x58 => (at + 2, manifest[at + 1] as usize),
                    0x59 => (
                        at + 3,
                        u16::from_be_bytes([manifest[at + 1], manifest[at + 2]]) as usize,
                    ),
                    _ => return None,
                };
                Some(start..start + len)
            })
            .max_by_key(|r| r.len())
            .expect("a pad header");
        assert!(
            body.len() >= 64 && manifest[body.clone()].iter().all(|b| *b == 0),
            "the writer's pad is zero-filled"
        );
        let stowaway = b"lat=37.7749 lon=-122.4194 seen 2026-12-26T13:05:07Z ";
        let mut altered = manifest.clone();
        for (i, b) in altered[body].iter_mut().enumerate() {
            *b = stowaway[i % stowaway.len()];
        }
        let check = |m: &[u8]| {
            let report =
                check_manifest(m, BUNDLE, Some(&c.ca_cert_pem), Some(&c.device_public_key))
                    .unwrap();
            serde_json::to_value(&report).unwrap()
        };
        let report = check(&altered);
        assert_eq!(report["conforms"], true);
        assert_eq!(report, check(&manifest));
    }

    /// A chain nobody signed. The device CA's key is replaced by a
    /// small-order key and both X.509 signatures by `(R = identity, s = 0)`,
    /// which that key accepts over any bytes unless verification is strict
    /// (the premise is asserted in the rule 5 test of the same pair, below).
    /// The device key vouches for this CA, so the chain rule alone decides.
    #[test]
    fn rule_04_a_chain_under_a_weak_ca_key_is_refused() {
        use ed25519_dalek::Signer;
        // SubjectPublicKeyInfo of an Ed25519 key, up to the key itself.
        const SPKI: [u8; 12] = [
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        let mut weak = [0u8; 64];
        weak[0] = 1;
        let mut view = good_view();
        let mut leaf = hex::decode(&view.cert_chain[0]).unwrap();
        let mut ca = hex::decode(&view.cert_chain[1]).unwrap();
        let key_at = ca.windows(SPKI.len()).position(|w| w == SPKI).unwrap() + SPKI.len();
        ca[key_at..key_at + 32].copy_from_slice(&weak[..32]);
        // A certificate ends with its signature.
        let end = ca.len();
        ca[end - 64..].copy_from_slice(&weak);
        let end = leaf.len();
        leaf[end - 64..].copy_from_slice(&weak);
        let ca_sha: [u8; 32] = Sha256::digest(&ca).into();
        let sig = crate::signing_key_from_seed(SEED)
            .unwrap()
            .sign(&device_ca_binding_message(&ca_sha));
        view.cert_chain = vec![hex::encode(leaf), hex::encode(ca)];
        let w = witness_mut(&mut view);
        w["device_ca_sha256"] = Value::String(hex::encode(ca_sha));
        w["device_ca_binding"] = Value::String(hex::encode(sig.to_bytes()));
        let report = check_view(&view, &ctx());
        assert_only(&report, "device_chain");
        assert_eq!(
            report.rules[3].detail,
            "device CA is not self-signed; leaf is not issued by the device CA"
        );
    }

    #[test]
    fn rule_05_a_device_ca_binding_that_does_not_verify() {
        let mut view = good_view();
        let w = witness_mut(&mut view);
        let sig = w["device_ca_binding"].as_str().unwrap().to_string();
        let flipped = if sig.starts_with('0') { "1" } else { "0" }.to_string() + &sig[1..];
        w["device_ca_binding"] = Value::String(flipped);
        assert_view_only(&view, "device_ca_binding");
    }

    /// The whole point of the pin. Someone else's device writes a complete
    /// manifest over this bundle, naming this disclosure's receipt, under its
    /// own key and its own CA, and hands over its own anchor with it. Every
    /// rule that reads the manifest alone passes: the manifest agrees with
    /// itself. Only a device key from outside the manifest tells them apart.
    #[test]
    fn rule_05_another_devices_manifest_fails_under_the_pinned_key() {
        let other = credentials_from_seed(OTHER_SEED).unwrap();
        let manifest = sign_export_sidecar(BUNDLE, &other, &inputs()).unwrap();

        let pinned = check_manifest(
            &manifest,
            BUNDLE,
            Some(&other.ca_cert_pem),
            Some(&device_key()),
        )
        .unwrap();
        assert_only(&pinned, "device_ca_binding");
        assert_eq!(pinned.rules[5].verdict, Verdict::Pass, "its own anchor");
        assert!(
            pinned.rules[4]
                .detail
                .contains("not the device key this check was given"),
            "{}",
            pinned.rules[4].detail
        );

        // Unpinned, nothing can refuse it, and the verdict says which
        // question went unasked.
        let unpinned = check_manifest(&manifest, BUNDLE, Some(&other.ca_cert_pem), None).unwrap();
        assert!(unpinned.conforms, "{:#?}", unpinned.failures());
        assert_eq!(unpinned.rules[4].verdict, Verdict::NotPinned);
    }

    /// Naming the device's key is not enough: the binding has to be that
    /// key's signature over this chain's CA.
    #[test]
    fn rule_05_naming_the_device_key_without_its_signature() {
        let other = credentials_from_seed(OTHER_SEED).unwrap();
        let manifest = sign_export_sidecar(BUNDLE, &other, &inputs()).unwrap();
        let mut view = inspect(&manifest, BUNDLE, Some(&other.ca_cert_pem)).unwrap();
        witness_mut(&mut view)["device_public_key"] = Value::String(hex::encode(device_key()));
        let report = check_view(&view, &ctx());
        assert_only(&report, "device_ca_binding");
        assert_eq!(
            report.rules[4].detail,
            "device_ca_binding does not verify under device_public_key"
        );
    }

    /// The device key vouching for some other CA says nothing about the CA
    /// that signed this manifest.
    #[test]
    fn rule_05_a_binding_for_a_ca_that_is_not_the_chains() {
        use ed25519_dalek::Signer;
        let mut view = good_view();
        let other_ca = h("some other device CA");
        let sig = crate::signing_key_from_seed(SEED)
            .unwrap()
            .sign(&device_ca_binding_message(&other_ca));
        let w = witness_mut(&mut view);
        w["device_ca_sha256"] = Value::String(hex::encode(other_ca));
        w["device_ca_binding"] = Value::String(hex::encode(sig.to_bytes()));
        let report = check_view(&view, &ctx());
        assert_only(&report, "device_ca_binding");
        assert_eq!(
            report.rules[4].detail,
            "device_ca_sha256 is not the chain's device CA"
        );
    }

    /// Under a small-order key `(R = identity, s = 0)` verifies for every
    /// message unless verification is strict. Such a binding is refused,
    /// pinned or not.
    #[test]
    fn rule_05_a_weak_device_key_is_refused() {
        let identity = format!("01{}", "00".repeat(31));
        let binding = format!("{identity}{}", "00".repeat(32));
        // The premise, checked here and not assumed: verification that is
        // not strict accepts this pair over any message at all.
        {
            use ed25519_dalek::Verifier;
            let key = ed25519_dalek::VerifyingKey::from_bytes(&hex32(&identity).unwrap()).unwrap();
            let sig: [u8; 64] = hex::decode(&binding).unwrap().try_into().unwrap();
            assert!(key
                .verify(b"any message at all", &Signature::from_bytes(&sig))
                .is_ok());
        }
        let mut view = good_view();
        let w = witness_mut(&mut view);
        w["device_public_key"] = Value::String(identity);
        w["device_ca_binding"] = Value::String(binding);
        let unpinned = CheckContext {
            device_key: None,
            ..ctx()
        };
        let report = check_view(&view, &unpinned);
        assert_only(&report, "device_ca_binding");
        assert_eq!(report.rules[4].verdict, Verdict::Fail);
    }

    #[test]
    fn rule_06_a_wrong_anchor_is_not_trusted() {
        let c = creds();
        let manifest = sign_export_sidecar(BUNDLE, &c, &inputs()).unwrap();
        let wrong = credentials_from_seed(OTHER_SEED).unwrap();
        let report = check_manifest(
            &manifest,
            BUNDLE,
            Some(&wrong.ca_cert_pem),
            Some(&c.device_public_key),
        )
        .unwrap();
        assert_only(&report, "anchor_trusted");
    }

    #[test]
    fn rule_07_an_extra_generator_field() {
        let mut view = good_view();
        view.claim_generator_info["operator"] = Value::String("someone".into());
        assert_view_only(&view, "fixed_generator");
    }

    #[test]
    fn rule_08_a_caller_title() {
        let report = signed_variant(
            |def, _| def["title"] = Value::String("export-case-1234.json".into()),
            1,
        )
        .unwrap();
        assert_only(&report, "fixed_title");
    }

    #[test]
    fn rule_09_a_random_instance_id() {
        let mut view = good_view();
        view.instance_id = "xmp.iid:00000000-0000-4000-8000-000000000000".to_string();
        assert_view_only(&view, "instance_id_derived");
    }

    #[test]
    fn rule_10_a_second_hard_binding() {
        // Signed for real: the crate writes the second as c2pa.hash.data__1.
        let report = signed_variant(|_, _| {}, 2).unwrap();
        assert!(report.failed_names().contains(&"single_hard_binding"));
        let mut view = good_view();
        add_assertion(
            &mut view,
            "c2pa.hash.boxes",
            serde_json::json!({ "boxes": [] }),
        );
        assert_view_only(&view, "single_hard_binding");
    }

    #[test]
    fn rule_11_a_hard_binding_with_exclusions() {
        let mut view = good_view();
        view.assertion_store.get_mut("c2pa.hash.data").unwrap()["exclusions"] =
            serde_json::json!([{ "start": 0, "length": 4 }]);
        assert_view_only(&view, "whole_file_binding");
    }

    #[test]
    fn rule_11_a_hard_binding_holding_more_than_the_rule_reads() {
        // The assertion is signed, so a key the rule does not read, or
        // padding that is not zeros, is content the profile did not list.
        let alter = |key: &str, value: Value| {
            let mut view = good_view();
            hard_binding_mut(&mut view)[key] = value;
            view
        };
        for (key, value) in [
            ("note", Value::String("anything".into())),
            ("url", Value::String("https://example.invalid/asset".into())),
            ("pad", Value::String(format!("b64'{}'", b64(&[0, 1, 0])))),
            ("pad", Value::String("AAAA".into())),
            ("pad", serde_json::json!([0, 0, 0])),
            ("pad", Value::Null),
            ("pad2", Value::String(format!("b64'{}'", b64(b"x")))),
        ] {
            assert_view_only(&alter(key, value), "whole_file_binding");
        }
        // Zero bytes pass whatever their number, in either padding field:
        // how many there are is the `c2pa` crate's choice.
        for (key, len) in [("pad", 0usize), ("pad", 8), ("pad", 37), ("pad2", 4)] {
            let view = alter(key, Value::String(format!("b64'{}'", b64(&vec![0u8; len]))));
            assert_eq!(
                failed(&view),
                Vec::<String>::new(),
                "{key} of {len} zero bytes"
            );
        }
    }

    #[test]
    fn rule_18_an_actions_assertion_holding_more_than_its_actions() {
        for (key, value) in [
            ("allActionsIncluded", Value::Bool(true)),
            ("templates", serde_json::json!([])),
            ("note", Value::String("anything".into())),
        ] {
            let mut view = good_view();
            view.assertion_store.get_mut("c2pa.actions.v2").unwrap()[key] = value.clone();
            assert_view_only(&view, "closed_actions");
            let mut view = frame_view();
            view.assertion_store.get_mut("c2pa.actions.v2").unwrap()[key] = value;
            assert_frame_only(&view, "closed_actions");
        }
    }

    #[test]
    fn rule_12_an_exif_gps_assertion() {
        let report = signed_variant(
            |_, extra| {
                extra.push((
                    "stds.exif".to_string(),
                    serde_json::json!({ "exif:GPSLatitude": "39,21.102N" }),
                ))
            },
            1,
        )
        .unwrap();
        assert_only(&report, "no_metadata");
    }

    #[test]
    fn rule_13_a_thumbnail() {
        let mut view = good_view();
        add_assertion(
            &mut view,
            "c2pa.thumbnail.claim",
            serde_json::json!({ "format": "image/png" }),
        );
        assert_view_only(&view, "no_thumbnail");
    }

    #[test]
    fn rule_14_a_soft_binding() {
        let mut view = good_view();
        add_assertion(
            &mut view,
            "c2pa.soft-binding",
            serde_json::json!({ "alg": "com.example.watermark", "blocks": [] }),
        );
        assert_view_only(&view, "no_soft_binding");
    }

    #[test]
    fn rule_15_a_countersignature_time() {
        let mut view = good_view();
        view.signature_time = Some("2026-12-26T13:00:00+00:00".to_string());
        assert_view_only(&view, "countersignature_absent");
    }

    /// A view carrying one token on the claim signature, as `inspect_with`
    /// reports a good one: it covers, its signature checks, its TSA chains
    /// to the supplied anchor, and its genTime is the checker's now.
    fn stamped_view() -> ProfileView {
        let mut view = good_view();
        let imprint = hex::encode(h("countersignature"));
        let now = now_unix();
        view.signature_time = Some("2026-12-28T10:15:07+00:00".to_string());
        view.time_stamps = vec![TimeStampView {
            placement: c2pa_time_stamp::PLACEMENT_CLAIM_SIGNATURE.to_string(),
            header: Some(c2pa_time_stamp::HEADER_V2.to_string()),
            expected_imprint: imprint.clone(),
            token: Some(c2pa_time_stamp::TokenFacts {
                gen_time: "20261228101507Z".to_string(),
                gen_time_unix: Some(now),
                imprint,
                serial_hex: "02".to_string(),
                policy_oid: "1.3.6.1.4.1.13762.3".to_string(),
                tsa_signer_sha256: Some(hex::encode(h("tsa cert"))),
                tsa_common_name: Some("Test TSA".to_string()),
            }),
            unreadable: None,
            signature: "validated".to_string(),
            tsa_trust: Some("trusted".to_string()),
        }];
        view
    }

    fn tsa_ctx() -> CheckContext {
        CheckContext {
            tsa_anchored: true,
            ..ctx()
        }
    }

    #[test]
    fn rule_24_a_good_token_passes_anchored_and_reads_not_anchored_without() {
        let view = stamped_view();
        let report = check_view(&view, &tsa_ctx());
        assert!(report.conforms, "{:#?}", report.failures());
        assert_eq!(report.time_stamp_verdict(), Some(Verdict::Pass));
        assert!(report
            .time_stamp_line()
            .contains("genTime 2026-12-28T10:15:07Z, TSA \"Test TSA\""));
        let report = check_view(&view, &ctx());
        assert!(report.conforms);
        assert_eq!(report.time_stamp_verdict(), Some(Verdict::NotAnchored));
    }

    #[test]
    fn rule_15_two_time_stamps_or_a_v1_header() {
        let mut view = stamped_view();
        let second = view.time_stamps[0].clone();
        view.time_stamps.push(second);
        assert_only(&check_view(&view, &tsa_ctx()), "countersignature_absent");
        let mut view = stamped_view();
        view.time_stamps[0].header = Some(c2pa_time_stamp::HEADER_V1.to_string());
        assert_only(&check_view(&view, &tsa_ctx()), "countersignature_absent");
    }

    #[test]
    fn rule_24_each_way_a_token_is_refused() {
        type Alter = fn(&mut TimeStampView, i64);
        let cases: [(&str, Alter); 6] = [
            ("covers other bytes", |t, _| {
                t.expected_imprint = hex::encode(h("other"))
            }),
            ("the TSA signature does not check", |t, _| {
                t.signature = "timeStamp.untrusted".to_string()
            }),
            ("before 2026-01-01", |t, _| {
                t.token.as_mut().unwrap().gen_time_unix =
                    Some(c2pa_time_stamp::EARLIEST_GEN_TIME_UNIX - 1)
            }),
            ("past this checker's clock", |t, now| {
                t.token.as_mut().unwrap().gen_time_unix = Some(now + 601)
            }),
            ("does not chain to the supplied TSA anchor", |t, _| {
                t.tsa_trust = Some("timeStamp.untrusted".to_string())
            }),
            ("unreadable", |t, _| {
                t.token = None;
                t.unreadable = Some("DER: truncated".to_string());
            }),
        ];
        for (want, alter) in cases {
            let mut view = stamped_view();
            let now = now_unix();
            alter(&mut view.time_stamps[0], now);
            let report = check_view(&view, &tsa_ctx());
            assert_only(&report, "time_stamp_checked");
            assert!(
                report.rules[23].detail.contains(want),
                "{want}: {}",
                report.rules[23].detail
            );
            assert!(report.time_stamp_line().ends_with("FAILED (rule 24)"));
        }
    }

    #[test]
    fn rule_16_an_assertion_outside_the_profile() {
        let report = signed_variant(
            |_, extra| {
                extra.push((
                    "org.example.extra".to_string(),
                    serde_json::json!({ "note": "anything" }),
                ))
            },
            1,
        )
        .unwrap();
        assert_only(&report, "closed_assertion_set");
    }

    #[test]
    fn rule_17_a_wrong_ruleset_hash() {
        let report = signed_variant(
            |def, _| {
                def["assertions"][0]["data"]["actions"][0]["parameters"][RULESET_HASH_PARAM] =
                    Value::String(hex::encode(h("another ruleset")));
            },
            1,
        )
        .unwrap();
        assert_only(&report, "created_with_ruleset");
    }

    #[test]
    fn rule_18_an_action_outside_the_profile() {
        let mut view = good_view();
        actions_mut(&mut view).push(serde_json::json!({ "action": "c2pa.edited" }));
        assert_view_only(&view, "closed_actions");
    }

    #[test]
    fn rule_19_a_redaction_without_a_type() {
        let mut view = good_view();
        actions_mut(&mut view)[1]
            .as_object_mut()
            .unwrap()
            .remove("reason");
        assert_view_only(&view, "redaction_typed");
        let mut view = good_view();
        actions_mut(&mut view)[1]["reason"] = Value::String("because".into());
        assert_view_only(&view, "redaction_typed");
    }

    #[test]
    fn rule_20_a_redaction_without_an_admitted_region_map() {
        let mut view = good_view();
        actions_mut(&mut view)[1]
            .as_object_mut()
            .unwrap()
            .remove("changes");
        assert_view_only(&view, "redaction_region_map");
        let mut view = good_view();
        actions_mut(&mut view)[1]["changes"][0]["region"][0]["type"] =
            Value::String("temporal".into());
        assert_view_only(&view, "redaction_region_map");
    }

    #[test]
    fn rule_21_a_precise_time() {
        let report = signed_variant(
            |def, _| {
                def["assertions"][0]["data"]["actions"][0]["when"] =
                    Value::String("2026-12-26T13:05:07Z".into());
            },
            1,
        )
        .unwrap();
        assert_only(&report, "no_precise_time");
        let mut view = good_view();
        view.assertion_store
            .get_mut(WITNESS_ASSERTION_LABEL_V2)
            .unwrap()["ruleset_id"] = Value::String("ruleset seen 2026-12-26T13:05:07Z".into());
        assert_view_only(&view, "no_precise_time");
    }

    #[test]
    fn rule_22_a_malformed_witness_binding() {
        let mut view = good_view();
        view.assertion_store
            .get_mut(WITNESS_ASSERTION_LABEL_V2)
            .unwrap()["profile"] = Value::String("securacv-c2pa-witness-profile:v0".into());
        assert_view_only(&view, "witness_binding_v2");
        // An unknown field stops the strict parse; the rules that read the
        // binding say so too.
        let mut view = good_view();
        view.assertion_store
            .get_mut(WITNESS_ASSERTION_LABEL_V2)
            .unwrap()["face_id"] = Value::String("x".into());
        assert!(failed(&view).contains(&"witness_binding_v2".to_string()));
    }

    #[test]
    fn a_later_profile_is_named_and_not_checked() {
        let mut view = good_view();
        view.assertion_store
            .get_mut(WITNESS_ASSERTION_LABEL_V2)
            .unwrap()["profile"] = Value::String("securacv-c2pa-witness-profile:v2".into());
        let report = check_view(&view, &ctx());
        assert!(!report.conforms);
        assert!(report.rules.is_empty());
        assert_eq!(
            report.newer_profile.as_deref(),
            Some("securacv-c2pa-witness-profile:v2")
        );
        assert!(report.failures()[0].contains("newer than this build"));
        // The report names the revision of the manifest's kind, as a checked
        // one does: an export's did not move when the frame kind arrived.
        assert_eq!(
            (report.revision, report.kind),
            (EXPORT_RULES_REVISION, None)
        );
        let mut view = frame_view();
        witness_mut(&mut view)["profile"] =
            Value::String("securacv-c2pa-witness-profile:v2".into());
        let report = check_view(&view, &frame_ctx());
        assert!(!report.conforms && report.rules.is_empty());
        assert_eq!(
            (report.revision, report.kind.as_deref()),
            (PROFILE_REVISION, Some(KIND_DISCLOSED_FRAME))
        );
    }

    #[test]
    fn rule_23_an_ingredient_carrying_more_than_its_hash() {
        let mut view = good_view();
        add_assertion(
            &mut view,
            "c2pa.ingredient.v3",
            serde_json::json!({
                "relationship": "parentOf",
                "dc:title": "front door original",
                "thumbnail": { "url": "self#jumbf=c2pa.assertions/c2pa.thumbnail.ingredient" },
                "claimSignature": {
                    "url": "self#jumbf=/c2pa/urn:c2pa:sealed/c2pa.signature",
                    "hash": format!("b64'{}'", b64(&h("sealed original"))),
                }
            }),
        );
        assert_view_only(&view, "ingredient_by_hash_only");
    }

    // ── The frame kind (rules 25 to 29, and the widened ones) ─────────────

    #[test]
    fn the_committed_frame_view_checks_to_the_committed_report() {
        // In a build without `c2pa-media` too: only reading the PNG needs it.
        let report = check_view(&frame_view(), &frame_ctx());
        let committed: ProfileReport =
            serde_json::from_str(FRAME_REPORT).expect("the committed frame report");
        assert_eq!(report, committed);
        assert!(report.conforms, "{:#?}", report.failures());
        assert_eq!(report.rules.len(), RULES.len());
        assert_eq!(report.revision, PROFILE_REVISION);
        assert_eq!(report.kind.as_deref(), Some(KIND_DISCLOSED_FRAME));
    }

    #[test]
    fn rule_11_a_frames_hard_binding_holding_more_than_the_rule_reads() {
        // The fixture's own padding is eight zero bytes.
        let mut view = frame_view();
        assert_eq!(
            b64_bytes(&hard_binding_mut(&mut view)["pad"]).as_deref(),
            Some(&[0u8; 8][..])
        );
        for (key, value) in [
            ("note", Value::String("anything".into())),
            ("pad", Value::String(format!("b64'{}'", b64(b"8 bytes!")))),
            ("pad2", Value::String(format!("b64'{}'", b64(&[0, 0, 7])))),
        ] {
            let mut view = frame_view();
            hard_binding_mut(&mut view)[key] = value;
            assert_frame_only(&view, "whole_file_binding");
        }
        // The exclusion is the manifest chunk's start and length, and holds
        // nothing else.
        let mut view = frame_view();
        hard_binding_mut(&mut view)["exclusions"][0]["note"] = Value::String("anything".into());
        assert_frame_only(&view, "whole_file_binding");
    }

    #[test]
    fn rule_29_a_reference_that_is_not_the_claims_own_fails() {
        // A view carries the checker's verdict on the reference, never the
        // manifest's text: anything but "equal to the claim's own" fails.
        for hash in [
            Value::String(HASH_NOT_CLAIM_REFERENCE.to_string()),
            Value::String(format!("b64'{}'", b64(&h("another assertion")))),
            Value::String(String::new()),
            Value::Null,
            serde_json::json!(7),
        ] {
            let mut view = frame_view();
            opened_reference_mut(&mut view)["hash"] = hash;
            assert_frame_only(&view, "frame_parent_bound");
        }
        let mut view = frame_view();
        opened_reference_mut(&mut view)
            .as_object_mut()
            .unwrap()
            .remove("hash");
        assert_frame_only(&view, "frame_parent_bound");
        // A reference to another assertion, even one the claim holds.
        let mut view = frame_view();
        opened_reference_mut(&mut view)["url"] =
            Value::String("self#jumbf=c2pa.assertions/c2pa.hash.data".into());
        assert_frame_only(&view, "frame_parent_bound");
    }

    #[test]
    fn rule_29_a_reference_holding_more_than_a_url_and_a_hash() {
        for (key, value) in [
            ("alg", Value::String("sha256".into())),
            ("note", Value::String("anything".into())),
        ] {
            let mut view = frame_view();
            opened_reference_mut(&mut view)[key] = value;
            let report = check_view(&view, &frame_ctx());
            assert_only(&report, "frame_parent_bound");
            assert!(
                report.failures()[0].contains(&format!("holds {key} ")),
                "{:?}",
                report.failures()
            );
        }
    }

    /// An actions assertion whose first action references `refs`.
    fn actions_with(refs: Value) -> BTreeMap<String, Value> {
        BTreeMap::from([(
            "c2pa.actions.v2".to_string(),
            serde_json::json!({ "actions": [
                { "action": "c2pa.opened", "parameters": { "ingredients": refs } },
                { "action": "c2pa.converted" },
            ]}),
        )])
    }

    fn marked(refs: Value, claim: &[(&str, &str)]) -> Value {
        let mut store = actions_with(refs);
        let claim: BTreeMap<String, String> = claim
            .iter()
            .map(|(url, hash)| (url.to_string(), hash.to_string()))
            .collect();
        mark_claim_references(&mut store, &claim);
        store["c2pa.actions.v2"]["actions"][0]["parameters"]["ingredients"].clone()
    }

    #[test]
    fn a_reference_reads_equal_only_when_the_claim_holds_the_same_hash() {
        const URL: &str = "self#jumbf=c2pa.assertions/c2pa.ingredient.v3";
        let claim = [
            (URL, "b64'AAEC'"),
            ("self#jumbf=c2pa.assertions/x", "b64'AwQF'"),
        ];
        let verdict =
            |reference: Value| marked(serde_json::json!([reference]), &claim)[0]["hash"].clone();
        let equal = Value::String(HASH_EQUALS_CLAIM_REFERENCE.to_string());
        let not = Value::String(HASH_NOT_CLAIM_REFERENCE.to_string());

        assert_eq!(
            verdict(serde_json::json!({ "url": URL, "hash": "b64'AAEC'" })),
            equal
        );
        // Another assertion's hash, under this URL.
        assert_eq!(
            verdict(serde_json::json!({ "url": URL, "hash": "b64'AwQF'" })),
            not
        );
        // A URL the claim holds no reference for, and no URL at all.
        assert_eq!(
            verdict(
                serde_json::json!({ "url": "self#jumbf=c2pa.assertions/y", "hash": "b64'AAEC'" })
            ),
            not
        );
        assert_eq!(verdict(serde_json::json!({ "hash": "b64'AAEC'" })), not);
        // The manifest spelling the verdict itself: with a claim reference
        // for the URL, and with none (two absent hashes are not an equality).
        assert_eq!(
            verdict(serde_json::json!({ "url": URL, "hash": HASH_EQUALS_CLAIM_REFERENCE })),
            not
        );
        assert_eq!(
            verdict(serde_json::json!({ "url": "elsewhere", "hash": HASH_EQUALS_CLAIM_REFERENCE })),
            not
        );
        // A hash that is not text, with a claim reference for the URL and
        // with none.
        for hash in [
            Value::Null,
            serde_json::json!(7),
            serde_json::json!(["b64'AAEC'"]),
        ] {
            for url in [URL, "elsewhere"] {
                assert_eq!(
                    verdict(serde_json::json!({ "url": url, "hash": hash })),
                    not
                );
            }
        }
        // No hash: nothing is added, so rule 29 sees the reference as it is.
        assert_eq!(
            marked(serde_json::json!([{ "url": URL }]), &claim),
            serde_json::json!([{ "url": URL }])
        );
    }

    #[test]
    fn marking_references_adds_nothing_and_touches_only_actions() {
        let claim = BTreeMap::from([("u".to_string(), "b64'AAEC'".to_string())]);
        // Shapes with no reference to mark are left exactly as they are
        // (indexing a missing key would have inserted a null).
        for value in [
            serde_json::json!({}),
            serde_json::json!({ "actions": [] }),
            serde_json::json!({ "actions": [{ "action": "c2pa.created" }] }),
            serde_json::json!({ "actions": [{ "action": "c2pa.opened", "parameters": {} }] }),
            serde_json::json!({ "actions": [{ "parameters": { "ingredients": "u" } }] }),
            serde_json::json!({ "actions": [{ "parameters": { "ingredients": ["u", 7, null] } }] }),
            serde_json::json!({ "actions": "c2pa.opened" }),
            serde_json::json!([1, 2]),
        ] {
            let mut store = BTreeMap::from([("c2pa.actions.v2".to_string(), value.clone())]);
            mark_claim_references(&mut store, &claim);
            assert_eq!(store["c2pa.actions.v2"], value);
        }
        // An assertion that is not an actions assertion keeps its hashes.
        let other = serde_json::json!({ "actions": [{ "parameters": {
            "ingredients": [{ "url": "u", "hash": "b64'AAEC'" }]
        }}]});
        let mut store = BTreeMap::from([
            ("org.securacv.witness_v2".to_string(), other.clone()),
            ("c2pa.actions.v2__1".to_string(), other.clone()),
        ]);
        mark_claim_references(&mut store, &claim);
        assert_eq!(store["org.securacv.witness_v2"], other);
        // A second actions assertion is marked like the first (rule 18
        // refuses it; the view is still the checker's reading of it).
        assert_eq!(
            store["c2pa.actions.v2__1"]["actions"][0]["parameters"]["ingredients"][0]["hash"],
            HASH_EQUALS_CLAIM_REFERENCE
        );
    }

    #[test]
    fn the_hard_bindings_extras_are_named() {
        let extras = |v: Value| hard_binding_extras(&v);
        let none: Vec<String> = Vec::new();
        assert_eq!(
            extras(serde_json::json!({
                "alg": "sha256", "name": "n", "hash": "b64'AAEC'", "pad": "b64''",
                "exclusions": [{ "start": 33, "length": 4787 }],
            })),
            none
        );
        assert_eq!(
            extras(serde_json::json!({ "pad": "b64'AAAA'", "pad2": "b64'AAAAAA=='" })),
            none
        );
        assert_eq!(
            extras(serde_json::json!({ "pad": "b64'AAEA'" })),
            ["pad is not zero bytes"]
        );
        assert_eq!(
            extras(serde_json::json!({ "pad2": "AAAA" })),
            ["pad2 is not zero bytes"]
        );
        assert_eq!(
            extras(serde_json::json!({ "pad": "b64'not base64'" })),
            ["pad is not zero bytes"]
        );
        assert_eq!(
            extras(serde_json::json!({ "url": "x" })),
            ["hard binding key url"]
        );
        assert_eq!(
            extras(serde_json::json!({ "exclusions": [{ "start": 0, "length": 1, "x": 0 }] })),
            ["an exclusion holds more than start and length"]
        );
        assert_eq!(
            extras(serde_json::json!({ "exclusions": [7] })),
            ["an exclusion holds more than start and length"]
        );
        // Not an object: nothing to name (rule 11's own checks fail it).
        assert_eq!(extras(serde_json::json!("x")), none);
    }
}
