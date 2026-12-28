//! The RFC 3161 time stamp of a C2PA witness manifest (feature `c2pa-export`).
//!
//! Profile v1, revision 1 (`spec/c2pa_witness_profile_v1.md` §12): a profile
//! manifest may carry **at most one** RFC 3161 time-stamp token, and only in
//! one of two places:
//!
//! - **On the claim signature** (written at export, online): the token sits
//!   in the COSE unprotected header `sigTst2` of the claim signature, the
//!   C2PA v2 countersignature form. Its message imprint is SHA-256 of the
//!   COSE `CounterSignature` structure over the claim signature's bytes, so
//!   it time-stamps the signature, and through it the claim. The unprotected
//!   header is not covered by the claim signature: the token is evidence
//!   beside the signed content, never part of it.
//! - **Detached** (obtained later, offline): a token over SHA-256 of the
//!   exact sidecar file bytes, kept beside it (`<bundle>.c2pa.tsr`). Any
//!   RFC 3161 tool can request it (`log_anchor query --file`, `openssl ts
//!   -query -data`); it changes no byte of the sidecar.
//!
//! This module finds a token, and checks it in two independent halves:
//!
//! - the kernel's own DER reader (`crate::tsa`) reads the token's imprint,
//!   `genTime`, serial, policy and TSA signer, and compares the imprint to
//!   what the token must cover;
//! - the `c2pa` crate's RFC 3161 verifier checks the CMS signature over the
//!   token, and, given a TSA anchor (PEM), that the TSA's certificate chains
//!   to it under the timestamping profile. That check is RSA or ECDSA over
//!   X.509, as the TSA chose: it is "checked against the pinned TSA
//!   certificate", never "verified" (which this project reserves for an
//!   Ed25519 signature under a pinned key).
//!
//! The facts land in a [`TimeStampView`]: deterministic for a given token
//! and anchor, so a fixture can pin it, and pure input to the profile's
//! rules 15 and 24 (`crate::c2pa_profile`).

use crate::c2pa_export::pem_to_der;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Bytes the writer reserves in the claim-signature box for a token: the
/// figure the `c2pa` crate itself reserves when it is given a TSA.
pub const TIME_STAMP_RESERVE: usize = 10_000;

/// The earliest `genTime` the profile admits: 2026-01-01T00:00:00Z, the fixed
/// `notBefore` of every device credential (`credentials_from_seed`). No
/// profile manifest can have been signed earlier.
pub const EARLIEST_GEN_TIME_UNIX: i64 = 1_767_225_600;

/// How far past the checker's own clock a `genTime` may lie: one kernel
/// bucket (600 s), the structural clock-offset threshold `log_anchor
/// verify` applies without a policy.
pub const MAX_FUTURE_SKEW_S: i64 = 600;

/// Where a token was found.
pub const PLACEMENT_CLAIM_SIGNATURE: &str = "claim_signature";
/// A token handed to the checker beside the sidecar.
pub const PLACEMENT_DETACHED: &str = "detached";

/// The COSE unprotected-header label of a C2PA v2 claim's time stamp.
pub const HEADER_V2: &str = "sigTst2";
/// The label of the v1 (claim-payload) form, never admitted by the profile.
pub const HEADER_V1: &str = "sigTst";

/// The trust-list URI the TSA anchor is registered under in the `c2pa`
/// crate's trust policy (a name, not a location: nothing is fetched).
const TSA_ANCHOR_URI: &str = "urn:securacv:c2pa:tsa-anchor";

/// One time-stamp token as the profile reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeStampView {
    /// [`PLACEMENT_CLAIM_SIGNATURE`] or [`PLACEMENT_DETACHED`].
    pub placement: String,
    /// The COSE header the token was found under (`sigTst2`, or `sigTst`,
    /// which the profile refuses); `None` for a detached token.
    pub header: Option<String>,
    /// Hex SHA-256 the token must cover: of the COSE countersignature
    /// structure over the claim signature (on the claim signature), or of
    /// the sidecar file bytes (detached).
    pub expected_imprint: String,
    /// What the kernel's DER reader found; `None` when it could not read the
    /// token at all (`unreadable` says why).
    pub token: Option<TokenFacts>,
    /// Why the kernel's reader refused the token, when it did.
    pub unreadable: Option<String>,
    /// The `c2pa` crate's RFC 3161 verifier on the CMS signature, the
    /// imprint and the TSA certificate's validity at `genTime`, with no
    /// trust judged: `validated`, or the validation codes it logged.
    pub signature: String,
    /// With a TSA anchor supplied: `trusted` when the TSA certificate chains
    /// to it under the timestamping profile, else the codes the verifier
    /// logged. `None` when no TSA anchor was supplied.
    pub tsa_trust: Option<String>,
}

/// The token's fields, from the kernel's DER reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenFacts {
    /// `TSTInfo.genTime` as the TSA wrote it (`YYYYMMDDHHMMSS[.f]Z`).
    pub gen_time: String,
    /// `genTime` as Unix seconds, when it parses.
    pub gen_time_unix: Option<i64>,
    /// Hex SHA-256 imprint the TSA signed.
    pub imprint: String,
    /// Token serial, hex.
    pub serial_hex: String,
    /// TSA policy OID, dotted.
    pub policy_oid: String,
    /// Hex SHA-256 of the TSA signing certificate embedded in the token,
    /// when one matches the signer.
    pub tsa_signer_sha256: Option<String>,
    /// The TSA signing certificate's common name (display only).
    pub tsa_common_name: Option<String>,
}

impl TimeStampView {
    /// Whether the token's imprint is the one it must carry.
    pub fn covers(&self) -> bool {
        self.token
            .as_ref()
            .is_some_and(|t| t.imprint == self.expected_imprint)
    }
}

// ── JUMBF (ISO/IEC 19566-5): just enough to reach the claim signature ─────

/// One JUMBF box: its type and its payload.
type JumbfBox<'a> = ([u8; 4], &'a [u8]);

/// `(type, payload)` for each box in `data`.
fn boxes(data: &[u8]) -> Result<Vec<JumbfBox<'_>>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if data.len() - pos < 8 {
            bail!("JUMBF: truncated box header");
        }
        let lbox = u32::from_be_bytes(data[pos..pos + 4].try_into()?) as u64;
        let tbox: [u8; 4] = data[pos + 4..pos + 8].try_into()?;
        let (len, head) = match lbox {
            0 => ((data.len() - pos) as u64, 8usize),
            1 => {
                if data.len() - pos < 16 {
                    bail!("JUMBF: truncated large box header");
                }
                (u64::from_be_bytes(data[pos + 8..pos + 16].try_into()?), 16)
            }
            n => (n, 8),
        };
        let len = usize::try_from(len).map_err(|_| anyhow!("JUMBF: box too large"))?;
        if len < head || len > data.len() - pos {
            bail!("JUMBF: malformed box length");
        }
        out.push((tbox, &data[pos + head..pos + len]));
        pos += len;
    }
    Ok(out)
}

/// A `jumb` superbox: its label and its child boxes.
fn superbox(payload: &[u8]) -> Result<(String, Vec<JumbfBox<'_>>)> {
    let children = boxes(payload)?;
    let Some((kind, desc)) = children.first() else {
        bail!("JUMBF: empty superbox");
    };
    if kind != b"jumd" || desc.len() < 17 {
        bail!("JUMBF: superbox without a description box");
    }
    let toggles = desc[16];
    let label = if toggles & 0x02 != 0 {
        let rest = &desc[17..];
        let nul = rest
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| anyhow!("JUMBF: unterminated label"))?;
        String::from_utf8(rest[..nul].to_vec()).map_err(|_| anyhow!("JUMBF: label not UTF-8"))?
    } else {
        String::new()
    };
    Ok((label, children[1..].to_vec()))
}

/// The COSE bytes of the active (last) manifest's claim signature.
pub fn claim_signature_cose(manifest_bytes: &[u8]) -> Result<Vec<u8>> {
    let top = boxes(manifest_bytes)?;
    let [(kind, store)] = top.as_slice() else {
        bail!("JUMBF: the store is not one superbox");
    };
    if kind != b"jumb" {
        bail!("JUMBF: the store is not a superbox");
    }
    let (_, manifests) = superbox(store)?;
    let last = manifests
        .iter()
        .rev()
        .find(|(k, _)| k == b"jumb")
        .ok_or_else(|| anyhow!("JUMBF: the store holds no manifest"))?;
    let (_, parts) = superbox(last.1)?;
    for (k, payload) in parts {
        if &k != b"jumb" {
            continue;
        }
        let (label, inner) = superbox(payload)?;
        if label == "c2pa.signature" {
            return inner
                .iter()
                .find(|(k, _)| k == b"cbor")
                .map(|(_, p)| p.to_vec())
                .ok_or_else(|| anyhow!("JUMBF: the claim signature box holds no CBOR"));
        }
    }
    bail!("JUMBF: the manifest has no claim signature box")
}

// ── CBOR (RFC 8949): the subset a COSE_Sign1 header uses ───────────────────

#[derive(Debug)]
enum Cbor<'a> {
    Uint,
    Nint,
    Bytes(&'a [u8]),
    Text(&'a str),
    Array(Vec<Cbor<'a>>),
    Map(Vec<(Cbor<'a>, Cbor<'a>)>),
    Tag(u64, Box<Cbor<'a>>),
    Simple,
}

/// The deepest nesting the reader follows (a COSE header is shallow).
const MAX_DEPTH: usize = 16;

fn cbor_arg(data: &[u8], pos: &mut usize, info: u8) -> Result<u64> {
    let width = match info {
        0..=23 => return Ok(u64::from(info)),
        24 => 1,
        25 => 2,
        26 => 4,
        27 => 8,
        _ => bail!("CBOR: indefinite or reserved length"),
    };
    let bytes = data
        .get(*pos..*pos + width)
        .ok_or_else(|| anyhow!("CBOR: truncated argument"))?;
    *pos += width;
    Ok(bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b)))
}

fn cbor_item<'a>(data: &'a [u8], pos: &mut usize, depth: usize) -> Result<Cbor<'a>> {
    if depth > MAX_DEPTH {
        bail!("CBOR: nested too deeply");
    }
    let ib = *data.get(*pos).ok_or_else(|| anyhow!("CBOR: truncated"))?;
    *pos += 1;
    let (major, info) = (ib >> 5, ib & 0x1f);
    if major == 7 {
        let skip = match info {
            0..=23 => 0,
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => bail!("CBOR: unsupported simple value"),
        };
        if data.len() < *pos + skip {
            bail!("CBOR: truncated simple value");
        }
        *pos += skip;
        return Ok(Cbor::Simple);
    }
    let n = cbor_arg(data, pos, info)?;
    let take = |pos: &mut usize| -> Result<&'a [u8]> {
        let n = usize::try_from(n).map_err(|_| anyhow!("CBOR: length too large"))?;
        let end = pos
            .checked_add(n)
            .filter(|e| *e <= data.len())
            .ok_or_else(|| anyhow!("CBOR: truncated string"))?;
        let s = &data[*pos..end];
        *pos = end;
        Ok(s)
    };
    Ok(match major {
        0 => Cbor::Uint,
        1 => Cbor::Nint,
        2 => Cbor::Bytes(take(pos)?),
        3 => Cbor::Text(
            std::str::from_utf8(take(pos)?).map_err(|_| anyhow!("CBOR: text not UTF-8"))?,
        ),
        4 => {
            let mut out = Vec::new();
            for _ in 0..n {
                out.push(cbor_item(data, pos, depth + 1)?);
            }
            Cbor::Array(out)
        }
        5 => {
            let mut out = Vec::new();
            for _ in 0..n {
                let k = cbor_item(data, pos, depth + 1)?;
                let v = cbor_item(data, pos, depth + 1)?;
                out.push((k, v));
            }
            Cbor::Map(out)
        }
        6 => Cbor::Tag(n, Box::new(cbor_item(data, pos, depth + 1)?)),
        _ => bail!("CBOR: unknown major type"),
    })
}

fn cbor_head(major: u8, n: usize, out: &mut Vec<u8>) {
    let m = major << 5;
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => out.extend_from_slice(&[m | 24, n as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        _ => {
            out.push(m | 26);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
}

fn cbor_bstr(bytes: &[u8], out: &mut Vec<u8>) {
    cbor_head(2, bytes.len(), out);
    out.extend_from_slice(bytes);
}

/// The COSE `CounterSignature` structure a C2PA v2 time stamp covers
/// (RFC 9338, as the `c2pa` crate builds it): `["CounterSignature",
/// body_protected, external_aad = h'', payload = bstr(signature)]`, the
/// payload being the CBOR encoding of the claim signature's bytes.
pub fn countersign_data(protected: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(signature.len() + 5);
    cbor_bstr(signature, &mut payload);
    let mut out = Vec::with_capacity(payload.len() + protected.len() + 32);
    cbor_head(4, 4, &mut out);
    cbor_head(3, "CounterSignature".len(), &mut out);
    out.extend_from_slice(b"CounterSignature");
    cbor_bstr(protected, &mut out);
    cbor_bstr(&[], &mut out);
    cbor_bstr(&payload, &mut out);
    out
}

/// The time-stamp tokens a claim signature carries: the header they were
/// found under, every token in its `tstTokens`, and the countersignature
/// data they must cover. `None` when the unprotected header carries no
/// time stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedTokens {
    /// `sigTst2` or `sigTst`.
    pub header: String,
    /// The DER tokens, in order.
    pub tokens: Vec<Vec<u8>>,
    /// [`countersign_data`] for this signature.
    pub countersign_data: Vec<u8>,
}

/// Read the claim signature's COSE_Sign1 and return its time-stamp tokens.
pub fn embedded_tokens(manifest_bytes: &[u8]) -> Result<Vec<EmbeddedTokens>> {
    let cose = claim_signature_cose(manifest_bytes)?;
    let mut pos = 0;
    let item = cbor_item(&cose, &mut pos, 0)?;
    let sign1 = match item {
        Cbor::Tag(18, inner) => *inner,
        other => other,
    };
    let Cbor::Array(parts) = sign1 else {
        bail!("COSE: the claim signature is not a COSE_Sign1 array");
    };
    let [Cbor::Bytes(protected), Cbor::Map(unprotected), _payload, Cbor::Bytes(signature)] =
        parts.as_slice()
    else {
        bail!("COSE: the claim signature is not a four-part COSE_Sign1");
    };
    let mut out = Vec::new();
    for (k, v) in unprotected {
        let Cbor::Text(label) = k else { continue };
        if *label != HEADER_V2 && *label != HEADER_V1 {
            continue;
        }
        let mut tokens = Vec::new();
        if let Cbor::Map(container) = v {
            for (ck, cv) in container {
                if !matches!(ck, Cbor::Text("tstTokens")) {
                    continue;
                }
                let Cbor::Array(list) = cv else {
                    bail!("COSE: {label}.tstTokens is not an array");
                };
                for t in list {
                    let Cbor::Map(entry) = t else {
                        bail!("COSE: a {label} token entry is not a map");
                    };
                    for (ek, ev) in entry {
                        if let (Cbor::Text("val"), Cbor::Bytes(b)) = (ek, ev) {
                            tokens.push(b.to_vec());
                        }
                    }
                }
            }
        } else {
            bail!("COSE: {label} is not a map");
        }
        out.push(EmbeddedTokens {
            header: (*label).to_string(),
            tokens,
            countersign_data: countersign_data(protected, signature),
        });
    }
    Ok(out)
}

// ── Checking one token ─────────────────────────────────────────────────────

/// The token DER inside a detached file: a `TimeStampResp` (as a TSA
/// returns it, `.tsr`) or a bare `TimeStampToken`.
pub fn detached_token_der(file_bytes: &[u8]) -> Result<Vec<u8>> {
    match crate::tsa::parse_response(file_bytes) {
        Ok(t) => Ok(t.token_der),
        Err(resp_err) => crate::tsa::parse_token(file_bytes)
            .map(|t| t.token_der)
            .map_err(|tok_err| {
                anyhow!("neither a TimeStampResp ({resp_err}) nor a TimeStampToken ({tok_err})")
            }),
    }
}

/// The codes the `c2pa` verifier logged that matter here, in a fixed order.
fn verifier_codes(log: &c2pa::status_tracker::StatusTracker) -> String {
    use c2pa::validation_status as vs;
    let codes: Vec<&str> = [
        vs::TIMESTAMP_MALFORMED,
        vs::TIMESTAMP_MISMATCH,
        vs::TIMESTAMP_OUTSIDE_VALIDITY,
        vs::TIMESTAMP_UNTRUSTED,
    ]
    .into_iter()
    .filter(|c| log.has_status(c))
    .collect();
    if codes.is_empty() {
        "refused".to_string()
    } else {
        codes.join(", ")
    }
}

/// Check one token against the bytes it must cover, and with `tsa_anchor_pem`
/// whether its TSA chains to that anchor. `placement` and `header` say where
/// it was found.
pub fn view_token(
    token_der: &[u8],
    covered: &[u8],
    placement: &str,
    header: Option<&str>,
    tsa_anchor_pem: Option<&str>,
) -> TimeStampView {
    let expected_imprint = hex::encode(Sha256::digest(covered));
    let (token, unreadable) = match crate::tsa::parse_token(token_der) {
        Ok(t) => {
            let signer = crate::tsa::parse_token_signer(token_der).ok();
            (
                Some(TokenFacts {
                    gen_time_unix: crate::tsa::gen_time_unix(&t.gen_time),
                    gen_time: t.gen_time,
                    imprint: hex::encode(&t.imprint),
                    serial_hex: t.serial_hex,
                    policy_oid: t.policy_oid,
                    tsa_signer_sha256: signer
                        .as_ref()
                        .and_then(|s| s.signer_fingerprint)
                        .map(hex::encode),
                    tsa_common_name: signer.and_then(|s| s.signer_common_name),
                }),
                None,
            )
        }
        Err(e) => (None, Some(e.to_string())),
    };

    #[allow(deprecated)] // the 0.92 API; its replacement is not on a stable release yet
    let verify = |ctp: &c2pa::crypto::cose::CertificateTrustPolicy, trust: bool| {
        let mut log = c2pa::status_tracker::StatusTracker::default();
        let ok =
            c2pa::crypto::time_stamp::verify_time_stamp(token_der, covered, ctp, &mut log, trust)
                .is_ok();
        (ok, log)
    };
    let (ok, log) = verify(&c2pa::crypto::cose::CertificateTrustPolicy::new(), false);
    let signature = if ok {
        "validated".to_string()
    } else {
        verifier_codes(&log)
    };
    let tsa_trust = tsa_anchor_pem.map(|pem| {
        let mut ctp = c2pa::crypto::cose::CertificateTrustPolicy::new();
        if ctp
            .add_trust_anchors(
                pem.as_bytes(),
                TSA_ANCHOR_URI,
                c2pa::crypto::cose::TrustAnchorType::TSA,
                None,
            )
            .is_err()
        {
            return "the TSA anchor is not PEM".to_string();
        }
        let (ok, log) = verify(&ctp, true);
        if ok {
            "trusted".to_string()
        } else {
            verifier_codes(&log)
        }
    });
    TimeStampView {
        placement: placement.to_string(),
        header: header.map(str::to_string),
        expected_imprint,
        token,
        unreadable,
        signature,
        tsa_trust,
    }
}

/// Every token a manifest carries on its claim signature, plus a detached
/// token when one is supplied, as the profile reads them.
pub fn view_time_stamps(
    manifest_bytes: &[u8],
    detached: Option<&[u8]>,
    tsa_anchor_pem: Option<&str>,
) -> Result<Vec<TimeStampView>> {
    let mut out = Vec::new();
    for e in embedded_tokens(manifest_bytes)? {
        if e.tokens.is_empty() {
            // A header with no token in it: reported, so rule 15 sees it.
            out.push(TimeStampView {
                placement: PLACEMENT_CLAIM_SIGNATURE.to_string(),
                header: Some(e.header.clone()),
                expected_imprint: hex::encode(Sha256::digest(&e.countersign_data)),
                token: None,
                unreadable: Some("the header carries no token".to_string()),
                signature: "refused".to_string(),
                tsa_trust: tsa_anchor_pem.map(|_| "refused".to_string()),
            });
        }
        for t in &e.tokens {
            out.push(view_token(
                t,
                &e.countersign_data,
                PLACEMENT_CLAIM_SIGNATURE,
                Some(&e.header),
                tsa_anchor_pem,
            ));
        }
    }
    if let Some(file) = detached {
        let der = detached_token_der(file)?;
        out.push(view_token(
            &der,
            manifest_bytes,
            PLACEMENT_DETACHED,
            None,
            tsa_anchor_pem,
        ));
    }
    Ok(out)
}

/// The SHA-256 a detached token over `manifest_bytes` must carry, and the
/// RFC 3161 request for it (no nonce, certificate requested), byte for byte
/// what `openssl ts -query -data <sidecar> -sha256 -cert` and `log_anchor
/// query --file <sidecar>` write.
pub fn detached_request(manifest_bytes: &[u8]) -> ([u8; 32], Vec<u8>) {
    let digest: [u8; 32] = Sha256::digest(manifest_bytes).into();
    (digest, crate::tsa::build_request(&digest, None, true))
}

/// Check a TSA reply the writer received for `digest` before it is let into
/// a manifest: granted, the imprint is `digest`, the nonce (when one was
/// sent) is echoed, and, when `cert_sha256_pins` is not empty, the TSA
/// signing certificate is one of them (the anchor policy's contradiction
/// check, `crate::anchor_policy::TsaEntry`).
pub fn check_reply(
    reply_der: &[u8],
    digest: &[u8; 32],
    nonce: Option<&[u8]>,
    cert_sha256_pins: &[String],
) -> Result<()> {
    let token = crate::tsa::parse_response(reply_der)?;
    crate::tsa::verify_match(&token, digest, nonce)?;
    if !cert_sha256_pins.is_empty() {
        let signer = crate::tsa::parse_token_signer(&token.token_der)?;
        let fp = signer
            .signer_fingerprint
            .map(hex::encode)
            .ok_or_else(|| anyhow!("the token embeds no TSA signing certificate to pin"))?;
        if !cert_sha256_pins.iter().any(|p| p.eq_ignore_ascii_case(&fp)) {
            bail!("the TSA signing certificate sha256:{fp} is not one of the entry's cert_sha256 pins");
        }
    }
    Ok(())
}

/// The SHA-256 of the first certificate in a PEM bundle (for display).
pub fn pem_sha256(pem: &str) -> Result<String> {
    let first = pem
        .split_inclusive("-----END CERTIFICATE-----")
        .next()
        .ok_or_else(|| anyhow!("empty PEM"))?;
    Ok(hex::encode(Sha256::digest(pem_to_der(first)?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countersign_structure_is_the_rfc9338_shape() {
        let protected = [0xa1u8, 0x01, 0x27];
        let sig: Vec<u8> = Sha256::digest(b"a signature stand-in").to_vec();
        let d = countersign_data(&protected, &sig);
        // array(4), "CounterSignature", bstr(protected), h'', bstr(bstr(sig))
        assert_eq!(d[0], 0x84);
        assert_eq!(&d[1..18], b"\x70CounterSignature");
        assert_eq!(&d[18..22], &[0x43, 0xa1, 0x01, 0x27]);
        assert_eq!(d[22], 0x40);
        assert_eq!(&d[23..25], &[0x58, 34]);
        assert_eq!(&d[25..27], &[0x58, 32]);
        assert_eq!(&d[27..], &sig[..]);
    }

    #[test]
    fn the_cbor_reader_refuses_what_it_cannot_bound() {
        // An indefinite-length array, a truncated string, a deep nest.
        for bad in [vec![0x9fu8, 0xff], vec![0x45, 0x01], vec![0x81; 64]] {
            let mut pos = 0;
            assert!(cbor_item(&bad, &mut pos, 0).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_detached_file_that_is_no_token_is_refused() {
        let err = detached_token_der(b"not DER at all")
            .unwrap_err()
            .to_string();
        assert!(err.contains("neither a TimeStampResp"), "{err}");
    }
}
