# Fuzzing the parsers that eat bytes we didn't write

Every target here wraps a function that parses **input an attacker can
choose**. That is the whole selection rule: if the bytes come from a remote
service, a broker any LAN device can publish to, or a file on a card someone
else could have touched, it belongs in this directory. If the input only ever
comes from our own code, it doesn't — a fuzz target over trusted input burns
CI time and finds nothing.

The repo already had good *static* assurance (CodeQL across five languages,
`cargo-audit`, `cargo-deny`, the firmware route-auth lint). This is the first
piece of **dynamic** assurance: nothing else in CI runs the parsers against
input designed to break them.

## The targets, and why each one is here

| Target | Parses | Who controls the bytes |
|---|---|---|
| `tsa_parse_response` | RFC-3161 `TimeStampResp`, via the **hand-rolled DER reader** in `src/tsa.rs` | A remote TSA, or anyone who can MITM it. Hand-written DER over network bytes is the highest-risk parser in the tree. |
| `tsa_parse_token` | The `ContentInfo` token and its imprint | Same, one layer in |
| `ots_parse` | OpenTimestamps `.ots` proofs (`Proof::parse`) and bare calendar bodies (`parse_timestamp`), via the **hand-rolled codec** in `src/ots.rs`; asserts that canonical re-serialization is a fixed point | A public calendar, anyone who can MITM it, or a tampered `ots_anchors` row read by `witnessd` at boot. Seeds: the `opentimestamps` crate's two real proofs, the synthetic genesis proof and a derived upgrade body |
| `vault_envelope_decode` | The sealed-vault binary container (`src/vault/format.rs`) | Whoever last held the SD card — precisely the adversary the vault exists for |
| `vault_decode_aad` | The vault's additional-authenticated-data header | Same |
| `custody_share_decode` | A threshold-custody share file (`SHR1`, text and binary forms), then its embedded `MKC1` copy's header (`src/vault/custody/share.rs`); asserts the file re-encodes to its own bytes | Whoever handed a holder the file — a dealer, a courier, the drawer it sat in |
| `custody_container_decode` | The `MKC1` custody container's public header, bounds only, no key (`src/vault/custody/container.rs`); asserts the header re-encodes to its own bytes | Anyone who can write the vault directory or a share's container copy |
| `custody_recipient_decode` | A holder's recipient public file (JSON, 8 KiB cap) and a recipient key file's `TEK1` header, whose Argon2id parameters are refused before any KDF (`src/vault/custody/recipient.rs`) | Anyone who can hand the operator a recipient file, or a holder a key file |
| `frigate_event` | Frigate MQTT event/review payloads | **Any device on the LAN** that can publish to the broker topic |
| `canonical_json` | JSON → canonical byte form (`src/canonical_json.rs`) | Anything that reaches a signing path — see the property note below |
| `event_payload` | Module-runtime candidate events | Adapter/module output, i.e. third-party code |
| `api_read_request` | One Event API HTTP request, via the **hand-rolled request reader** in `src/api/mod.rs` (`read_request`), plus the token extractors and the body accessor that run on it before any credential is checked | A local process on the default loopback bind; **any host on the LAN** once the port is published for pairing or a Witness Wall |
| `webhook_request` | One whole webhook connection (`handle_connection` in `src/adapter/webhook.rs`): request line, headers, auth, body, routing | Anything that can open a TCP connection to the webhook listener — the ingress built for devices we did not write |
| `png_chunk_walk` | A PNG's chunk layer, via the **hand-rolled walker** in `src/png_chunks.rs` (`walk`, and `image_chunks_only`, the metadata strip); asserts every chunk lies inside the input, back to back, re-emits the input, and that a CRC verdict is the CRC's | Whoever hands a verifier a disclosed frame (`c2pa_profile check --png`): the PNG is read before the C2PA reader runs. Seeds: the frame fixture, a plain 2x2 PNG, one with a text chunk, a truncated frame |
| `frame_png_structure` | What profile rules 11 and 26 and the layout half of rule 25 read from a frame's PNG (`frame_structure`, `manifest_store`, `sha256_outside`); asserts the manifest store it hands the reader lies inside one whole `caBX` chunk. The other half of rule 25, the strict read of the image data (`src/png_idat.rs`), has no target yet (sweep A170) | Same |

## Some targets check more than "it didn't crash"

Absence of a panic is a weak property. Where a stronger one exists, the target
asserts it:

- **`canonical_json` asserts determinism and stability.** Canonicalization sits
  under signatures, so a canonicalizer that emits two different byte strings
  for the same value — or one that changes the value on a round trip — is a
  signature-correctness bug, not a crash. Two structurally equal inputs must
  canonicalize identically, and the output must re-parse to an equal value.
  This class of bug is invisible to a crash-only fuzzer and is exactly the kind
  that turns into "attacker gets a valid signature over a different meaning."
- **The three `custody_*` targets assert re-encode stability too**, and keep
  their checks in the crate (`src/vault/custody/fuzz.rs`, public only under
  `--cfg fuzzing`), where `cargo test` replays the committed seeds and a
  sweep of their truncations and byte edits on every run.
- **`vault_envelope_decode` asserts re-encode stability.** Anything that
  decodes must re-encode to bytes that decode the same way again. A decoder
  that accepts a container it cannot faithfully reproduce is one that disagrees
  with its own writer.
- **`api_read_request` asserts the reader's bounds.** A request body is never
  buffered past the drain bound, and a body a route would accept is exactly
  its declared `Content-Length` — the header/body boundary is where a
  hand-written HTTP reader goes wrong.
- **`webhook_request` asserts what gets forwarded.** With no authentication,
  a forwarded message respects the listener's body bound and carries a path
  without its query string. Under replay-protected HMAC the fuzzer does not
  hold the secret, so nothing may be forwarded at all: a forwarded message
  there is an authentication bypass, not a parse quirk.

- **The two PNG targets assert the walker's bounds**, and keep their checks
  in the crate (`png_chunks::fuzz`, public only under `--cfg fuzzing`):
  chunks lie inside the input and back to back, they re-emit the input, a
  CRC verdict is the CRC's, the metadata strip leaves image chunks only,
  and a manifest store handed to the C2PA reader lies inside one whole
  `caBX` chunk. `cargo test --features c2pa-export` replays the committed
  seeds against the same checks.

The two HTTP targets call entry points (`api::fuzz_read_request`,
`adapter::webhook::fuzz_handle_connection`) that exist only under
`--cfg fuzzing`, the same gate `vault::format` uses, so no shipped build
exposes a parser entry point. The fuzz crate enables the kernel's
`adapter-webhook` feature for the second one.

## Running them

```sh
sudo apt-get install libseccomp-dev   # or the equivalent — see below
cargo install cargo-fuzz              # once
rustup toolchain install nightly      # libFuzzer needs nightly

cargo +nightly fuzz list
cargo +nightly fuzz run tsa_parse_response
cargo +nightly fuzz run tsa_parse_response -- -max_total_time=60   # what CI does
```

Without nightly, `RUSTFLAGS="--cfg fuzzing" cargo build --manifest-path
fuzz/Cargo.toml` still proves every target compiles and links on stable (a
plain `cargo build` there fails, because the `--cfg fuzzing` entry points are
absent), and a built target replays files: `fuzz/target/debug/<target>
fuzz/seeds/<target>/*`. That is a compile-and-replay check only — there is
no coverage feedback without the nightly instrumentation.

**If the link step fails with `unable to find library -lseccomp`**, that's the
missing `libseccomp-dev` above — the kernel links libseccomp on Linux for
`witnessd`'s syscall filter, so every target compiles happily and then dies at
the very last step. Nothing is wrong with the targets.

`fuzz/seeds/<target>/` holds committed starting inputs — real DER, a real
vault header, a real Frigate payload, real HTTP requests. Seeds matter more than fuzzer time here:
a structured format like DER is nearly unreachable from random bytes, so
without a valid seed the fuzzer spends its whole budget failing the first
length check and reports a confident green having tested almost nothing.

## When a target finds something

`cargo-fuzz` writes the input to `fuzz/artifacts/<target>/`. Commit it to
`fuzz/seeds/<target>/` as a regression seed in the same PR as the fix — CI
replays every seed on every run, so a fixed bug stays fixed.

## CI

`.github/workflows/fuzz.yml` runs each target for a bounded time on a schedule
and on changes to the parsers, and replays the committed seed corpus on every
PR. The PR-time job is the fast one: it is a regression gate, not a hunt.

The nightly hunt gives every target the same minutes (five, or the dispatch
input), so **a new target adds its minutes to that job**, which has a fixed
limit and never runs on a pull request. Its fuzz step does the sum before it
fuzzes anything and refuses a run the limit cannot hold, and
`.github/scripts/test_fuzz_hunt_budget.py` runs that step's script against the
`[[bin]]` list in `fuzz/Cargo.toml` on the pull request that adds the target.
When that test fails, the list has outgrown one target at a time: fuzz several
at once in `fuzz.yml` (backlog CI40) instead of raising the limit, which is
already the most the CI policy gives a job.
