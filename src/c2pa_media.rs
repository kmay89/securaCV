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
/// a PNG whose header gives more is refused before its pixel buffer is
/// allocated. The file itself is already in memory by then, and the PNG
/// decoder's own working memory is bounded by the limit it is handed.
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

/// What keeps a frame PNG's `IDAT` data from being exactly its image, for
/// rule 25: one zlib stream that ends on the last `IDAT` byte, carries its
/// data's Adler-32 and inflates to one filter byte and three bytes a pixel
/// for every row of the size `IHDR` gives ([`crate::png_idat`]).
/// [`decode_png_rgb24`] does not show any of that: the decoder stops once
/// it has the image.
///
/// Empty when `structure` already has a problem (rule 25 has failed, and a
/// header the pass could trust is not established). A size over
/// [`MAX_FRAME_SIDE`] or [`MAX_FRAME_PIXEL_BYTES`] is a problem here, not a
/// pass: the image data of such a frame is not read.
pub(crate) fn image_data_problems(
    png_bytes: &[u8],
    structure: &png_chunks::FrameStructure,
) -> Vec<String> {
    if !structure.problems.is_empty() {
        return Vec::new();
    }
    let Some(ihdr) = structure.ihdr else {
        return vec!["the image data is not read: no header".to_string()];
    };
    match rgb24_len(ihdr.width, ihdr.height) {
        Ok(_) => crate::png_idat::problems(
            png_bytes,
            crate::png_idat::rgb8_inflated_len(ihdr.width, ihdr.height),
        ),
        Err(e) => vec![format!("the image data is not read: {e}")],
    }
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

    /// The data of every `IDAT` chunk, joined, and the bytes those chunks
    /// occupy in the file.
    fn idat_of(png_bytes: &[u8]) -> (Vec<u8>, std::ops::Range<usize>) {
        let w = png_chunks::walk(png_bytes);
        let idat: Vec<_> = w.chunks.iter().filter(|c| c.kind == *b"IDAT").collect();
        let data = idat
            .iter()
            .flat_map(|c| png_bytes[c.data_range()].iter().copied())
            .collect();
        (data, idat[0].offset..idat[idat.len() - 1].end())
    }

    /// Replace the `IDAT` chunks with one chunk holding `data`.
    fn replace_idat(png_bytes: &mut Vec<u8>, data: &[u8]) {
        let (_, range) = idat_of(png_bytes);
        png_bytes.splice(range, chunk(b"IDAT", data));
    }

    /// Replace the image data with a zlib stream of what it inflates to
    /// followed by `more`.
    fn inflate_append_deflate(png_bytes: &mut Vec<u8>, more: &[u8]) {
        let (data, _) = idat_of(png_bytes);
        let mut raw = miniz_oxide::inflate::decompress_to_vec_zlib(&data).unwrap();
        assert_eq!(raw.len(), rgb24_len(W, H).unwrap() + H as usize);
        raw.extend_from_slice(more);
        replace_idat(
            png_bytes,
            &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
        );
    }

    #[test]
    fn the_unaltered_parts_conform() {
        assert_eq!(failed(&signed_with(|_| {}, |_| {})), Some(vec![]));
    }

    // The next four sign a PNG whose IDAT holds more than the image. The
    // device signature covers every byte of it, the decoder reads the same
    // pixels as from the clean file (rule 28 passes, as do 11 and 27), and
    // no chunk is out of place: only the strict read of the image data
    // (rule 25, `crate::png_idat`) refuses the frame.

    #[test]
    fn bytes_after_the_zlib_stream_under_the_signature_fail_rule_25_alone() {
        let png_bytes = signed_with(
            |_| {},
            |p| {
                let (mut data, _) = idat_of(p);
                data.extend_from_slice(b"not image data");
                replace_idat(p, &data);
            },
        );
        assert_eq!(failed(&png_bytes), Some(vec![25]));
    }

    #[test]
    fn a_further_idat_chunk_under_the_signature_fails_rule_25_alone() {
        let png_bytes = signed_with(
            |_| {},
            |p| insert_before_iend(p, &chunk(b"IDAT", b"not image data")),
        );
        assert_eq!(failed(&png_bytes), Some(vec![25]));
    }

    #[test]
    fn image_data_inflating_past_the_last_row_fails_rule_25_alone() {
        // One whole row more than the header gives, then six bytes more.
        let row = vec![0u8; 1 + 3 * W as usize];
        for more in [&row[..], &b"hidden"[..]] {
            let png_bytes = signed_with(|_| {}, |p| inflate_append_deflate(p, more));
            assert_eq!(failed(&png_bytes), Some(vec![25]), "{} more", more.len());
        }
    }

    #[test]
    fn a_wrong_adler32_under_the_signature_fails_rule_25_alone() {
        let png_bytes = signed_with(
            |_| {},
            |p| {
                let (mut data, _) = idat_of(p);
                *data.last_mut().unwrap() ^= 0x01;
                replace_idat(p, &data);
            },
        );
        assert_eq!(failed(&png_bytes), Some(vec![25]));
    }

    #[test]
    fn the_same_stream_cut_into_more_chunks_conforms() {
        // Where the stream is cut into IDAT chunks is the writer's choice,
        // an empty chunk included: rule 25 reads the data, not the cuts.
        let png_bytes = signed_with(
            |_| {},
            |p| {
                let (data, range) = idat_of(p);
                let (a, b) = (data.len() / 3, 2 * data.len() / 3);
                let mut cut = chunk(b"IDAT", &data[..a]);
                cut.extend(chunk(b"IDAT", &data[a..b]));
                cut.extend(chunk(b"IDAT", &data[b..]));
                cut.extend(chunk(b"IDAT", b""));
                p.splice(range, cut);
            },
        );
        assert_eq!(failed(&png_bytes), Some(vec![]));
    }

    #[test]
    fn image_data_the_checker_cannot_hold_to_a_size_is_a_problem_not_a_pass() {
        let header = |width, height| png_chunks::Ihdr {
            width,
            height,
            bit_depth: 8,
            color_type: 2,
            compression: 0,
            filter: 0,
            interlace: 0,
        };
        let with = |ihdr| png_chunks::FrameStructure {
            ihdr,
            ..Default::default()
        };
        // A side, or a pixel count, over what the checker reads.
        for (w, h) in [
            (MAX_FRAME_SIDE + 1, 1),
            (1, MAX_FRAME_SIDE + 1),
            (MAX_FRAME_SIDE, MAX_FRAME_SIDE),
        ] {
            let problems = image_data_problems(&[], &with(Some(header(w, h))));
            assert_eq!(problems.len(), 1, "{w}x{h}: {problems:?}");
            assert!(
                problems[0].starts_with("the image data is not read: frame size"),
                "{problems:?}"
            );
        }
        assert_eq!(
            image_data_problems(&[], &with(None)),
            vec!["the image data is not read: no header".to_string()]
        );
        // A layout that already failed rule 25 is not read a second time.
        let failed_layout = png_chunks::FrameStructure {
            problems: vec!["no caBX chunk".to_string()],
            ..with(Some(header(MAX_FRAME_SIDE + 1, 1)))
        };
        assert!(image_data_problems(&[], &failed_layout).is_empty());
        // A size the checker reads, and no file behind it.
        assert_eq!(
            image_data_problems(&[], &with(Some(header(W, H)))),
            vec!["no IDAT data".to_string()]
        );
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

    /// The closure rule 18 holds on an actions assertion is held on what the
    /// reader reports of a really signed one. `allActionsIncluded` is a field
    /// the `c2pa` crate writes when it is asked to; the profile's writer
    /// never asks, and a manifest that carries it is outside the profile.
    #[test]
    fn an_actions_assertion_key_under_the_signature_fails_rule_18_alone() {
        let png_bytes = signed_with(
            |(d, _)| d["assertions"][0]["data"]["allActionsIncluded"] = true.into(),
            |_| {},
        );
        let view = crate::c2pa_profile::inspect_png(&png_bytes, None, None).unwrap();
        let shown = view.assertion_store.iter().any(|(label, value)| {
            label.starts_with("c2pa.actions") && value.get("allActionsIncluded").is_some()
        });
        assert!(
            shown,
            "the reader's view does not show the key that was signed"
        );
        assert_eq!(failed(&png_bytes), Some(vec![18]));
    }

    /// The stated limit on bytes the claim signature does not cover (the
    /// spec's "What the checker does not read") holds for a frame, and there
    /// the hard binding does not cover them either: the manifest chunk is
    /// its one exclusion. A signed frame whose signature's COSE `pad` is
    /// overwritten, the chunk's CRC recomputed, checks to the same report.
    /// The day this fails, the limit was closed: make it the refusal and
    /// strike the sentence (backlog A161).
    #[test]
    fn unsigned_pad_bytes_in_a_frames_manifest_chunk_are_not_read_a_stated_limit() {
        let png_bytes = signed_with(|_| {}, |_| {});
        let cabx = png_chunks::walk(&png_bytes)
            .chunks
            .into_iter()
            .find(|c| c.kind == *b"caBX")
            .expect("a manifest chunk");
        let data = cabx.data_range();
        // CBOR: the text key "pad", then a byte string of 24 bytes or more.
        // The longest one in the chunk is the signature's (the hard
        // binding's is eight bytes, and signed).
        let key = b"\x63pad";
        let body = (data.start..data.end - key.len() - 3)
            .filter(|i| png_bytes[*i..data.end].starts_with(key))
            .filter_map(|i| {
                let at = i + key.len();
                let (start, len) = match png_bytes[at] {
                    0x58 => (at + 2, png_bytes[at + 1] as usize),
                    0x59 => (
                        at + 3,
                        u16::from_be_bytes([png_bytes[at + 1], png_bytes[at + 2]]) as usize,
                    ),
                    _ => return None,
                };
                (start + len <= data.end).then_some(start..start + len)
            })
            .max_by_key(|r| r.len())
            .expect("a pad header");
        assert!(
            body.len() >= 64 && png_bytes[body.clone()].iter().all(|b| *b == 0),
            "the writer's pad is zero-filled"
        );
        let stowaway = b"lat=37.7749 lon=-122.4194 seen 2026-12-26T13:05:07Z ";
        let mut altered = png_bytes.clone();
        for (i, b) in altered[body].iter_mut().enumerate() {
            *b = stowaway[i % stowaway.len()];
        }
        let crc = png_chunks::crc32(&altered[cabx.offset + 4..data.end]);
        altered[data.end..data.end + 4].copy_from_slice(&crc.to_be_bytes());
        assert_ne!(altered, png_bytes);

        let creds = credentials_from_seed(SEED).unwrap();
        let report = |b: &[u8]| {
            let report = crate::c2pa_profile::check_png(
                b,
                &crate::c2pa_profile::CheckInputs {
                    anchor_pem: Some(&creds.ca_cert_pem),
                    device_key: Some(&creds.device_public_key),
                    tsa_anchor_pem: None,
                    detached_time_stamp: None,
                },
            )
            .unwrap();
            serde_json::to_value(&report).unwrap()
        };
        assert_eq!(failed(&png_bytes), Some(vec![]));
        assert_eq!(report(&altered), report(&png_bytes));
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
