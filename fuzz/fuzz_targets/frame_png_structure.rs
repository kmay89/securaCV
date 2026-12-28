#![no_main]
//! Fuzz the disclosed-frame structure check (`frame_structure`,
//! `manifest_store` and `sha256_outside` in `src/png_chunks.rs`): what
//! rules 11, 25 and 26 of the witness-manifest profile read from a frame's
//! PNG (spec/c2pa_witness_profile_v1.md §13).
//!
//! Beyond not panicking: a manifest chunk it names is a whole `caBX` chunk
//! of the input, the manifest store it hands the C2PA reader lies inside
//! that chunk, the hash outside it is defined, and a file it finds no
//! problem in has exactly the frame's chunk order.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    witness_kernel::png_chunks::fuzz::check_frame_structure(data);
});
