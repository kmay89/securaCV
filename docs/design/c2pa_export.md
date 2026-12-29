# C2PA Content Credentials for export bundles — design

Status: **Implemented (v1), now written to the frozen witness-manifest
profile v1** — shipped behind the `c2pa-export` cargo feature
(`src/c2pa_export.rs`, `export_events --c2pa`, `export_verify --c2pa-manifest`;
the profile checker `src/c2pa_profile.rs` and the `c2pa_profile` binary). The
normative profile is [`spec/c2pa_witness_profile_v1.md`](../../spec/c2pa_witness_profile_v1.md),
now at revision 2: revision 1 admits one RFC 3161 time stamp (§2.8), and
revision 2 adds the disclosed-frame kind, a manifest embedded in the PNG of
a frame released under a quorum (`break_glass unseal --c2pa-png`, behind the
`c2pa-media` feature; §2.9).
Intended Status: Informative (architecture decision record)
Last Updated: 2026-12-28

> One sentence: when you export a witness bundle, SecuraCV can now also sign
> an **industry-standard C2PA Content Credentials manifest** over the exact
> bundle bytes, so a court clerk, newsroom, or insurance adjuster can verify
> the artifact with *any* Content Credentials tool — without installing
> SecuraCV, and without SecuraCV giving up an inch of its own trust model.

## 1. Why

The evidence world is converging on C2PA. ONVIF and the C2PA have announced a
collaboration on signed surveillance video; Sony ships C2PA camcorders; the
Pixel 10 and Galaxy S25 sign every capture; US courts are actively debating
authentication standards for digital video (proposed FRE 707); the NY Stop
Deepfakes Act mandates C2PA-conformant provenance. Our strategy docs have
carried "C2PA / Content-Credentials interop" as a roadmap item for a while
(`docs/review/02-roadmap.md`, strategy §7.1) with the observation that the
export envelope + dual-verifier design is "already 80% of a C2PA-interoperable
story." This RFC is the remaining 20%.

What C2PA buys us is **verification without our software**. What it must NOT
do is replace the witness chain: a C2PA manifest signs an *asset*; it cannot
prove a *timeline* (that no events were deleted, that the record is
continuous, that a disclosure was receipted). The hash-chained, Ed25519-signed
log remains the root of trust (Principle 4: evidence verifiable without
ERRERlabs — or any third party). C2PA is the diplomatic passport; the chain
is the birth certificate.

## 2. Shape of the integration

### 2.1 Sidecar manifest, exact bytes

An export bundle is a JSON file, not a C2PA-supported media container, so the
manifest is a **sidecar** (`<bundle>.c2pa`, raw JUMBF): its `c2pa.hash.data`
hard-binding covers the **entire bundle file, no exclusions**. The bundle
bytes are identical with or without C2PA — old verifiers, scripts, and
receipts are unaffected, and the witness receipt's `artifact_hash` and the
C2PA data-hash commit to the same bytes.

### 2.2 Keys: derived, domain-separated, never stored

Both C2PA keys derive from the device key seed via HKDF-SHA256 with
versioned domain separation (`securacv:c2pa:signing:v1`,
`securacv:c2pa:ca:v1`), using the device identity key as input keying
material. Consequences:

- No new key material to provision, back up, or leak — same custody story as
  every other kernel key.
- The C2PA keys are cryptographically independent of the chain-signing key
  (domain separation), so cross-protocol signature confusion is impossible.
- Rotating the device seed rotates the C2PA credential with it.

### 2.3 A reproducible device-local credential chain

The C2PA certificate profile requires an X.509 chain; ours is generated
locally: a **device CA** (self-signed, CA=true, pathlen 0) issues a
**signing leaf** (CA=false, `digitalSignature`, `emailProtection` EKU, AKI —
exactly the profile shape the CAI validator enforces). The chain is
**byte-reproducible from the seed**: fixed validity window, serials derived
from the key, deterministic Ed25519 signatures. There is no cert store and
nothing to lose — `export_verify` can re-derive the trust anchor from the
seed at any time, and `export_events --c2pa-anchor-out` writes a convenience
PEM copy for handing to third parties.

### 2.4 Trust model: sovereign anchor, honest about the public list

We deliberately do **not** join a public CA hierarchy in v1:

- **Verifier holds the device CA (or the seed)** → validation reports
  `Trusted`. This is the local/court workflow: the owner hands over
  `device_ca.pem` alongside the export, or the verifier derives it.
- **Verifier uses only the public C2PA trust list** → the manifest validates
  as *well-formed and unmodified* but *signer not on the trust list*. That is
  the honest statement of what a self-sovereign device can claim, and it
  still proves integrity + key continuity across exports.
- A future paid attestation tier (strategy §7.1) can add a CA-issued
  credential *next to* the device chain without changing this design.

### 2.5 The witness assertion — two seals, cross-bound

Each manifest carries a custom assertion embedding the signed export-receipt
entry hash, the receipt's artifact hash, the device verifying key, the
authorization mode (`self_export` / `break_glass`), ruleset id, and kernel
version. Since the profile (§2.7) it is `org.securacv.witness_v2`, which
keeps those six fields unchanged and adds the profile id, the
`ruleset_hash`, the derived instance id, the device CA's SHA-256 and the
device-CA binding. `export_verify --c2pa-manifest` enforces the
cross-binding strictly:

1. The manifest must validate to **`Trusted`** against the supplied anchor —
   a well-formed manifest signed by any other credential is rejected as
   `TAMPER`, not reported as "valid but unanchored".
2. The binding must name **exactly** the receipt entry embedded in this
   bundle (identity, not mere membership in the verified chain — a trusted
   manifest naming any *other* verified receipt is a graft and fails), and
   the artifact hash must match what that receipt committed to.
3. Sidecar verification requires a full `ExportBundle` file; legacy bare
   artifacts (which predate C2PA and never had sidecars) are rejected with
   a clear error.
4. A manifest carrying the v2 binding must pass every profile rule
   (`TAMPER` otherwise); a sidecar written before the profile carries the
   v1 `org.securacv.witness` assertion, still verifies through steps 1–3,
   and the output says it predates the profile.

A forged-but-internally-valid manifest therefore cannot be grafted onto a
different device's export, and a replayed manifest cannot vouch for a
bundle its receipt never covered.

### 2.6 Offline by default (Principle 2)

The `c2pa` crate is built with `default-features = false` +
`rust_native_crypto`: **no OpenSSL and no HTTP backend compiled into it**.
Signing and verifying are pure local computation, and an export contacts
no one. The one exception is opt-in per export: `--c2pa-tsa NAME` asks a
TSA the anchor policy names to time-stamp the claim signature, through the
kernel's own RFC 3161 client (the `tsa` feature, the client that time-stamps
the chain), never through the crate (§2.8). Without the flag, or in a build
without `tsa`, nothing leaves the hub.

### 2.7 The witness-manifest profile v1 (item 6 CC1)

Every manifest `export_events --c2pa` writes follows
[`spec/c2pa_witness_profile_v1.md`](../../spec/c2pa_witness_profile_v1.md):
24 numbered rules, each with a stable failure name. In short: one v2 claim,
Ed25519 under the two-certificate device chain; a **device-CA binding**, in
which the witness chain's own key signs the CA's SHA-256, so a verifier
holding the chain's key recognizes the CA (it checks the binding under the
key it holds, never under the key a manifest names for itself); exactly one
whole-file `c2pa.hash.data`;
`c2pa.created` carrying the `ruleset_hash`; typed declared redactions
(`c2pa.redacted`, a closed reason set, a region map); at most one ingredient,
by claim-signature hash only; a **derived instance id** (a hash of the
receipt and the bundle bytes, so the same disclosure always gets the same
id) and a fixed title. Nothing else in the signed content: no EXIF/GPS, no
thumbnails, no soft bindings, no time-stamp assertion, and no time field or
date-time off a 10-minute boundary. (Revision 1 of the profile, CC3, admits
one RFC 3161 token *beside* that content, in the claim signature's unsigned
header or in a detached file; §2.8. The signed content did not change.
Revision 2, CC4, adds a second manifest kind, the disclosed frame, with
rules 25 to 29 and seven widened rules that apply to a frame only; §2.9. An
export is checked by rules 1 to 24 exactly as before, and its report still
says revision 1.)

The writer checks its own output and refuses to return a manifest that
fails a rule. `c2pa_profile check` is the standalone checker (exit 1 on any
failure, or on a manifest the reader cannot read; rule 6 reads "not
anchored" without an anchor and rule 5 "not pinned" without a device key,
and neither is a failure). `export_verify --c2pa-manifest` holds rule 5 to
the lineage key the bundle's own receipt verified under, so a profile
sidecar from another device is refused even when it arrives with its own
anchor, and so is one signed under a key the device had already retired at
that export. A sidecar written before the profile has no such binding: it
is read as before, the run says the profile was not checked, and it is
trusted exactly as far as its anchor is.
`export_events --c2pa` runs the check once before it exports, over stand-in
bytes, so a flag the profile does not admit costs no receipt. The checker
reads what the `c2pa` reader reports; what that leaves out (bytes the claim
signature does not cover, a time written another way) is listed at the top
of the spec. The committed fixture
(`spec/fixtures/c2pa_witness_profile_v1/`) is re-checked in CI by the Rust
writer and by a stdlib-only Python walk of the JUMBF and CBOR. The rules
were written against the C2PA specification as the `c2pa` crate 0.92.10
implements it (it reports 2.4.0); the specification text was not fetched.

**Stock-validator interop (item 6 CC2).** One stock validator reads the
fixture on a schedule: `.github/workflows/c2pa-interop.yml` builds the C2PA
project's own `c2patool` from source at a pinned release (`cargo install
c2patool --locked`, 0.29.1; it links the `c2pa` crate's openssl crypto
backend, not the `rust_native_crypto` one the kernel signs with) and runs it
three ways over `bundle.json` with `--external-manifest manifest.c2pa`: with
the device CA as its only trust anchor (`trust --trust_anchors`), the same
with `-d` (the claim as stored), and with no trust material at all.
`scripts/c2pa_interop.py` reduces each display to the validation state, the
`validation_status` codes, the claim generator, the title, the instance id,
the assertion labels, the signer, and the names of the fields each object it
reads from carries (so a field it does not read, a signing time for one, is
a difference the day a display shows it), and fails when any of them differs
from the committed record (`spec/fixtures/c2pa_witness_profile_v1/interop_c2patool.json`,
the reduction of the raw displays committed beside it in
`interop_c2patool/`). What it cannot read does not pass as a match: a
status, assertion or generator entry that is not an object is kept as text,
and a display of another shape is recorded as unreadable, so each differs
from the record; and a run's raw captures are saved before anything reads
them. It also sets the anchored display beside our own
checker's reading of the same manifest (`view.json`): any failure code one
reports and the other does not, and whether the stock tool decodes
`org.securacv.witness_v2` and `c2pa.actions.v2` to the same values. The
anchor is not committed: it is the CA certificate in `view.json`'s chain,
which `c2pa_profile fixture --check` holds to the published test seed, and
the script checks its SHA-256 against the `device_ca_sha256` the signed
witness assertion carries.

What it shows, and what it does not:

- It shows how one tool, at one version, displays one fixture manifest. It
  does not show that any other validator accepts a profile manifest, and
  "Trusted" there means only that the tool chained the Ed25519 signature to
  the anchor we handed it.
- **The record is c2patool's own display.** It was first written, before
  `c2patool` had run here, from the `c2pa` crate's own `Reader` output for
  the same three reads (the library `c2patool` wraps), and marked
  unconfirmed. The job's first run, `c2patool` 0.29.1 (built on `c2pa`
  0.92.8 and the openssl backend, reading `bundle.json` as format `json`),
  displayed exactly that: *Trusted* with no failure code when anchored and
  *Valid* with `signingCredential.untrusted` when not, nothing our checker
  does not report and nothing it reports that the tool does not. Those
  captures are now the committed record (`"confirmed": true`). The job
  prints its captures into its log as well as uploading them, so a later
  run's display can be read and committed without fetching the artifact.
  `confirmed` says only that `version.txt` names the pinned tool: the script
  cannot tell where a capture came from. What stands behind the committed
  captures is the job, which runs the tool every week, and on a pull request
  that touches them, and fails on any difference.
- In its default display, `c2patool` lists `c2pa.actions.v2` and
  `org.securacv.witness_v2` but not the hard binding `c2pa.hash.data`, which
  it reports through `assertion.dataHash.match`; the detailed display lists
  all three. The record keeps that difference rather than hiding it.
- The job is never a required check: an upstream release that changes a
  display must not block a merge, so a divergence is a red scheduled run to
  read, not a gate.

Decisions recorded in the build:

- The assertion label is `org.securacv.witness_v2`, not `….witness.v2`:
  the crate reads a trailing `.vN` as the C2PA version suffix and writes the
  box label without it.
- The instance id has the UUID version-4 shape because the crate requires
  it of a caller-chosen manifest label; it is derived, not random, and the
  spec says so.
- The manifest bytes are not reproducible (the crate salts every assertion
  box), so the fixture pins the manifest as the rules read it, not its bytes.
- `export_events` declares no redaction (an event export removes nothing
  after the fact) and no ingredient (it has no sealed original); the shapes
  are frozen and checked now, and their first writers are CC5 and CC4.
  CC4 could not write the frozen ingredient shape (claim-signature hash
  only): the `c2pa` crate links an action to an ingredient only through a
  builder ingredient, and writes a claim-signature hash only for one whose
  manifest is loaded. A frame's parent is named by a derived instance id
  instead (§2.9), and rule 23 admits that form for a frame only.

### 2.8 The RFC 3161 time stamp (item 6 CC3; profile revision 1)

A time stamp adds one fact a verifier cannot get from the manifest alone: a
third party signed a digest covering the claim signature (or the sidecar)
at its `genTime`, by its own clock, so those bytes existed no later than
that. The device clock is the one the rest of the manifest trusts; a TSA's
is not the device's. Profile revision 1 (spec §12) admits it, and the
decisions behind its shape are these.

**Placement: on the claim signature, through the kernel's TSA client.** The
token is the C2PA v2 countersignature: an RFC 3161 `TimeStampToken` over
SHA-256 of the COSE `CounterSignature` structure of the claim signature,
stored in the COSE unprotected header as `sigTst2` (`{"tstTokens": [{"val":
…}]}`). It is the form the `c2pa` crate itself writes and reads: the crate's
reader, the one the checker reads through, takes it with no extension and
reports the manifest *Trusted* with or without it (no stock validator has
been run on a stamped manifest; see the fixture, below). It is outside the
claim signature's signed bytes, so the claim, every assertion and the
witness binding are byte for byte what an unstamped export would sign. The
request does not go through the crate's TSA path (an unpinned URL, an HTTP
client it would have to compile in): a `StampingSigner` wraps the device
signer, and when the crate hands it the countersignature bytes it calls the
kernel's own client
(`tsa::build_request`, `fetch_timestamp`, a fresh nonce), aimed at an entry
of the anchor policy `log_anchor` already uses (`--c2pa-tsa NAME
--c2pa-tsa-policy FILE`: its `url`, `allow_http`, `ca` and `cert_sha256`
pins). The reply is held to the digest, the nonce and the pins before the
crate sees it, and the finished manifest is checked by the profile checker
against that entry's CA; anything short of a pass and the writer refuses
the token. `export_events` then writes the sidecar without one and says
how to get a detached one: the receipt is already in the log, and the
token is never worth the sidecar.

**Rule numbers.** Rule 15 keeps its number and its failure name
(`countersignature_absent`) and widens to "at most one time stamp, and only
the RFC 3161 token on the claim signature or detached; never a
`c2pa.time-stamp` assertion". Rule 24, `time_stamp_checked`, is appended:
it holds a present token to the bytes it must cover, its TSA signature, a
`genTime` between 2026-01-01T00:00:00Z (the fixed `notBefore` of every
device credential) and the checker's clock plus 600 s, and, with a TSA
anchor (`--tsa-anchor`, `--c2pa-tsa-anchor`), a chain to it under the
timestamping profile. Without an anchor it reads "time stamp present, TSA
not anchored": checked, not pinned, not a failure. Rule numbers never move.
No token passes rule 24: the profile does not require one.

**Versioning: a revision of v1, not v1.1.** The binding's `profile` field
is signed content; a token changes no signed content, so an identifier that
changed with it would describe something the signature never saw. Every
manifest that conformed before still conforms (it carries no token), an
older checker fails closed on a stamped one (its rule 15), and `v2` is
reserved for CAWG co-signing. The report carries `"revision": 1`, and the
spec's §11 now says which changes take a new identifier.

**Two readers, two jobs.** The token's facts (`genTime`, imprint, serial,
the TSA signer's SHA-256 and common name) come from the kernel's own DER
reader, the one `log_anchor` uses; the CMS signature and the chain to the
TSA anchor are checked by the `c2pa` crate's RFC 3161 verifier, under a
trust policy that holds only the supplied TSA anchor. The kernel's reader
does not validate CMS, so the trust question goes to code that does,
without a subprocess.

**The offline flow: a detached token over the sidecar bytes.** An export
with no network stays one: no token, and a sidecar inside the profile. To
time-stamp it later, from any machine, a request is made over SHA-256 of
the exact `.c2pa` file (`c2pa_profile time-stamp-query --manifest M`, or
`log_anchor query --file M`, or `openssl ts -query -data M -sha256 -cert
-no_nonce`: the same bytes), submitted to any TSA, and the reply kept as
`<sidecar>.tsr`. The checkers read it beside the sidecar (`--time-stamp`,
`--c2pa-time-stamp`). It is the simplest design that is honest: nothing in
the sidecar changes, so no key is needed and the device's signature is not
touched, and the token covers every byte of the file, the unsigned `pad`
included. Folding it into `sigTst2` afterwards was not chosen: the token
would then cover the signature but not the file, and writing it means
rewriting the sidecar. A manifest with one embedded and one detached is
two time stamps (rule 15).

**The time-stamp line.** `c2pa_profile check` and `export_verify
--c2pa-manifest` print one line: `time stamp: none (…)`, or the `genTime`,
the TSA's name and signer-certificate prefix, where the token sits, and
"checked against the pinned TSA certificate" or "TSA not anchored". A TSA
signs with RSA or ECDSA over X.509; "verified" stays Ed25519 under a pinned
key.

**What it discloses.** `genTime` is the time of disclosure to the second,
not of any event; the bundle's own times stay 10-minute buckets, and rule
21 still binds the assertions. Asking at export also tells the TSA that
something was signed then: `log_anchor anchor-all` sends a constant number
of requests per run, while an export-time request is tied to an export.
Hence opt-in per export, and the detached flow, whose request can leave
with the scheduled anchoring run or from another machine.

**The fixture.** The time-stamped case has its own fixture,
`spec/fixtures/c2pa_witness_profile_v1_time_stamp/`, so the CC1 manifest,
view and interop record stay byte-identical (the CC1 `report.json` gained
rule 24 and the `revision` field). A token carries the TSA's clock, so this
fixture is checked for reading, not re-signed: `c2pa_profile fixture
--check` holds its committed manifest and detached token to their committed
view and reports, without `openssl`. It is written by an ignored test with a
local TSA, whose certificates were issued for two days. That is not a
deadline on the fixture: rule 24 reads a TSA's certificates at the token's
`genTime`, not at the time of checking, and a test holds it to that on a
committed token whose TSA certificates lasted two minutes
(`tests/fixtures/c2pa_time_stamp_expired_tsa/`). No stock validator has read
the fixture yet; the interop job's record is still the unstamped manifest's.

**On a disclosed frame** (§2.9) the token is the same countersignature on
the claim signature, read from the manifest chunk inside the PNG. The
detached flow is not admitted for a frame: the checker refuses a detached
token on one, because the sidecar bytes it would cover do not exist apart
from the image. `break_glass unseal --c2pa-png` asks no TSA (an unseal stays
offline); the time-stamped renderer is a library call, tested against a
local TSA.

### 2.9 Disclosed frames (item 6 CC4; profile revision 2)

A **disclosed frame** is a raw frame the vault released under a quorum:
`break_glass unseal` redeemed a token the trustees approved, the vault
decrypted the envelope, and the device recorded a signed `Unsealed` row
before the cleartext was written (spec/quorum_unseal_v2.md). `break_glass
unseal --c2pa-png` also writes `<envelope>.png`: that cleartext as a
lossless PNG with a C2PA manifest embedded in it, signed by the same
device-derived chain as the export sidecars. Spec §13 is the normative
text; these are the decisions behind it.

**Where it is wired, and what it reads.** The unseal that really releases
raw bytes is `break_glass unseal` (`cmd_unseal` in
`src/break_glass/cli.rs`); `--c2pa-png` is a flag of that command, not a new
tool. It renders what the authorized release already wrote: it reads back
`<envelope>.raw`, holds it to the SHA-256 the release recorded, and renders
that. No getter, `Clone` or `AsRef` was added to `RawFrame`; the only way to
raw bytes is still `RawFrame::export_for_vault` behind a `BreakGlassToken`
(Invariants I and V). The vault seals bytes: it stores no frame size and no
pixel format. `--c2pa-png` reads the released bytes as tightly packed RGB24,
and `--frame-width` and `--frame-height` name the size. Both checks on that
size run before the token is spent: a size the renderer refuses spends
nothing, and neither does one whose byte count is not the number of bytes
the envelope holds. The vault reads that number from the envelope file
(`Vault::sealed_plaintext_len`: the stored ciphertext's length, with no
token and nothing decrypted), so a mistyped width costs a retry and not a
trustee ceremony. Two sizes of the same area (640 x 480 and 480 x 640) pass
both checks; nothing sealed says which is right, and the PNG shows the one
that was named.

The PNG is written after the release, as a stage of its own (`Write frame
PNG`, after `Unseal envelope` has closed as done). The released file's
length and SHA-256 are held again there; a failure leaves the unseal
standing, writes no PNG, and says so, without reading as an unseal that
failed. A file already at `<envelope>.png` is taken to be an earlier
unseal's frame and goes with that disclosure: every unseal, in every build
and with or without the flag, moves it aside before the burn, restores it
if nothing is released and deletes it once a new release succeeds (a
directory there refuses the unseal). `docs/handoff_sidecars.md` has the
order and every message.

**The renderer** (`src/c2pa_media.rs`, feature `c2pa-media`, which implies
`c2pa-export`) encodes with the pure-Rust `png` crate. The lock gains no
package (`png` and its `fdeflate` were in it through `image`), but a
`c2pa-media` build compiles those two, which a `c2pa-export` build does
not. The PNG holds `IHDR`, `IDAT`
and `IEND`, 8-bit RGB, not interlaced; the bytes are re-walked and anything
else is dropped before the manifest is embedded. Nothing is computed about
the content: the pixels are encoded and hashed, never detected, classified
or recognized (Invariant II). The crate's `Builder::save_to_stream` inserts
the manifest as one `caBX` chunk after `IHDR` and writes a `c2pa.hash.data`
whose one exclusion is that chunk. The renderer then runs the checker on
its own output (anchored on its own CA, held to its own device key) and
returns no PNG that fails a rule.

**The parent, and how it binds to the receipt chain.** The parent is the
sealed original as the device recorded its release. It has no C2PA manifest
of its own, so the ingredient is manifest-less: `{relationship: parentOf,
instanceID: "xmp.iid:<uuid>"}`, the uuid derived from the `Unsealed` row's
entry hash (domain `securacv:c2pa:sealed-parent:v1`). The witness binding
names the same row in full: `receipt_entry_hash` is the `Unsealed` row's
entry hash, `artifact_hash` is the row's salted plaintext commitment (the
salt is in the handoff sidecar beside `<envelope>.raw`), and `auth_mode` is
`break_glass`. So a reader holding the chain can walk from the frame to the
unseal record, from there to the redemption and the grant, and open the
commitment with the sidecar's salt to the `.raw` file whose SHA-256 the
frame assertion declares. Rule 29 holds the ingredient's id to the bound
`receipt_entry_hash`, so a frame cannot name one unseal in its binding and
another as its parent, and holds the first action's reference to that
ingredient to exactly a `url` and a `hash`, the hash being the claim's own
for the same assertion.

That walk is the reader's, and no tool makes it yet. `c2pa_profile check
--png` reads the PNG alone: it holds the binding to its shape and the
parent's id to the binding, and does not read the ledger, so it does not
show that the `Unsealed` row exists or that the commitment opens to these
pixels (spec §13, "What the frame rules do not show"; backlog A168).

**The action.** `c2pa.created` would say the frame began here; it did not.
It was captured, sealed, and opened. `c2pa.placed` is for a component
composited into something else. The frame's first action is `c2pa.opened`
on the parent ingredient, carrying the `ruleset_hash` as the export's
`c2pa.created` does, then `c2pa.converted` once: the vault's RGB24 form
re-encoded as PNG, losslessly. `c2pa.redacted` stays admitted after them,
for CC5. Rule 18's closed set now lists the frame's two actions, for a
frame only.

**The frame assertion.** `org.securacv.disclosed_frame_v1` declares
`format` (`image/png`), `pixel_format` (`rgb24`), `width`, `height` and
`frame_sha256` (the SHA-256 of the RGB24 pixels, the same bytes as the
`.raw` file and its handoff sidecar's `file.sha256`). Rule 27 holds it to
the PNG header; rule 28 decodes the pixels, under a size limit checked from
the header before the pixel buffer is allocated, and holds their hash to
it.

**The instance id** is derived from the `Unsealed` row's entry hash and the
pixels' SHA-256 (domain `securacv:c2pa:frame-instance-id:v1`), not from the
data hash as an export's is: the hash over the PNG is not known until the
manifest is embedded in it. The title is fixed, "SecuraCV disclosed frame".

**Time.** Rule 21 is unchanged: no time field, no date-time off a 10-minute
boundary, and no `tIME` chunk either (rule 26). A frame takes the CC3 token
on its claim signature (§2.8).

**Revision 2 of v1, not a new identifier.** Spec §11 reserves a new
identifier for a change that would make a conforming manifest fail, or make
a checker of an earlier revision accept what this one refuses. The frame
kind is new manifests on a new asset type: every manifest that conformed
before still conforms, an export's report is byte-identical (rules 1 to 24,
`"revision": 1`, no `kind` field), and an older checker given a frame fails
it closed (it reads no PNG, and the frame's title, hard binding, frame
assertion, first action and ingredient are each outside its rules 8, 11,
16, 17 and 23). v2 stays reserved for the CAWG identity
assertion. The report's `revision` became "the revision whose rules applied
to this kind", which is why an export still reads 1 and a frame 2.

**The checker** reads the PNG before the C2PA reader does, through a
bounded chunk walker (`src/png_chunks.rs`: every length checked against the
input, nothing allocated in proportion to a length field, at most 4096
chunks). Rule 25 holds the layout (`IHDR`, one `caBX` directly after it,
`IDAT`..., `IEND`, every CRC, nothing after `IEND`, 8-bit RGB, not
interlaced); rule 26 refuses any other chunk, which is where a text, time,
EXIF, color-profile or physical-size chunk would hide.

Rule 25 also reads the image data itself, because the decoder rule 28 uses
does not. The `png` crate stops once it has the image: it reads the same
pixels from a file with bytes after the end of the zlib stream, a further
junk `IDAT` chunk, an extra row or a wrong Adler-32 (`src/png_idat.rs`
states what was observed, and the frame tests sign one file of each kind
and see rule 28 pass it). Each is room under the hard binding that no other
rule reads. So a second, strict pass inflates the joined `IDAT` data with
`miniz_oxide` (already compiled under `c2pa-export`; now a direct
dependency of `c2pa-media`) through a fixed 64 KiB buffer it does not keep,
and rule 25 fails unless the data is one zlib stream that ends on the last
`IDAT` byte, carries its data's Adler-32 and inflates to exactly `height x
(1 + 3 x width)` bytes. It stops at the first byte past that length, so a
deflate bomb costs what the image would. What the pass does not hold is the
encoding: level, block layout, filters and chunk cuts stay the writer's
(spec §13; a canonical encoding is backlog A170). `c2pa_profile check`
takes a PNG with `--png`, or by its magic bytes when no `--bundle` is
given. The walker and the structure check are fuzz targets
(`png_chunk_walk`, `frame_png_structure`); their seeds are replayed by
`cargo test` too.

**The fixture** is `spec/fixtures/c2pa_witness_profile_v1_frame/`: a
synthetic 48 x 32 test pattern (a gradient with a checker overlay, never a
capture), rendered under the fixture seed. The salts and the signature
differ on every signing, so it pins the view and the report, not the bytes;
an action's ingredient reference hash is replaced in the view by the
checker's verdict, `=claim` when it equals the hash the claim holds for the
assertion the reference names (which the reader validated) and `!=claim`
when it does not, so a manifest cannot write the verdict itself. The CC1
and CC3 fixtures and the interop record did not move.

**Tightened on 2026-12-29, before any release.** A review of the first
frame code found four places where the checker passed what the profile
means to refuse, and they were closed in place (spec §11 says why no
revision was spent): the image data read above (rule 25); the `=claim`
verdict, which had been the manifest's own text when it held that string,
and the opened reference's key set (rule 29); the hard binding's key set
and its padding, zero bytes only (rule 11, both kinds); and the actions
assertion's top-level key set (rule 18, both kinds). The last two are held
on the checker's view. The `c2pa` reader builds that view for a CBOR
assertion by a generic CBOR-to-JSON conversion, not through its typed
structs, so a key those types would drop is still there to refuse. That is
read from the crate's source (`Assertion::as_json_object`), not shown by a
test: the crate's builder cannot write an unknown key, so the one signed
negative uses a field it can write (`allActionsIncluded` on the actions
assertion), and the rest are held on the committed views. Every manifest
the writer produces checks as before.

**Not yet read by a stock validator.** No stock validator has read a frame
manifest yet; the interop job (§2.7) still reads the export fixture only.
The crate's own reader reads the frame fixture as Trusted under the device
CA, with one informational code (`ingredient.unknownProvenance`, for the
manifest-less parent), which is what the profile intends.

## 3. Usage

```sh
# Export with Content Credentials (feature: c2pa-export)
export_events --db-path witness.db --self-export \
  --output export.json --c2pa --c2pa-anchor-out device_ca.pem
# → export.json, export.json.c2pa, device_ca.pem

# Full verification: receipts + bundle + C2PA sidecar + cross-binding
export_verify --db witness.db --bundle export.json \
  --c2pa-manifest export.json.c2pa            # anchor re-derived from seed
export_verify --db witness.db --bundle export.json \
  --c2pa-manifest export.json.c2pa --c2pa-anchor device_ca.pem

# The profile checker alone: every rule's verdict, exit 1 on any failure
c2pa_profile check --manifest export.json.c2pa --bundle export.json \
  --anchor device_ca.pem
c2pa_profile rules                                   # the 29 rules

# A disclosed frame (feature: c2pa-media): the unseal also writes a PNG whose
# embedded manifest names its signed unseal record by hash (§2.9)
break_glass unseal --envelope vault-1 --token unseal.token.json \
  --c2pa-png --frame-width 640 --frame-height 480
# → vault/unsealed/vault-1.raw, .raw.securacv-handoff.json, vault-1.png
c2pa_profile check --png --manifest vault/unsealed/vault-1.png \
  --anchor device_ca.pem --public-key <device key hex>

# Time-stamp the claim signature at export (features: c2pa-export,tsa; the
# one network request of the run, to an entry of the anchor policy)
export_events --db-path witness.db --self-export --output export.json \
  --c2pa --c2pa-tsa freetsa --c2pa-tsa-policy anchor-policy.json
c2pa_profile check --manifest export.json.c2pa --bundle export.json \
  --anchor device_ca.pem --tsa-anchor freetsa_ca.pem
# → ... time stamp: genTime ..., on the claim signature — checked against
#   the pinned TSA certificate

# Offline: export with no network, time-stamp the sidecar later, anywhere
c2pa_profile time-stamp-query --manifest export.json.c2pa   # → .c2pa.tsq
curl -sS -H 'Content-Type: application/timestamp-query' \
  --data-binary @export.json.c2pa.tsq https://freetsa.org/tsr \
  -o export.json.c2pa.tsr
export_verify --db witness.db --bundle export.json \
  --c2pa-manifest export.json.c2pa \
  --c2pa-time-stamp export.json.c2pa.tsr --c2pa-tsa-anchor freetsa_ca.pem

# Third parties: any C2PA/Content Credentials verifier, given the sidecar +
# bundle (+ device_ca.pem for full trust). With the C2PA project's c2patool:
c2patool export.json --external-manifest export.json.c2pa \
  trust --trust_anchors device_ca.pem
```

The stock-validator interop job (§2.7) runs that `c2patool` command on the
profile fixture weekly and on demand (Actions → "C2PA stock-validator
interop (c2patool, never required)"; a dispatch works from the default
branch only), and on a pull request that touches the fixture, the script or
the workflow. Offline, the comparison runs against saved displays:

```sh
python3 -I scripts/c2pa_interop.py --check            # record == committed captures
python3 -I scripts/c2pa_interop.py --from <dir>       # a run's saved displays
python3 -I scripts/c2pa_interop.py --from <dir> --write   # adopt them as the record
python3 -I scripts/c2pa_interop.py --c2patool c2patool --save <dir>   # the job's step
```

## 4. What this deliberately does not do (v1)

- **No C2PA on the ESP32s.** Signing happens on the hub at export time; the
  Canaries' witness events already carry their own signatures. Capture-time
  C2PA on-device would add cert plumbing to firmware for no additional trust
  (the kernel is the disclosure boundary).
- **Embedded manifests in one medium only: a disclosed frame's PNG.**
  `break_glass unseal --c2pa-png` embeds one in a lossless PNG of a frame
  the vault released under a quorum (§2.9). Nothing else carries an
  embedded manifest: no JPEG (lossy, and its metadata segments are the
  habit the frame rules refuse), no MP4 or clip; exports keep their
  sidecars. Sealed-clip export (evidence pack productization) would add a
  kind of its own, under the same profile rules.
- **No ONVIF media-signing verification on ingest yet.** The ONVIF×C2PA
  work is announced but not deployed in prosumer cameras; when cameras that
  sign appear, verifying their signatures at ingest and recording the result
  as a witness event is the natural phase 2.
- **No public trust list membership.** See §2.4.

## 5. Security review notes

- **New dependencies**: `c2pa` (Adobe/CAI official SDK, MIT/Apache-2.0) and
  `rcgen` (rustls project, MIT/Apache-2.0) — both maintained, widely
  deployed, and compiled in only under the off-by-default `c2pa-export`
  feature. No default-build footprint change. `c2pa-media` adds two direct
  dependencies, `png` (image-rs, MIT OR Apache-2.0) and `miniz_oxide`
  (MIT OR Zlib OR Apache-2.0). Neither adds a package to the lock. A
  `c2pa-media` build compiles two packages a `c2pa-export` build does not,
  `png` and its `fdeflate`; `miniz_oxide` is already compiled under
  `c2pa-export`. A default build compiles none of the three.
- **No new outbound connections by default**: no HTTP feature is compiled
  into `c2pa`, and the crate's own TSA parameter is `None`. The one request
  is `--c2pa-tsa`, opt-in per export, through the kernel's `tsa` client to
  an anchor-policy entry (its URL must be https unless the entry sets
  `allow_http`), with a nonce, held to the entry's CA and pins (§2.8).
- **Key derivation uses domain separation** (versioned HKDF info strings);
  no key material is logged, exported, or persisted — the leaf key PEM lives
  in a `Zeroizing` buffer for the duration of a sign call.
- **No downgrade path**: C2PA is additive. `export_verify`'s existing checks
  run unchanged; `--c2pa-manifest` only *adds* failure modes (invalid
  manifest, unbound receipt, mismatched artifact hash ⇒ `TAMPER`).
- **Tests** (`cargo test --features c2pa-export`, wired into CI): credential
  determinism + domain separation, the device-CA binding, the instance-id
  derivation, sign→verify round-trip to `Trusted`, a pre-profile sidecar
  still verifying, tamper rejection, wrong-anchor rejection; the profile
  checker passing the writer's output and failing one negative per rule;
  the committed fixture and the `c2pa_profile` binary (`tests/c2pa_profile.rs`);
  the time stamp (`tests/c2pa_time_stamp.rs`, a local TSA under `openssl`,
  no network beyond loopback): no token, an anchored token, an unanchored
  one, a wrong TSA anchor, a reply over other bytes refused by the writer,
  a `genTime` out of bound, the detached flow (good, over other bytes, two
  time stamps), the request bytes against `openssl ts -query`, and
  `export_events --c2pa-tsa` end to end against a loopback TSA; the
  `export_verify` time-stamp line (`tests/export_verify_cli.rs`).
- **Frame tests** (`cargo test --features c2pa-media`, synthetic test
  patterns only, keys derived at run time): a rendered frame conforms; a
  metadata chunk under the signature fails rule 26 alone, and one injected
  after signing fails the hard binding too; a second manifest chunk is
  refused; an ingredient carrying a manifest fails rules 1, 23 and 29; a
  parent whose id is not derived from the binding's `receipt_entry_hash`
  fails rule 29; tampered pixels
  fail the hard binding and rule 28; a declared hash or size that is not
  the PNG's fails rule 28 or 27; an export's first action or a self-export
  binding on a frame fails; the chunk walker's bounds over every truncation;
  `break_glass unseal --c2pa-png` end to end behind a real 1-of-1 approval
  (`tests/c2pa_media.rs`), including a size the envelope does not hold and
  an impossible one (each refused before the burn, the same token then
  good) and the two stage lines; a time-stamped
  frame against a local TSA (`tests/c2pa_time_stamp.rs`). Signed under the
  device chain and held to rule 25 alone: bytes after the zlib stream, a
  further `IDAT` chunk, a row past the last, a wrong Adler-32 (the same
  stream cut into more chunks conforms); an actions assertion carrying
  `allActionsIncluded` fails rule 18 alone. On the committed views: the
  hard binding's and the opened reference's key sets, non-zero padding, a
  reference that is not the claim's. The strict image-data pass has its own
  unit tests (`src/png_idat.rs`), which need no C2PA code.
