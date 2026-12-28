//! C2PA manifests embedded in disclosed frames (feature `c2pa-media`).
//!
//! Design record: `docs/design/c2pa_export.md` §2.9. Normative text:
//! `spec/c2pa_witness_profile_v1.md` §13 (profile v1 revision 2, the frame
//! kind; rules 25 to 29).
//!
//! A *disclosed frame* is a raw frame the vault released under a quorum:
//! `break_glass unseal` redeemed a trustee-approved token, the vault decrypted
//! the envelope, and the device recorded a signed `Unsealed` row before the
//! cleartext was written. This module renders that cleartext (tightly packed
//! RGB24, the form every ingest backend hands the kernel) to a PNG and embeds
//! a profile-v1 frame manifest in it (`caBX`), signed by the same
//! device-derived credential chain as the export sidecars.
//!
//! What it never does:
//!
//! - **It is not a path to raw bytes.** It takes the bytes an authorized
//!   unseal already wrote to its output (`break_glass unseal --c2pa-png`
//!   reads the file it just released and holds it to the SHA-256 the release
//!   recorded). It adds no getter, `Clone`, `AsRef` or other route to
//!   `RawFrame` data; the only way to raw bytes stays
//!   `RawFrame::export_for_vault` behind a `BreakGlassToken` (Invariants I
//!   and V).
//! - **It computes nothing about the content.** The pixels are encoded
//!   losslessly and hashed (SHA-256, for the binding); nothing is detected,
//!   classified or recognized (Invariant II).
//! - **It writes no metadata.** The PNG holds `IHDR`, the manifest chunk,
//!   `IDAT` and `IEND`: no text, time, EXIF, color-profile or
//!   physical-size chunk, and the manifest holds no metadata assertion and
//!   no time (rules 12, 21, 26).
//!
//! The manifest: the witness binding (`org.securacv.witness_v2`) names the
//! `Unsealed` row as its receipt and the row's salted plaintext commitment
//! as its artifact hash; `org.securacv.disclosed_frame_v1` declares the
//! format, size and the SHA-256 of the pixels; one manifest-less `parentOf`
//! ingredient names the sealed original by an instance id derived from the
//! `Unsealed` row's entry hash; the actions are `c2pa.opened` (on that
//! ingredient, carrying the `ruleset_hash`) then `c2pa.converted` (the vault
//! form re-encoded as PNG). The hard binding is the crate's `c2pa.hash.data`
//! over every byte of the PNG but the manifest chunk.

pub use crate::c2pa_export::{
    derive_frame_instance_uuid, derive_parent_instance_id, DisclosedFrame, FRAME_ASSERTION_LABEL,
    FRAME_FORMAT_PNG as FRAME_FORMAT, FRAME_HARD_BINDING_NAME, FRAME_TITLE, PIXEL_FORMAT_RGB24,
};
use crate::c2pa_export::{
    pem_to_der, AuthMode, C2paCredentials, ClaimTimeStamp, StampingSigner, TimeStampRequester,
    WitnessBindingV2, CLAIM_GENERATOR_NAME, PROFILE_ID, RULESET_HASH_PARAM,
    WITNESS_ASSERTION_LABEL_V2,
};
use crate::png_chunks;
use anyhow::{anyhow, Result};
use c2pa::{create_signer, Builder, Context, SigningAlg};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use zeroize::Zeroizing;

/// The largest frame side the renderer and the checker accept.
pub const MAX_FRAME_SIDE: u32 = 16_384;
/// The most pixel bytes the checker decodes (a 16384 x 5461 RGB24 frame);
/// a PNG that would decode to more is refused before any allocation.
pub const MAX_FRAME_PIXEL_BYTES: usize = 256 << 20;
/// The builder's local id for the parent ingredient. It links the
/// `c2pa.opened` action to the ingredient while the manifest is built and is
/// not written into the manifest.
const PARENT_INGREDIENT_ID: &str = "sealed-original";

/// What a frame manifest binds to, from the unseal that released the frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameInputs {
    /// Entry hash of the device-signed `Unsealed` row recording the release.
    pub unsealed_entry_hash: [u8; 32],
    /// That row's salted plaintext commitment (the salt is in the handoff
    /// sidecar of the `.raw` file).
    pub plaintext_commitment: [u8; 32],
    /// The ruleset identifier the unseal ran under.
    pub ruleset_id: String,
    /// Its `ruleset_hash` (the token's).
    pub ruleset_hash: [u8; 32],
    /// The kernel version.
    pub kernel_version: String,
}

/// The byte length of an RGB24 frame of this size, refusing a zero side, a
/// side over [`MAX_FRAME_SIDE`] or more than [`MAX_FRAME_PIXEL_BYTES`].
pub fn rgb24_len(width: u32, height: u32) -> Result<usize> {
    if width == 0 || height == 0 || width > MAX_FRAME_SIDE || height > MAX_FRAME_SIDE {
        return Err(anyhow!(
            "frame size {width}x{height}: each side must be 1 to {MAX_FRAME_SIDE} pixels"
        ));
    }
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .filter(|n| *n <= MAX_FRAME_PIXEL_BYTES)
        .ok_or_else(|| {
            anyhow!("frame size {width}x{height} exceeds {MAX_FRAME_PIXEL_BYTES} pixel bytes")
        })?;
    Ok(len)
}

/// Encode RGB24 pixels as an 8-bit RGB PNG with the image chunks only.
pub fn encode_png_rgb24(pixels: &[u8], width: u32, height: u32) -> Result<Zeroizing<Vec<u8>>> {
    let want = rgb24_len(width, height)?;
    if pixels.len() != want {
        return Err(anyhow!(
            "the frame holds {} bytes, not the {want} of a {width}x{height} RGB24 frame",
            pixels.len()
        ));
    }
    let mut out = Zeroizing::new(Vec::new());
    {
        let mut enc = png::Encoder::new(&mut *out, width, height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| anyhow!("PNG header: {e}"))?;
        writer
            .write_image_data(pixels)
            .map_err(|e| anyhow!("PNG image data: {e}"))?;
        writer.finish().map_err(|e| anyhow!("PNG end: {e}"))?;
    }
    // The encoder writes no ancillary chunk unless told to; keep only the
    // image chunks anyway, so no future default can add one unseen.
    let clean = png_chunks::image_chunks_only(&out).map_err(|e| anyhow!("PNG chunks: {e}"))?;
    Ok(Zeroizing::new(clean))
}

/// Decode a PNG to RGB24 pixels, refusing anything but 8-bit RGB with no
/// interlace, and any size over [`MAX_FRAME_SIDE`] or
/// [`MAX_FRAME_PIXEL_BYTES`], before allocating the frame.
pub fn decode_png_rgb24(png_bytes: &[u8]) -> Result<(u32, u32, Zeroizing<Vec<u8>>)> {
    let decoder = png::Decoder::new_with_limits(
        Cursor::new(png_bytes),
        png::Limits {
            bytes: MAX_FRAME_PIXEL_BYTES + (1 << 20),
        },
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| anyhow!("PNG does not decode: {e}"))?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    if info.color_type != png::ColorType::Rgb
        || info.bit_depth != png::BitDepth::Eight
        || info.interlaced
    {
        return Err(anyhow!(
            "PNG is {:?} {:?}{}, not 8-bit RGB",
            info.color_type,
            info.bit_depth,
            if info.interlaced { " interlaced" } else { "" }
        ));
    }
    let len = rgb24_len(width, height)?;
    if reader.output_buffer_size() != Some(len) {
        return Err(anyhow!("PNG output size is not {len} bytes"));
    }
    let mut pixels = Zeroizing::new(vec![0u8; len]);
    reader
        .next_frame(&mut pixels)
        .map_err(|e| anyhow!("PNG does not decode: {e}"))?;
    reader
        .finish()
        .map_err(|e| anyhow!("PNG does not end cleanly: {e}"))?;
    Ok((width, height, pixels))
}

/// Render a disclosed frame: RGB24 `pixels` of `width` x `height` to a PNG
/// carrying a profile-v1 frame manifest. The result is checked against
/// every rule of the frame kind (`crate::c2pa_profile::check_png`, anchored
/// on the credentials' own CA and held to their own device key); a PNG that
/// fails any rule is an error, never returned.
pub fn render_disclosed_frame(
    pixels: &[u8],
    width: u32,
    height: u32,
    credentials: &C2paCredentials,
    inputs: &FrameInputs,
) -> Result<Vec<u8>> {
    render(pixels, width, height, credentials, inputs, None)
}

/// [`render_disclosed_frame`], with the claim signature carrying an RFC 3161
/// time stamp (rule 24), checked against `time_stamp.tsa_anchor_pem` before
/// the PNG is returned.
pub fn render_disclosed_frame_time_stamped(
    pixels: &[u8],
    width: u32,
    height: u32,
    credentials: &C2paCredentials,
    inputs: &FrameInputs,
    time_stamp: &ClaimTimeStamp,
) -> Result<Vec<u8>> {
    render(pixels, width, height, credentials, inputs, Some(time_stamp))
}

fn render(
    pixels: &[u8],
    width: u32,
    height: u32,
    credentials: &C2paCredentials,
    inputs: &FrameInputs,
    time_stamp: Option<&ClaimTimeStamp>,
) -> Result<Vec<u8>> {
    let png_bytes = encode_png_rgb24(pixels, width, height)?;
    let frame_sha256: [u8; 32] = Sha256::digest(pixels).into();
    let (definition, extra) = frame_definition(width, height, &frame_sha256, credentials, inputs)?;
    let signed = sign_frame(
        &png_bytes,
        credentials,
        definition,
        &extra,
        time_stamp.map(|t| t.request.clone()),
    )?;
    let report = crate::c2pa_profile::check_png(
        &signed,
        &crate::c2pa_profile::CheckInputs {
            anchor_pem: Some(&credentials.ca_cert_pem),
            device_key: Some(&credentials.device_public_key),
            tsa_anchor_pem: time_stamp.map(|t| t.tsa_anchor_pem.as_str()),
            detached_time_stamp: None,
        },
    )?;
    if !report.conforms {
        return Err(anyhow!(
            "refusing to write a frame outside the witness-manifest profile v1: {}",
            report.failures().join("; ")
        ));
    }
    if time_stamp.is_some()
        && report.time_stamp_verdict() != Some(crate::c2pa_profile::Verdict::Pass)
    {
        return Err(anyhow!(
            "the time-stamped frame carries no token checked against the TSA anchor"
        ));
    }
    Ok(signed)
}

/// The frame manifest definition and its two custom assertions, before
/// signing: what [`render_disclosed_frame`] signs. Shared with the tests,
/// which alter one part to build a frame outside the profile.
pub(crate) fn frame_definition(
    width: u32,
    height: u32,
    frame_sha256: &[u8; 32],
    credentials: &C2paCredentials,
    inputs: &FrameInputs,
) -> Result<(serde_json::Value, Vec<(String, serde_json::Value)>)> {
    let uuid = derive_frame_instance_uuid(&inputs.unsealed_entry_hash, frame_sha256);
    let binding = WitnessBindingV2 {
        receipt_entry_hash: hex::encode(inputs.unsealed_entry_hash),
        artifact_hash: hex::encode(inputs.plaintext_commitment),
        device_public_key: hex::encode(credentials.device_public_key),
        auth_mode: AuthMode::BreakGlass.as_str().to_string(),
        ruleset_id: inputs.ruleset_id.clone(),
        kernel_version: inputs.kernel_version.clone(),
        profile: PROFILE_ID.to_string(),
        binding_version: 2,
        ruleset_hash: hex::encode(inputs.ruleset_hash),
        instance_id: uuid.clone(),
        device_ca_sha256: hex::encode(Sha256::digest(pem_to_der(&credentials.ca_cert_pem)?)),
        device_ca_binding: hex::encode(credentials.device_ca_binding),
    };
    let frame = DisclosedFrame {
        format: FRAME_FORMAT.to_string(),
        pixel_format: PIXEL_FORMAT_RGB24.to_string(),
        width,
        height,
        frame_sha256: hex::encode(frame_sha256),
    };
    let definition = serde_json::json!({
        "claim_generator_info": [{
            "name": CLAIM_GENERATOR_NAME,
            "version": inputs.kernel_version,
        }],
        "title": FRAME_TITLE,
        "format": FRAME_FORMAT,
        "instance_id": format!("xmp.iid:{uuid}"),
        "label": format!("urn:c2pa:{uuid}"),
        "ingredients": [{
            "relationship": "parentOf",
            "label": PARENT_INGREDIENT_ID,
            "instance_id": derive_parent_instance_id(&inputs.unsealed_entry_hash),
        }],
        "assertions": [{
            "label": "c2pa.actions",
            "data": { "actions": [
                {
                    "action": "c2pa.opened",
                    "parameters": {
                        "ingredientIds": [PARENT_INGREDIENT_ID],
                        RULESET_HASH_PARAM: binding.ruleset_hash,
                    },
                },
                { "action": "c2pa.converted" },
            ]}
        }]
    });
    Ok((
        definition,
        vec![
            (
                WITNESS_ASSERTION_LABEL_V2.to_string(),
                serde_json::to_value(&binding)?,
            ),
            (
                FRAME_ASSERTION_LABEL.to_string(),
                serde_json::to_value(&frame)?,
            ),
        ],
    ))
}

/// Embed `definition` plus `extra` assertions in `png_bytes`, signed by the
/// device chain, with no profile check: the crate inserts the `caBX` chunk
/// after `IHDR` and writes the `c2pa.hash.data` that excludes it. The
/// renderer and the tests (which build frames outside the profile on
/// purpose) share it.
pub(crate) fn sign_frame(
    png_bytes: &[u8],
    credentials: &C2paCredentials,
    definition: serde_json::Value,
    extra: &[(String, serde_json::Value)],
    requester: Option<TimeStampRequester>,
) -> Result<Vec<u8>> {
    let signer = create_signer::from_keys(
        credentials.cert_chain_pem.as_bytes(),
        credentials.key_pem.as_bytes(),
        SigningAlg::Ed25519,
        None, // the crate never contacts a TSA itself; see `StampingSigner`
    )
    .map_err(|e| anyhow!("C2PA signer construction failed: {e}"))?;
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
    for (label, value) in extra {
        builder
            .add_assertion(label.as_str(), value)
            .map_err(|e| anyhow!("assertion {label} rejected: {e}"))?;
    }
    let mut out = Cursor::new(Vec::new());
    builder
        .save_to_stream(FRAME_FORMAT, &mut Cursor::new(png_bytes), &mut out)
        .map_err(|e| anyhow!("C2PA signing failed: {e}"))?;
    Ok(out.into_inner())
}

/// A synthetic test pattern (a two-axis gradient with a checker overlay):
/// what every frame test and the committed frame fixture render. Never a
/// person, never a capture.
pub fn test_pattern(width: u32, height: u32) -> Vec<u8> {
    let mut px = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for y in 0..height {
        for x in 0..width {
            let checker = if (x / 8 + y / 8) % 2 == 0 { 0 } else { 64 };
            px.push(((x * 255) / width.max(1)) as u8);
            px.push(((y * 255) / height.max(1)) as u8);
            px.push(128u8.wrapping_add(checker));
        }
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c2pa_export::credentials_from_seed;

    #[test]
    fn png_round_trips_and_holds_only_image_chunks() {
        let px = test_pattern(24, 16);
        let png_bytes = encode_png_rgb24(&px, 24, 16).unwrap();
        let w = png_chunks::walk(&png_bytes);
        assert!(w.problems.is_empty(), "{:?}", w.problems);
        assert!(w
            .chunks
            .iter()
            .all(|c| [*b"IHDR", *b"IDAT", *b"IEND"].contains(&c.kind)));
        let (dw, dh, back) = decode_png_rgb24(&png_bytes).unwrap();
        assert_eq!((dw, dh), (24, 16));
        assert_eq!(&back[..], &px[..]);
    }

    #[test]
    fn sizes_are_bounded_before_anything_is_allocated() {
        assert!(rgb24_len(0, 1).is_err());
        assert!(rgb24_len(MAX_FRAME_SIDE + 1, 1).is_err());
        assert!(rgb24_len(MAX_FRAME_SIDE, MAX_FRAME_SIDE).is_err());
        assert_eq!(rgb24_len(4, 2).unwrap(), 24);
        assert!(encode_png_rgb24(&[0u8; 23], 4, 2).is_err());
    }

    #[test]
    fn derived_ids_are_stable_and_domain_separated() {
        let a: [u8; 32] = Sha256::digest(b"unsealed").into();
        let b: [u8; 32] = Sha256::digest(b"pixels").into();
        assert_eq!(
            derive_frame_instance_uuid(&a, &b),
            derive_frame_instance_uuid(&a, &b)
        );
        assert_ne!(
            derive_frame_instance_uuid(&a, &b),
            crate::c2pa_export::derive_instance_uuid(&a, &b)
        );
        assert!(derive_parent_instance_id(&a).starts_with("xmp.iid:"));
        assert_ne!(derive_parent_instance_id(&a), derive_parent_instance_id(&b));
    }

    const SEED: &str = "devkey:test:c2pa-media-0123456789abcdef0123";
    const W: u32 = 32;
    const H: u32 = 24;

    fn inputs() -> FrameInputs {
        FrameInputs {
            unsealed_entry_hash: Sha256::digest(b"unsealed row").into(),
            plaintext_commitment: Sha256::digest(b"commitment").into(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: Sha256::digest(b"ruleset").into(),
            kernel_version: "0.0.0-test".to_string(),
        }
    }

    type Parts = (serde_json::Value, Vec<(String, serde_json::Value)>);

    /// Sign the test pattern after `alter` changes the definition, with no
    /// profile check: a frame outside the profile, on purpose.
    fn signed_with(
        alter: impl FnOnce(&mut Parts),
        png_alter: impl FnOnce(&mut Vec<u8>),
    ) -> Vec<u8> {
        let creds = credentials_from_seed(SEED).unwrap();
        let px = test_pattern(W, H);
        let sha: [u8; 32] = Sha256::digest(&px).into();
        let mut parts = frame_definition(W, H, &sha, &creds, &inputs()).unwrap();
        alter(&mut parts);
        let mut png_bytes = encode_png_rgb24(&px, W, H).unwrap().to_vec();
        png_alter(&mut png_bytes);
        sign_frame(&png_bytes, &creds, parts.0, &parts.1, None).unwrap()
    }

    /// The failed rule numbers of an anchored, pinned check (`None` when the
    /// reader refused the file outright).
    fn failed(png_bytes: &[u8]) -> Option<Vec<u8>> {
        let creds = credentials_from_seed(SEED).unwrap();
        let report = crate::c2pa_profile::check_png(
            png_bytes,
            &crate::c2pa_profile::CheckInputs {
                anchor_pem: Some(&creds.ca_cert_pem),
                device_key: Some(&creds.device_public_key),
                tsa_anchor_pem: None,
                detached_time_stamp: None,
            },
        )
        .ok()?;
        assert_eq!(report.revision, crate::c2pa_profile::PROFILE_REVISION);
        assert_eq!(report.rules.len(), crate::c2pa_profile::RULES.len());
        Some(
            report
                .rules
                .iter()
                .filter(|r| r.verdict == crate::c2pa_profile::Verdict::Fail)
                .map(|r| r.number)
                .collect(),
        )
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_in = kind.to_vec();
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&png_chunks::crc32(&crc_in).to_be_bytes());
        out
    }

    fn insert_before_iend(png_bytes: &mut Vec<u8>, c: &[u8]) {
        let at = png_bytes.len() - 12;
        png_bytes.splice(at..at, c.iter().copied());
    }

    #[test]
    fn the_unaltered_parts_conform() {
        assert_eq!(failed(&signed_with(|_| {}, |_| {})), Some(vec![]));
    }

    #[test]
    fn a_metadata_chunk_under_the_signature_fails_rule_26_alone() {
        let png_bytes = signed_with(
            |_| {},
            |p| insert_before_iend(p, &chunk(b"tEXt", b"Comment\0synthetic")),
        );
        assert_eq!(failed(&png_bytes), Some(vec![26]));
    }

    #[test]
    fn a_metadata_chunk_injected_after_signing_fails_the_hard_binding_and_rule_26() {
        let mut png_bytes = signed_with(|_| {}, |_| {});
        insert_before_iend(&mut png_bytes, &chunk(b"tIME", &[7, 234, 1, 1, 0, 0, 0]));
        let f = failed(&png_bytes).expect("the reader still reads the manifest");
        assert!(
            f.contains(&3) && f.contains(&11) && f.contains(&26),
            "{f:?}"
        );
    }

    #[test]
    fn a_second_manifest_chunk_is_refused() {
        let mut png_bytes = signed_with(|_| {}, |_| {});
        let s = png_chunks::frame_structure(&png_bytes);
        let (start, len) = s.manifest_chunk.unwrap();
        let copy = png_bytes[start..start + len].to_vec();
        insert_before_iend(&mut png_bytes, &copy);
        match failed(&png_bytes) {
            None => {}
            Some(f) => assert!(f.contains(&25), "{f:?}"),
        }
    }

    #[test]
    fn an_ingredient_carrying_a_manifest_fails() {
        // The parent is itself a signed frame, so the ingredient carries
        // its manifest (claimSignature, activeManifest; two manifests).
        let parent = signed_with(
            |(d, _)| {
                let other = "4b1f2c3d-0000-4000-8000-000000000001";
                d["label"] = format!("urn:c2pa:{other}").into();
                d["instance_id"] = format!("xmp.iid:{other}").into();
            },
            |_| {},
        );
        let creds = credentials_from_seed(SEED).unwrap();
        let px = test_pattern(W, H);
        let sha: [u8; 32] = Sha256::digest(&px).into();
        let (mut definition, extra) = frame_definition(W, H, &sha, &creds, &inputs()).unwrap();
        definition.as_object_mut().unwrap().remove("ingredients");
        let signer = create_signer::from_keys(
            creds.cert_chain_pem.as_bytes(),
            creds.key_pem.as_bytes(),
            SigningAlg::Ed25519,
            None,
        )
        .unwrap();
        let mut builder = Builder::from_context(Context::new().with_signer(signer))
            .with_definition(definition.to_string())
            .unwrap();
        builder
            .add_ingredient_from_stream(
                serde_json::json!({
                    "relationship": "parentOf",
                    "label": PARENT_INGREDIENT_ID,
                })
                .to_string(),
                FRAME_FORMAT,
                &mut Cursor::new(parent),
            )
            .unwrap();
        for (label, value) in &extra {
            builder.add_assertion(label.as_str(), value).unwrap();
        }
        let mut out = Cursor::new(Vec::new());
        let src = encode_png_rgb24(&px, W, H).unwrap();
        builder
            .save_to_stream(FRAME_FORMAT, &mut Cursor::new(&src[..]), &mut out)
            .unwrap();
        let f = failed(&out.into_inner()).expect("readable");
        assert!(
            f.contains(&1) && f.contains(&23) && f.contains(&29),
            "{f:?}"
        );
    }

    #[test]
    fn a_parent_not_named_from_the_unseal_record_fails_rule_29() {
        let png_bytes = signed_with(
            |(d, _)| {
                d["ingredients"][0]["instance_id"] = serde_json::Value::String(
                    derive_parent_instance_id(&Sha256::digest(b"another row").into()),
                );
            },
            |_| {},
        );
        assert_eq!(failed(&png_bytes), Some(vec![29]));
    }

    #[test]
    fn tampered_pixels_fail_the_hard_binding() {
        let mut png_bytes = signed_with(|_| {}, |_| {});
        let w = png_chunks::walk(&png_bytes);
        let idat = w
            .chunks
            .iter()
            .find(|c| c.kind == *b"IDAT")
            .unwrap()
            .clone();
        let r = idat.data_range();
        // Flip a byte inside the compressed data, then mend the chunk CRC so
        // only the signature's hard binding (and the pixel hash) can tell.
        png_bytes[r.start + r.len() / 2] ^= 0x01;
        let crc = png_chunks::crc32(&png_bytes[idat.offset + 4..r.end]);
        png_bytes[r.end..r.end + 4].copy_from_slice(&crc.to_be_bytes());
        let f = failed(&png_bytes).expect("readable");
        assert!(
            f.contains(&3) && f.contains(&11) && f.contains(&28),
            "{f:?}"
        );
    }

    #[test]
    fn a_declared_hash_that_is_not_the_pixels_fails_rule_28() {
        let png_bytes = signed_with(
            |(_, extra)| {
                extra[1].1["frame_sha256"] =
                    serde_json::Value::String(hex::encode(Sha256::digest(b"other pixels")));
            },
            |_| {},
        );
        let f = failed(&png_bytes).unwrap();
        // The instance id is derived from the declared hash too (rule 9).
        assert_eq!(f, vec![9, 28]);
    }

    #[test]
    fn a_declared_size_that_is_not_the_pngs_fails_rule_27() {
        let png_bytes = signed_with(|(_, extra)| extra[1].1["width"] = W.into(), |_| {});
        assert_eq!(failed(&png_bytes), Some(vec![]));
        let png_bytes = signed_with(|(_, extra)| extra[1].1["width"] = (W + 1).into(), |_| {});
        assert_eq!(failed(&png_bytes), Some(vec![27]));
    }

    #[test]
    fn a_created_action_or_a_self_export_is_not_a_frame() {
        let png_bytes = signed_with(
            |(d, _)| {
                // An export's first action, on a frame: no parent at all.
                d.as_object_mut().unwrap().remove("ingredients");
                d["assertions"][0]["data"]["actions"][0] = serde_json::json!({
                    "action": "c2pa.created",
                    "digitalSourceType": crate::c2pa_export::DIGITAL_SOURCE_TYPE,
                    "parameters": { RULESET_HASH_PARAM: hex::encode(inputs().ruleset_hash) },
                });
            },
            |_| {},
        );
        let f = failed(&png_bytes).unwrap();
        assert_eq!(f, vec![17, 18, 29]);

        let png_bytes = signed_with(
            |(_, extra)| extra[0].1["auth_mode"] = "self_export".into(),
            |_| {},
        );
        assert_eq!(failed(&png_bytes), Some(vec![29]));
    }

    #[test]
    fn a_rendered_frame_passes_its_own_check() {
        let creds = credentials_from_seed("devkey:test:c2pa-media-0123456789abcdef0123").unwrap();
        let inputs = FrameInputs {
            unsealed_entry_hash: Sha256::digest(b"unsealed row").into(),
            plaintext_commitment: Sha256::digest(b"commitment").into(),
            ruleset_id: "ruleset:test".to_string(),
            ruleset_hash: Sha256::digest(b"ruleset").into(),
            kernel_version: "0.0.0-test".to_string(),
        };
        let px = test_pattern(32, 24);
        let png_bytes = render_disclosed_frame(&px, 32, 24, &creds, &inputs).unwrap();
        let s = png_chunks::frame_structure(&png_bytes);
        assert!(s.problems.is_empty(), "{:?}", s.problems);
        assert!(s.metadata_chunks.is_empty());
        let (_, _, back) = decode_png_rgb24(&png_bytes).unwrap();
        assert_eq!(&back[..], &px[..]);
    }
}
