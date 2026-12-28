//! A bounded PNG chunk walker and the structural facts of a disclosed frame
//! (`spec/c2pa_witness_profile_v1.md` §13, rules 25 and 26). Compiled with
//! the profile checker (feature `c2pa-export`, which `c2pa-media` implies)
//! and in every `--cfg fuzzing` build, so the fuzz targets reach it without
//! the `c2pa` crate.
//!
//! A frame checker reads PNG bytes someone else handed it, so this module
//! assumes nothing about them: every length is checked against the input
//! before it is used, nothing is allocated in proportion to a length field,
//! and every function returns facts or problems, never a panic. It reads the
//! chunk layer only (signature, length, type, data, CRC); the pixel data is
//! decoded elsewhere (`crate::c2pa_media::decode_png_rgb24`), under limits.
//!
//! The walker is also what the frame writer uses to prove its own output
//! carries no metadata chunk before it signs anything.

use sha2::{Digest, Sha256};

/// The eight bytes every PNG starts with.
pub const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// The chunk type that holds an embedded C2PA manifest store (JUMBF).
pub const MANIFEST_CHUNK: [u8; 4] = *b"caBX";

/// The largest chunk data length PNG allows (2^31 - 1).
pub const MAX_CHUNK_LEN: u32 = 0x7fff_ffff;

/// The most chunks the walker reads before it stops and says so. A frame
/// the writer makes has a handful; a file with more is refused, not walked.
pub const MAX_CHUNKS: usize = 4096;

/// The chunk types a disclosed frame may hold (rules 25 and 26). Anything
/// else, ancillary or critical, is outside the profile.
pub const FRAME_CHUNKS: [&str; 4] = ["IHDR", "caBX", "IDAT", "IEND"];

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

/// The PNG (ISO 3309 / ITU-T V.42) CRC-32 of `bytes`.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in bytes {
        c = CRC_TABLE[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xffff_ffff
}

/// One chunk as the walker found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// The four type bytes.
    pub kind: [u8; 4],
    /// Offset of the chunk's length field in the file.
    pub offset: usize,
    /// The data length the chunk declares (and the file holds).
    pub data_len: usize,
    /// Whether the stored CRC matches the type and data.
    pub crc_ok: bool,
}

impl Chunk {
    /// Length field, type, data and CRC: the bytes the chunk occupies.
    pub fn total_len(&self) -> usize {
        12 + self.data_len
    }

    /// One past the chunk's last byte.
    pub fn end(&self) -> usize {
        self.offset + self.total_len()
    }

    /// The chunk's data, as a range into the file.
    pub fn data_range(&self) -> std::ops::Range<usize> {
        self.offset + 8..self.offset + 8 + self.data_len
    }

    /// The type as text (non-ASCII bytes escaped), for reports.
    pub fn kind_str(&self) -> String {
        self.kind.escape_ascii().to_string()
    }
}

/// What a walk found: every whole chunk, in file order, and every problem.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Walk {
    /// The chunks, in file order. A chunk is listed only when all of its
    /// bytes are present.
    pub chunks: Vec<Chunk>,
    /// One line per problem: no signature, a truncated chunk, a length over
    /// 2^31 - 1, a CRC mismatch, bytes after `IEND`, too many chunks.
    pub problems: Vec<String>,
    /// How many bytes the signature and the listed chunks cover.
    pub consumed: usize,
}

/// Walk the chunks of `bytes`. It stops at the first `IEND`, at the first
/// chunk that does not fit, or after [`MAX_CHUNKS`]; it never reads past the
/// input and never allocates in proportion to a length field.
pub fn walk(bytes: &[u8]) -> Walk {
    let mut w = Walk::default();
    if bytes.len() < 8 || bytes[..8] != PNG_SIGNATURE {
        w.problems
            .push("not a PNG: the eight-byte signature is missing".to_string());
        return w;
    }
    let mut pos = 8usize;
    let mut saw_end = false;
    while pos < bytes.len() {
        if w.chunks.len() >= MAX_CHUNKS {
            w.problems
                .push(format!("more than {MAX_CHUNKS} chunks: not walked further"));
            break;
        }
        let Some(head) = bytes.get(pos..pos + 8) else {
            w.problems.push(format!(
                "a truncated chunk header at offset {pos} ({} byte(s) left)",
                bytes.len() - pos
            ));
            break;
        };
        let declared = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let kind = [head[4], head[5], head[6], head[7]];
        if declared > MAX_CHUNK_LEN {
            w.problems.push(format!(
                "a chunk at offset {pos} declares {declared} bytes, over 2^31 - 1"
            ));
            break;
        }
        let data_len = declared as usize;
        let Some(end) = pos
            .checked_add(12)
            .and_then(|p| p.checked_add(data_len))
            .filter(|end| *end <= bytes.len())
        else {
            w.problems.push(format!(
                "a truncated {} chunk at offset {pos}: it declares {data_len} data bytes",
                kind.escape_ascii()
            ));
            break;
        };
        let stored = u32::from_be_bytes([
            bytes[end - 4],
            bytes[end - 3],
            bytes[end - 2],
            bytes[end - 1],
        ]);
        let chunk = Chunk {
            kind,
            offset: pos,
            data_len,
            crc_ok: crc32(&bytes[pos + 4..end - 4]) == stored,
        };
        if !chunk.crc_ok {
            w.problems.push(format!(
                "the {} chunk at offset {pos} fails its CRC",
                chunk.kind_str()
            ));
        }
        w.chunks.push(chunk);
        pos = end;
        if kind == *b"IEND" {
            saw_end = true;
            break;
        }
    }
    w.consumed = pos;
    if saw_end && pos < bytes.len() {
        w.problems
            .push(format!("{} byte(s) after IEND", bytes.len() - pos));
    } else if !saw_end && w.problems.is_empty() {
        w.problems.push("no IEND chunk".to_string());
    }
    w
}

/// The `IHDR` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Ihdr {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Bits per sample.
    pub bit_depth: u8,
    /// PNG color type (2 is RGB).
    pub color_type: u8,
    /// Compression method (0 is the only one PNG defines).
    pub compression: u8,
    /// Filter method (0 is the only one PNG defines).
    pub filter: u8,
    /// Interlace method (0 none, 1 Adam7).
    pub interlace: u8,
}

impl Ihdr {
    /// Parse the 13 data bytes of an `IHDR` chunk.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let d: &[u8; 13] = data.try_into().ok()?;
        Some(Self {
            width: u32::from_be_bytes([d[0], d[1], d[2], d[3]]),
            height: u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
            bit_depth: d[8],
            color_type: d[9],
            compression: d[10],
            filter: d[11],
            interlace: d[12],
        })
    }
}

/// The structural facts of a disclosed frame, as rules 25 and 26 read them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FrameStructure {
    /// The chunk types, in file order.
    pub chunk_types: Vec<String>,
    /// The header, when an `IHDR` chunk parses.
    pub ihdr: Option<Ihdr>,
    /// The one `caBX` chunk, when there is exactly one: its offset and the
    /// bytes it occupies (length field, type, data and CRC).
    pub manifest_chunk: Option<(usize, usize)>,
    /// Everything that keeps the file from being a frame's PNG (rule 25):
    /// the walker's problems, chunk order, the header's values.
    pub problems: Vec<String>,
    /// Every chunk outside [`FRAME_CHUNKS`] (rule 26), by type.
    pub metadata_chunks: Vec<String>,
}

/// Read the structure of a disclosed frame's PNG: exactly `IHDR`, one
/// `caBX` directly after it, one or more consecutive `IDAT`, and `IEND`;
/// every CRC intact; nothing after `IEND`; an 8-bit RGB, non-interlaced
/// header with a non-zero size. A chunk of any other type is reported in
/// `metadata_chunks` (rule 26) and not again in `problems`.
pub fn frame_structure(bytes: &[u8]) -> FrameStructure {
    let w = walk(bytes);
    let mut s = FrameStructure {
        chunk_types: w.chunks.iter().map(Chunk::kind_str).collect(),
        problems: w.problems.clone(),
        ..FrameStructure::default()
    };
    let frame_chunks: Vec<&Chunk> = w
        .chunks
        .iter()
        .filter(|c| FRAME_CHUNKS.contains(&c.kind_str().as_str()))
        .collect();
    s.metadata_chunks = w
        .chunks
        .iter()
        .filter(|c| !FRAME_CHUNKS.contains(&c.kind_str().as_str()))
        .map(Chunk::kind_str)
        .collect();

    // Order: IHDR, caBX, IDAT+, IEND, counting only the frame's own types
    // (a metadata chunk is rule 26's, wherever it sits).
    let kinds: Vec<&[u8; 4]> = frame_chunks.iter().map(|c| &c.kind).collect();
    let idats = kinds.iter().filter(|k| **k == b"IDAT").count();
    let order_ok = kinds.len() >= 4
        && kinds[0] == b"IHDR"
        && kinds[1] == &MANIFEST_CHUNK
        && kinds[2..kinds.len() - 1].iter().all(|k| *k == b"IDAT")
        && kinds[kinds.len() - 1] == b"IEND";
    if !order_ok {
        s.problems.push(format!(
            "chunks {:?}, not IHDR, caBX, IDAT..., IEND",
            frame_chunks
                .iter()
                .map(|c| c.kind_str())
                .collect::<Vec<_>>()
        ));
    }
    if w.chunks.first().map(|c| c.kind) != Some(*b"IHDR") {
        s.problems.push("the first chunk is not IHDR".to_string());
    }
    let manifests: Vec<&&Chunk> = frame_chunks
        .iter()
        .filter(|c| c.kind == MANIFEST_CHUNK)
        .collect();
    match manifests.as_slice() {
        [one] => s.manifest_chunk = Some((one.offset, one.total_len())),
        [] => s.problems.push("no caBX chunk".to_string()),
        many => s.problems.push(format!(
            "{} caBX chunks (one manifest store, rule 1)",
            many.len()
        )),
    }
    if idats == 0 {
        s.problems.push("no IDAT chunk".to_string());
    }
    let ihdrs: Vec<&&Chunk> = frame_chunks.iter().filter(|c| c.kind == *b"IHDR").collect();
    if ihdrs.len() > 1 {
        s.problems.push(format!("{} IHDR chunks", ihdrs.len()));
    }
    if let Some(c) = ihdrs.first() {
        match Ihdr::parse(&bytes[c.data_range()]) {
            None => s
                .problems
                .push(format!("IHDR holds {} bytes, not 13", c.data_len)),
            Some(h) => {
                if h.width == 0 || h.height == 0 {
                    s.problems.push(format!("size {}x{}", h.width, h.height));
                }
                if h.bit_depth != 8 || h.color_type != 2 {
                    s.problems.push(format!(
                        "bit depth {} color type {}, not 8-bit RGB (2)",
                        h.bit_depth, h.color_type
                    ));
                }
                if h.compression != 0 || h.filter != 0 {
                    s.problems.push(format!(
                        "compression {} filter {}, not 0 and 0",
                        h.compression, h.filter
                    ));
                }
                if h.interlace != 0 {
                    s.problems.push(format!("interlace {}, not 0", h.interlace));
                }
                s.ihdr = Some(h);
            }
        }
    }
    if let Some(end) = frame_chunks.iter().find(|c| c.kind == *b"IEND") {
        if end.data_len != 0 {
            s.problems
                .push(format!("IEND holds {} bytes, not 0", end.data_len));
        }
    }
    s
}

/// The `caBX` chunk's data (the JUMBF manifest store), when the structure
/// found exactly one.
pub fn manifest_store<'a>(bytes: &'a [u8], s: &FrameStructure) -> Option<&'a [u8]> {
    let (offset, total) = s.manifest_chunk?;
    bytes.get(offset + 8..offset + total - 4)
}

/// SHA-256 over every byte of `bytes` outside `[start, start + len)`: what a
/// `c2pa.hash.data` with that one exclusion covers. `None` when the range is
/// not inside the file.
pub fn sha256_outside(bytes: &[u8], start: usize, len: usize) -> Option<[u8; 32]> {
    let end = start.checked_add(len).filter(|e| *e <= bytes.len())?;
    let mut h = Sha256::new();
    h.update(&bytes[..start]);
    h.update(&bytes[end..]);
    Some(h.finalize().into())
}

/// Rebuild `bytes` with only its `IHDR`, `IDAT` and `IEND` chunks, in order:
/// every ancillary chunk (text, time, EXIF, color, physical size, an old
/// manifest) is dropped. Refuses a file the walker finds any problem in.
pub fn image_chunks_only(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let w = walk(bytes);
    if !w.problems.is_empty() {
        return Err(w.problems.join("; "));
    }
    let mut out = PNG_SIGNATURE.to_vec();
    for c in &w.chunks {
        if [*b"IHDR", *b"IDAT", *b"IEND"].contains(&c.kind) {
            out.extend_from_slice(&bytes[c.offset..c.end()]);
        }
    }
    Ok(out)
}

/// Fuzz-harness checks (`fuzz/fuzz_targets/png_chunk_walk.rs`,
/// `frame_png_structure.rs`), kept here so `cargo test` replays the same
/// properties over the committed seeds.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzz {
    use super::*;

    /// The walker's invariants on any input: chunks lie inside the input,
    /// in order, back to back from the signature; the consumed count is
    /// where the last chunk ends; re-emitting the chunks reproduces the
    /// input's consumed prefix; a CRC verdict is the CRC's.
    pub fn check_walk(data: &[u8]) {
        let w = walk(data);
        if data.len() < 8 || data[..8] != PNG_SIGNATURE {
            assert!(
                w.chunks.is_empty() && w.consumed == 0,
                "no signature, no chunk"
            );
            return;
        }
        let mut pos = 8;
        let mut rebuilt = PNG_SIGNATURE.to_vec();
        for c in &w.chunks {
            assert_eq!(c.offset, pos, "chunks are back to back");
            assert!(c.end() <= data.len(), "a chunk inside the input");
            let stored = u32::from_be_bytes([
                data[c.end() - 4],
                data[c.end() - 3],
                data[c.end() - 2],
                data[c.end() - 1],
            ]);
            assert_eq!(
                c.crc_ok,
                crc32(&data[c.offset + 4..c.end() - 4]) == stored,
                "the CRC verdict is the CRC's"
            );
            rebuilt.extend_from_slice(&data[c.offset..c.end()]);
            pos = c.end();
        }
        assert_eq!(w.consumed, pos, "consumed is where the last chunk ends");
        assert_eq!(&rebuilt[..], &data[..pos], "the chunks re-emit the input");
        assert!(w.chunks.len() <= MAX_CHUNKS);
        if let Ok(stripped) = image_chunks_only(data) {
            let again = walk(&stripped);
            assert!(again
                .chunks
                .iter()
                .all(|c| [*b"IHDR", *b"IDAT", *b"IEND"].contains(&c.kind)));
        }
    }

    /// The frame structure's invariants: a manifest chunk it names is a
    /// whole `caBX` chunk of the input, its store lies inside it, the
    /// outside-hash is defined over it, and a structure with no problem and
    /// no metadata chunk has exactly the frame's chunk order.
    pub fn check_frame_structure(data: &[u8]) {
        let s = frame_structure(data);
        if let Some((offset, total)) = s.manifest_chunk {
            assert!(offset + total <= data.len());
            assert_eq!(&data[offset + 4..offset + 8], &MANIFEST_CHUNK);
            let store = manifest_store(data, &s).expect("a store inside its chunk");
            assert_eq!(store.len() + 12, total);
            assert!(sha256_outside(data, offset, total).is_some());
        }
        if s.problems.is_empty() && s.metadata_chunks.is_empty() {
            let ihdr = s.ihdr.expect("a frame without problems has a header");
            assert!(ihdr.width > 0 && ihdr.height > 0);
            assert_eq!(s.chunk_types.first().map(String::as_str), Some("IHDR"));
            assert_eq!(s.chunk_types.get(1).map(String::as_str), Some("caBX"));
            assert_eq!(s.chunk_types.last().map(String::as_str), Some("IEND"));
            assert!(s.manifest_chunk.is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_in = kind.to_vec();
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
        out
    }

    fn ihdr(w: u32, h: u32) -> Vec<u8> {
        let mut d = w.to_be_bytes().to_vec();
        d.extend_from_slice(&h.to_be_bytes());
        d.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(b"IHDR", &d)
    }

    fn frame(extra_after_ihdr: &[Vec<u8>]) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        out.extend(ihdr(2, 2));
        for c in extra_after_ihdr {
            out.extend_from_slice(c);
        }
        out.extend(chunk(b"IDAT", b"pixels"));
        out.extend(chunk(b"IEND", b""));
        out
    }

    /// The fuzz targets' committed seeds, replayed through the same checks
    /// (`fuzz/seeds/png_chunk_walk`, `fuzz/seeds/frame_png_structure`), so
    /// a stable-toolchain `cargo test` holds them too.
    #[test]
    fn the_committed_fuzz_seeds_hold_the_properties() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
        let mut n = 0;
        for target in ["png_chunk_walk", "frame_png_structure"] {
            for entry in std::fs::read_dir(root.join(target)).unwrap() {
                let data = std::fs::read(entry.unwrap().path()).unwrap();
                fuzz::check_walk(&data);
                fuzz::check_frame_structure(&data);
                n += 1;
            }
        }
        assert!(n >= 2);
    }

    #[test]
    fn the_crc_is_the_png_crc() {
        // The CRC of the empty IEND chunk, as every PNG carries it.
        assert_eq!(crc32(b"IEND"), 0xae42_6082);
    }

    #[test]
    fn a_frame_shape_has_no_problem() {
        let png = frame(&[chunk(b"caBX", b"jumbf")]);
        let s = frame_structure(&png);
        assert!(s.problems.is_empty(), "{:?}", s.problems);
        assert!(s.metadata_chunks.is_empty());
        assert_eq!(s.chunk_types, ["IHDR", "caBX", "IDAT", "IEND"]);
        assert_eq!(manifest_store(&png, &s), Some(&b"jumbf"[..]));
        assert_eq!(s.manifest_chunk, Some((33, 17)));
        fuzz::check_walk(&png);
        fuzz::check_frame_structure(&png);
    }

    #[test]
    fn a_text_or_time_chunk_is_metadata() {
        for kind in [b"tEXt", b"iTXt", b"zTXt", b"eXIf", b"tIME", b"pHYs"] {
            let png = frame(&[chunk(b"caBX", b"jumbf"), chunk(kind, b"x")]);
            let s = frame_structure(&png);
            assert_eq!(s.metadata_chunks, [kind.escape_ascii().to_string()]);
            assert!(s.problems.is_empty(), "{:?}", s.problems);
        }
    }

    #[test]
    fn two_manifest_chunks_a_bad_crc_and_trailing_bytes_are_problems() {
        let png = frame(&[chunk(b"caBX", b"a"), chunk(b"caBX", b"b")]);
        assert!(frame_structure(&png)
            .problems
            .iter()
            .any(|p| p.contains("2 caBX chunks")));

        let mut png = frame(&[chunk(b"caBX", b"jumbf")]);
        let at = 33 + 8;
        png[at] ^= 1;
        assert!(frame_structure(&png)
            .problems
            .iter()
            .any(|p| p.contains("fails its CRC")));

        let mut png = frame(&[chunk(b"caBX", b"jumbf")]);
        png.push(0);
        assert!(frame_structure(&png)
            .problems
            .iter()
            .any(|p| p.contains("after IEND")));
    }

    #[test]
    fn a_truncated_or_oversized_chunk_stops_the_walk() {
        let png = frame(&[chunk(b"caBX", b"jumbf")]);
        for cut in 0..png.len() {
            fuzz::check_walk(&png[..cut]);
            fuzz::check_frame_structure(&png[..cut]);
            assert!(!walk(&png[..cut]).problems.is_empty());
        }
        let mut huge = PNG_SIGNATURE.to_vec();
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        huge.extend_from_slice(b"IDAT");
        assert!(walk(&huge).problems[0].contains("over 2^31 - 1"));
    }

    #[test]
    fn image_chunks_only_drops_every_ancillary_chunk() {
        let png = frame(&[chunk(b"tEXt", b"Author\0someone"), chunk(b"caBX", b"old")]);
        let clean = image_chunks_only(&png).unwrap();
        let w = walk(&clean);
        assert!(w.problems.is_empty());
        assert_eq!(
            w.chunks.iter().map(Chunk::kind_str).collect::<Vec<_>>(),
            ["IHDR", "IDAT", "IEND"]
        );
    }

    #[test]
    fn the_outside_hash_skips_exactly_the_range() {
        let bytes = b"abcdefgh";
        let mut h = Sha256::new();
        h.update(b"ab");
        h.update(b"gh");
        let want: [u8; 32] = h.finalize().into();
        assert_eq!(sha256_outside(bytes, 2, 4), Some(want));
        assert_eq!(sha256_outside(bytes, 6, 4), None);
    }
}
