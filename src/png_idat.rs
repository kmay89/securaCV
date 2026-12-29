//! The strict read of a PNG's image data (`IDAT`), for the frame checker
//! (`spec/c2pa_witness_profile_v1.md` §13, rule 25). Feature `c2pa-media`.
//!
//! A PNG decoder may read `IDAT` until it has the image and stop. The `png`
//! crate the frame code decodes with does: it ignores what follows the end
//! of the zlib stream, any further `IDAT` chunk and whatever the stream
//! inflates to past the last row, and by default it does not check the
//! stream's Adler-32 (the frame tests in `c2pa_media` sign one file of
//! each kind and see rule 28 pass it). A file can therefore hold bytes
//! inside `IDAT` that are not the image and that such a decoder never
//! shows.
//!
//! This module holds the `IDAT` data to exactly the image instead: the
//! chunks' data, in file order, is one zlib stream (RFC 1950) that ends on
//! the last `IDAT` byte, whose Adler-32 is its data's, and that inflates to
//! exactly the number of bytes the caller expects.
//!
//! What it does not hold is how that stream is encoded. The deflate blocks
//! (their type, their boundaries, an empty block, the unused bits of the
//! last byte) and the places where the stream is cut into `IDAT` chunks are
//! the writer's choices, so two files with the same pixels can differ in
//! these bytes, and a writer can choose them to say something. Nothing here
//! compares the stream with a canonical encoding.
//!
//! Nor is the pass a validation of the deflate encoding beyond what its
//! inflater (`miniz_oxide`) refuses, and that inflater is not the strictest
//! there is: a back-reference that reaches before the start of the data,
//! which RFC 1951 does not admit and zlib refuses, reads as zeros here. The
//! frame checker reads the same data a second time, with the `png`
//! decoder's own inflater (rule 28), which refuses that stream; a frame has
//! to satisfy both. A test holds this paragraph to the two crates.
//!
//! The data is read in pieces into a fixed buffer that is not kept: nothing
//! is allocated in proportion to the image, and the pass stops as soon as
//! the stream inflates past the expected length.

use crate::png_chunks;
use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

/// How many inflated bytes are read at a time. They are counted, summed
/// into the Adler-32 and dropped.
const PIECE: usize = 64 * 1024;

/// The Adler-32 state before any byte (RFC 1950 §8.2): `s1 = 1`, `s2 = 0`.
const ADLER_START: (u32, u32) = (1, 0);

/// The Adler-32 state after `bytes`, continued from `state`.
fn adler32_update(state: (u32, u32), bytes: &[u8]) -> (u32, u32) {
    const MODULUS: u32 = 65_521;
    let (mut s1, mut s2) = state;
    // 5552 is the most bytes the two sums can take before a u32 could
    // overflow (zlib's NMAX), so the modulo is taken once per run.
    for run in bytes.chunks(5552) {
        for &b in run {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MODULUS;
        s2 %= MODULUS;
    }
    (s1, s2)
}

/// The Adler-32 value of a state, as a zlib stream stores it.
fn adler32_value(state: (u32, u32)) -> u32 {
    (state.1 << 16) | state.0
}

/// The inflater and what it has read so far.
struct Pass {
    state: Box<InflateState>,
    piece: Vec<u8>,
    /// Bytes of `IDAT` data the inflater has taken.
    consumed: u64,
    /// Bytes it has inflated them to.
    produced: u64,
    /// The Adler-32 state of those inflated bytes.
    sum: (u32, u32),
}

/// What one step of the inflater came to.
enum Step {
    /// It took this many bytes of the input and the stream goes on.
    More(usize),
    /// The stream ended.
    End,
    /// It has nothing left to give and asks for input there is none of.
    Starved,
}

impl Pass {
    fn new() -> Self {
        Self {
            // The inflater ignores the checksum and `problems` checks it,
            // so the check is this module's in every build (the inflater's
            // own is compiled out under `--cfg fuzzing`).
            state: InflateState::new_boxed(DataFormat::ZLibIgnoreChecksum),
            piece: vec![0u8; PIECE],
            consumed: 0,
            produced: 0,
            sum: ADLER_START,
        }
    }

    /// Run the inflater once over `input` (empty to let it finish what it
    /// holds). `Err` is a problem that ends the pass.
    fn step(&mut self, input: &[u8], expected: u64) -> Result<Step, String> {
        let r = inflate(&mut self.state, input, &mut self.piece, MZFlush::None);
        self.consumed += r.bytes_consumed as u64;
        self.produced += r.bytes_written as u64;
        self.sum = adler32_update(self.sum, &self.piece[..r.bytes_written]);
        if self.produced > expected {
            return Err(format!(
                "the IDAT data inflates to more than {expected} bytes"
            ));
        }
        let moved = r.bytes_consumed > 0 || r.bytes_written > 0;
        match r.status {
            Ok(MZStatus::StreamEnd) => Ok(Step::End),
            Ok(MZStatus::Ok) if moved => Ok(Step::More(r.bytes_consumed)),
            // The inflater's "no progress without input" and a step that
            // moved nothing: with no input to give, the stream wants more.
            Err(MZError::Buf) | Ok(MZStatus::Ok) if input.is_empty() => Ok(Step::Starved),
            _ => Err(
                "the IDAT data is not a zlib stream (a bad header, a preset dictionary or \
                 corrupt deflate data)"
                    .to_string(),
            ),
        }
    }
}

/// The number of bytes the image data of an 8-bit RGB PNG of this size, not
/// interlaced, inflates to: for every row one filter-type byte, then three
/// bytes a pixel. A size no file could hold saturates and overflows nothing.
pub fn rgb8_inflated_len(width: u32, height: u32) -> u64 {
    u64::from(height).saturating_mul(1 + 3 * u64::from(width))
}

/// What keeps the `IDAT` data of `png_bytes` from being one zlib stream
/// that inflates to exactly `expected` bytes: one line per problem, and
/// none when the data is exactly that.
///
/// The problems: no `IDAT` data at all; data that is not a zlib stream
/// (a bad header, a preset dictionary, corrupt deflate data); a stream that
/// does not end inside the data; bytes after the end of the stream, in the
/// same chunk or a later one; a stream that inflates to more or fewer bytes
/// than `expected`; an Adler-32 that is not its data's.
///
/// It reads the chunks the walker lists ([`png_chunks::walk`]), so it says
/// nothing about a chunk the walker could not read whole; the caller holds
/// the file to the walker's own problems first. `expected` bounds the work
/// as well: the pass stops at the first byte past it, so the caller bounds
/// the size it asks for.
pub fn problems(png_bytes: &[u8], expected: u64) -> Vec<String> {
    let walk = png_chunks::walk(png_bytes);
    let idat: Vec<&[u8]> = walk
        .chunks
        .iter()
        .filter(|c| c.kind == *b"IDAT")
        .map(|c| &png_bytes[c.data_range()])
        .collect();
    let total: u64 = idat.iter().map(|d| d.len() as u64).sum();
    if total == 0 {
        return vec!["no IDAT data".to_string()];
    }

    let mut pass = Pass::new();
    let mut ended = false;
    'data: for data in &idat {
        let mut input: &[u8] = data;
        while !input.is_empty() {
            match pass.step(input, expected) {
                Err(problem) => return vec![problem],
                // A step that only hands over inflated bytes takes none.
                Ok(Step::More(took)) => input = &input[took..],
                // Whatever is left, here or in a later chunk, is counted
                // below as bytes after the stream.
                Ok(Step::End) => {
                    ended = true;
                    break 'data;
                }
                // Not reached with input in hand; were it, the pass would
                // not move, so it ends as data the inflater cannot read.
                Ok(Step::Starved) => {
                    return vec![
                        "the IDAT data is not a zlib stream (the inflater does not move)"
                            .to_string(),
                    ]
                }
            }
        }
    }
    // Every byte is in: let the inflater finish what it holds.
    while !ended {
        match pass.step(&[], expected) {
            Err(problem) => return vec![problem],
            Ok(Step::More(_)) => {}
            Ok(Step::End) => ended = true,
            Ok(Step::Starved) => break,
        }
    }
    if !ended {
        return vec![format!(
            "the zlib stream in IDAT does not end: its {total} byte(s) inflate to {} and it \
             wants more",
            pass.produced
        )];
    }

    let mut out = Vec::new();
    if pass.consumed < total {
        out.push(format!(
            "{} byte(s) of IDAT data after the end of the zlib stream",
            total - pass.consumed
        ));
    }
    if pass.produced != expected {
        out.push(format!(
            "the IDAT data inflates to {} bytes, not {expected}",
            pass.produced
        ));
    }
    let computed = adler32_value(pass.sum);
    match pass.state.decompressor().adler32_header() {
        Some(stored) if stored == computed => {}
        Some(stored) => out.push(format!(
            "the zlib stream's Adler-32 is {stored:08x}, its data's is {computed:08x}"
        )),
        None => out.push("the zlib stream's Adler-32 was not read".to_string()),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use miniz_oxide::deflate::compress_to_vec_zlib;

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_in = kind.to_vec();
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&png_chunks::crc32(&crc_in).to_be_bytes());
        out
    }

    /// A PNG file around `idats`. The header's size is not read here: the
    /// pass is told what to expect.
    fn png_of(idats: &[&[u8]]) -> Vec<u8> {
        let mut out = png_chunks::PNG_SIGNATURE.to_vec();
        out.extend(chunk(b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 2, 8, 2, 0, 0, 0]));
        for d in idats {
            out.extend(chunk(b"IDAT", d));
        }
        out.extend(chunk(b"IEND", b""));
        out
    }

    /// Deterministic bytes: `len` of them, compressible when `period` is
    /// small and close to incompressible when it is not.
    fn bytes(len: usize, seed: u32, period: usize) -> Vec<u8> {
        let mut x = seed | 1;
        let mut noise = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 24) as u8
        };
        let base: Vec<u8> = (0..period.max(1)).map(|_| noise()).collect();
        (0..len).map(|i| base[i % base.len()]).collect()
    }

    fn split(data: &[u8], at: &[usize]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut from = 0;
        for &a in at {
            out.push(data[from..a].to_vec());
            from = a;
        }
        out.push(data[from..].to_vec());
        out
    }

    fn check(parts: &[Vec<u8>], expected: usize) -> Vec<String> {
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        problems(&png_of(&refs), expected as u64)
    }

    #[test]
    fn the_expected_length_is_a_filter_byte_and_three_bytes_a_pixel_for_every_row() {
        assert_eq!(rgb8_inflated_len(1, 1), 4);
        assert_eq!(rgb8_inflated_len(48, 32), 32 * (1 + 3 * 48));
        assert_eq!(rgb8_inflated_len(0, 7), 7);
        assert_eq!(rgb8_inflated_len(7, 0), 0);
        // The largest header a PNG can carry: no overflow, a length no
        // stream reaches.
        assert_eq!(rgb8_inflated_len(u32::MAX, u32::MAX), u64::MAX);
    }

    #[test]
    fn adler32_matches_its_published_value() {
        // The usual test vector: "Wikipedia" sums to 0x11E60398.
        assert_eq!(
            adler32_value(adler32_update(ADLER_START, b"Wikipedia")),
            0x11e6_0398
        );
        assert_eq!(adler32_value(ADLER_START), 1);
        // Split anywhere, the sum is the same; and a run longer than 5552
        // bytes of 0xff does not overflow.
        let data = vec![0xffu8; 100_000];
        let whole = adler32_update(ADLER_START, &data);
        let (a, b) = data.split_at(33_333);
        assert_eq!(adler32_update(adler32_update(ADLER_START, a), b), whole);
        let stream = compress_to_vec_zlib(&data, 1);
        let stored = u32::from_be_bytes(stream[stream.len() - 4..].try_into().unwrap());
        assert_eq!(adler32_value(whole), stored);
    }

    #[test]
    fn exactly_the_image_has_no_problem_however_it_is_cut() {
        let raw = bytes(2 * (1 + 3 * 4), 7, 5);
        let stream = compress_to_vec_zlib(&raw, 6);
        assert_eq!(
            check(std::slice::from_ref(&stream), raw.len()),
            Vec::<String>::new()
        );
        // Cut at every byte, the header and the checksum included, with an
        // empty chunk on each side of the cut.
        for at in 0..=stream.len() {
            let mut parts = split(&stream, &[at]);
            parts.insert(1, Vec::new());
            parts.insert(0, Vec::new());
            parts.push(Vec::new());
            assert_eq!(
                check(&parts, raw.len()),
                Vec::<String>::new(),
                "cut at {at}"
            );
        }
    }

    #[test]
    fn every_size_around_the_buffers_is_counted_to_the_byte() {
        // The inflater's window is 32 KiB and a piece is 64 KiB: sizes on
        // both sides of each, compressible (little input, much output) and
        // not (stored blocks), whole and cut in two.
        for len in [
            1,
            32_767,
            32_768,
            32_769,
            PIECE - 1,
            PIECE,
            PIECE + 1,
            2 * PIECE,
            3 * PIECE + 4321,
        ] {
            for (period, level) in [(1, 9), (7, 6), (usize::MAX, 1), (usize::MAX, 0)] {
                let raw = bytes(len, len as u32 + 3, period.min(len));
                let stream = compress_to_vec_zlib(&raw, level);
                let what = format!("{len} bytes, period {period}, level {level}");
                assert_eq!(
                    check(std::slice::from_ref(&stream), len),
                    Vec::<String>::new(),
                    "{what}"
                );
                let parts = split(&stream, &[stream.len() / 2]);
                assert_eq!(check(&parts, len), Vec::<String>::new(), "{what}, cut");
                assert_eq!(
                    check(std::slice::from_ref(&stream), len + 1),
                    vec![format!(
                        "the IDAT data inflates to {len} bytes, not {}",
                        len + 1
                    )],
                    "{what}"
                );
                if len > 1 {
                    assert_eq!(
                        check(&[stream], len - 1),
                        vec![format!(
                            "the IDAT data inflates to more than {} bytes",
                            len - 1
                        )],
                        "{what}"
                    );
                }
            }
        }
    }

    #[test]
    fn bytes_after_the_stream_are_a_problem_wherever_they_sit() {
        let raw = bytes(26, 11, 3);
        let stream = compress_to_vec_zlib(&raw, 6);
        // In the same chunk.
        let mut same = stream.clone();
        same.extend_from_slice(b"hidden");
        assert_eq!(
            check(&[same], raw.len()),
            vec!["6 byte(s) of IDAT data after the end of the zlib stream"]
        );
        // In a chunk of their own, after an empty one.
        assert_eq!(
            check(&[stream.clone(), Vec::new(), b"x".to_vec()], raw.len()),
            vec!["1 byte(s) of IDAT data after the end of the zlib stream"]
        );
        // A second whole stream is bytes after the first.
        assert_eq!(
            check(&[stream.clone(), stream.clone()], raw.len()),
            vec![format!(
                "{} byte(s) of IDAT data after the end of the zlib stream",
                stream.len()
            )]
        );
    }

    #[test]
    fn more_or_fewer_bytes_than_the_image_are_a_problem() {
        let row = 1 + 3 * 4;
        let two = bytes(2 * row, 5, 4);
        let three = [two.clone(), bytes(row, 9, 4)].concat();
        assert_eq!(
            check(&[compress_to_vec_zlib(&three, 6)], two.len()),
            vec![format!(
                "the IDAT data inflates to more than {} bytes",
                two.len()
            )]
        );
        assert_eq!(
            check(&[compress_to_vec_zlib(&two[..row], 6)], two.len()),
            vec![format!(
                "the IDAT data inflates to {row} bytes, not {}",
                two.len()
            )]
        );
        // An empty stream is a stream: it inflates to nothing.
        assert_eq!(
            check(&[compress_to_vec_zlib(b"", 6)], two.len()),
            vec![format!(
                "the IDAT data inflates to 0 bytes, not {}",
                two.len()
            )]
        );
    }

    #[test]
    fn a_wrong_adler32_is_a_problem_in_each_of_its_bytes() {
        let raw = bytes(26, 3, 26);
        let stream = compress_to_vec_zlib(&raw, 6);
        let good = u32::from_be_bytes(stream[stream.len() - 4..].try_into().unwrap());
        for i in 1..=4 {
            let mut bad = stream.clone();
            let at = bad.len() - i;
            bad[at] ^= 0x01;
            let stored = u32::from_be_bytes(bad[bad.len() - 4..].try_into().unwrap());
            assert_eq!(
                check(&[bad], raw.len()),
                vec![format!(
                    "the zlib stream's Adler-32 is {stored:08x}, its data's is {good:08x}"
                )],
                "byte {i} from the end"
            );
        }
    }

    #[test]
    fn a_stream_that_does_not_end_is_a_problem() {
        let raw = bytes(26, 13, 2);
        let stream = compress_to_vec_zlib(&raw, 6);
        // Cut inside the checksum, at its start, and inside the deflate data.
        for cut in 1..stream.len() - 2 {
            let got = check(&[stream[..stream.len() - cut].to_vec()], raw.len());
            assert_eq!(got.len(), 1, "cut {cut}: {got:?}");
            assert!(
                got[0].starts_with("the zlib stream in IDAT does not end: "),
                "cut {cut}: {got:?}"
            );
        }
        // The two header bytes alone, and one of them.
        for keep in [1, 2] {
            let got = check(&[stream[..keep].to_vec()], raw.len());
            assert!(
                got.len() == 1 && got[0].starts_with("the zlib stream in IDAT does not end: "),
                "{keep} byte(s): {got:?}"
            );
        }
    }

    #[test]
    fn data_that_is_not_a_zlib_stream_is_a_problem() {
        let raw = bytes(26, 17, 2);
        let stream = compress_to_vec_zlib(&raw, 6);
        let not_a_stream = |data: Vec<u8>, what: &str| {
            let got = check(&[data], raw.len());
            assert_eq!(got.len(), 1, "{what}: {got:?}");
            assert!(
                got[0].starts_with("the IDAT data is not a zlib stream ("),
                "{what}: {got:?}"
            );
        };
        // A compression method other than deflate.
        let mut method = stream.clone();
        method[0] = 0x79;
        not_a_stream(method, "method 9");
        // A header whose check bits are wrong.
        let mut fcheck = stream.clone();
        fcheck[1] ^= 0x01;
        not_a_stream(fcheck, "FCHECK");
        // A preset dictionary (FDICT), which PNG does not admit: 0x78 0xbb
        // is a valid header with the bit set.
        let mut fdict = stream.clone();
        fdict[1] = 0xbb;
        not_a_stream(fdict, "FDICT");
        // The reserved block type (3) as the first block.
        not_a_stream(vec![0x78, 0x9c, 0x07, 0, 0, 0, 0, 0], "block type 3");
        // Raw deflate with no zlib wrapper, and plain text.
        not_a_stream(b"not compressed at all".to_vec(), "text");
    }

    #[test]
    fn no_idat_data_is_a_problem() {
        assert_eq!(check(&[], 26), vec!["no IDAT data"]);
        assert_eq!(check(&[Vec::new(), Vec::new()], 26), vec!["no IDAT data"]);
    }

    #[test]
    fn a_deflate_bomb_stops_at_the_expected_length() {
        // 64 MiB of zeros in about 64 KiB of stream: the pass stops one
        // piece past what it was told to expect and reads no further.
        let raw = vec![0u8; 64 << 20];
        let stream = compress_to_vec_zlib(&raw, 9);
        assert!(stream.len() < 1 << 17);
        assert_eq!(
            check(&[stream], 26),
            vec!["the IDAT data inflates to more than 26 bytes"]
        );
    }

    /// The same question asked of the inflater's one-call API: does `data`
    /// inflate, whole, to exactly `expected` bytes under a correct Adler-32?
    fn reference(data: &[u8], expected: usize) -> bool {
        use miniz_oxide::inflate::core::inflate_flags::{
            TINFL_FLAG_COMPUTE_ADLER32, TINFL_FLAG_PARSE_ZLIB_HEADER,
            TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        };
        use miniz_oxide::inflate::core::{decompress, DecompressorOxide};
        use miniz_oxide::inflate::TINFLStatus;
        let mut out = vec![0u8; expected + 1];
        let mut d = DecompressorOxide::new();
        let (status, read, wrote) = decompress(
            &mut d,
            data,
            &mut out,
            0,
            TINFL_FLAG_PARSE_ZLIB_HEADER
                | TINFL_FLAG_COMPUTE_ADLER32
                | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        status == TINFLStatus::Done && read == data.len() && wrote == expected
    }

    #[test]
    fn the_pass_agrees_with_a_one_call_inflate_on_altered_streams() {
        // Every single-bit change of a small stream, every truncation and
        // every one-byte insertion: the pass finds no problem exactly when
        // a one-call inflate of the whole data yields the expected bytes.
        let raw = bytes(60, 23, 9);
        let stream = compress_to_vec_zlib(&raw, 6);
        let mut cases: Vec<Vec<u8>> = Vec::new();
        for i in 0..stream.len() {
            for bit in 0..8 {
                let mut s = stream.clone();
                s[i] ^= 1 << bit;
                cases.push(s);
            }
            cases.push(stream[..i].to_vec());
            let mut s = stream.clone();
            s.insert(i, 0);
            cases.push(s);
        }
        let mut clean = 0;
        for (n, case) in cases.iter().enumerate() {
            let got = check(std::slice::from_ref(case), raw.len());
            let want = reference(case, raw.len());
            assert_eq!(got.is_empty(), want, "case {n}: {got:?}");
            // Cut in two anywhere, the answer is the same.
            for at in [1, case.len() / 2, case.len().saturating_sub(1)] {
                if at < case.len() {
                    let parts = split(case, &[at]);
                    assert_eq!(check(&parts, raw.len()), got, "case {n} cut at {at}");
                }
            }
            clean += usize::from(got.is_empty());
        }
        // A few changes do leave the stream exact (the unused bits of the
        // last deflate byte, for one): the encoding is not canonical, as
        // the module says. Most do not.
        assert!(clean * 10 < cases.len(), "{clean} of {}", cases.len());
    }

    #[test]
    fn a_reference_back_past_the_start_is_the_decoders_to_refuse() {
        // One fixed-Huffman block whose first symbol copies four bytes from
        // one byte back, before anything was written: RFC 1951 does not
        // admit it (section 3.2.3, a distance cannot refer past the
        // beginning of the output stream). The inflater used here reads
        // zeros there, so to this pass the stream is four zero bytes under
        // their own Adler-32, which is a 1 x 1 image. The module says the
        // `png` decoder refuses such a file, which is what makes a frame
        // with one fail rule 28. This holds that sentence to both crates.
        let stream = [0x78, 0x01, 0x03, 0x01, 0x00, 0x00, 0x04, 0x00, 0x01];
        let mut file = png_chunks::PNG_SIGNATURE.to_vec();
        file.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
        file.extend(chunk(b"IDAT", &stream));
        file.extend(chunk(b"IEND", b""));
        assert!(png_chunks::walk(&file).problems.is_empty());
        assert_eq!(
            problems(&file, rgb8_inflated_len(1, 1)),
            Vec::<String>::new()
        );

        let mut reader = png::Decoder::new(std::io::Cursor::new(&file[..]))
            .read_info()
            .unwrap();
        let mut pixels = [0u8; 3];
        let refused = reader.next_frame(&mut pixels).unwrap_err();
        assert!(
            refused.to_string().contains("DistanceTooFarBack"),
            "{refused}"
        );
    }

    #[test]
    fn what_the_png_encoder_writes_is_exactly_the_image() {
        // The frame writer's encoder, at sizes that take one row and many.
        for (w, h) in [(1u32, 1u32), (4, 2), (48, 32), (333, 211)] {
            let pixels = bytes((w * h * 3) as usize, w + h, 97);
            let mut file = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut file, w, h);
                enc.set_color(png::ColorType::Rgb);
                enc.set_depth(png::BitDepth::Eight);
                let mut writer = enc.write_header().unwrap();
                writer.write_image_data(&pixels).unwrap();
                writer.finish().unwrap();
            }
            let expected = u64::from(h) * (1 + 3 * u64::from(w));
            assert_eq!(problems(&file, expected), Vec::<String>::new(), "{w}x{h}");
            assert_eq!(
                problems(&file, expected + 1),
                vec![format!(
                    "the IDAT data inflates to {expected} bytes, not {}",
                    expected + 1
                )],
                "{w}x{h}"
            );
        }
    }
}
