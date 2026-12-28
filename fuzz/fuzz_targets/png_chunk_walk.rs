#![no_main]
//! Fuzz the PNG chunk walker (`walk` and `image_chunks_only` in
//! `src/png_chunks.rs`).
//!
//! `c2pa_profile check --png` reads a disclosed frame someone handed it, so
//! every byte of the PNG is chosen by whoever wrote the file, and the walker
//! runs on them before the C2PA reader does. Beyond not panicking, the
//! entry point asserts the walker's own bounds: every chunk lies inside the
//! input, back to back from the signature; the consumed count is where the
//! last chunk ends; the chunks re-emit the input's prefix byte for byte; a
//! CRC verdict is the CRC's; and the metadata strip keeps image chunks only.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    witness_kernel::png_chunks::fuzz::check_walk(data);
});
