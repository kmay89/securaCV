# The C2PA witness-manifest profile, v1 (`securacv-c2pa-witness-profile:v1`)

**Status: 🟡 Draft — frozen rule set; one stock validator has read one manifest, the fixture.**
Written by `sign_export_sidecar` in `src/c2pa_export.rs` (`export_events
--c2pa`, Cargo feature `c2pa-export`, off by default), checked by
`src/c2pa_profile.rs` and the `c2pa_profile` binary, and pinned by the
fixture in `spec/fixtures/c2pa_witness_profile_v1/` (§10). **Revision 1**
(§12, item 6's CC3) admits one RFC 3161 time stamp and adds rule 24; every
manifest that conformed before it still conforms. The design record
is [`docs/design/c2pa_export.md`](../docs/design/c2pa_export.md); the target
it delivers is the "C2PA witness-manifest profile" bullet of
[`quorum_unseal_v2.md`](quorum_unseal_v2.md) §5.

**What is not verified.** The rules were written against the C2PA
specification as the `c2pa` crate 0.92.10 implements it; that crate reports
specification version 2.4.0 in its validation results. The C2PA
specification text itself was not fetched for this build (spec.c2pa.org and
c2pa.org were unreachable from the build environment), so every statement
below about what C2PA requires is our reading of the crate and of earlier
research notes, not of the ratified text. One stock validator has read one
profile manifest: the C2PA project's `c2patool`, which a scheduled,
never-required job builds at a pinned release and runs over this profile's
fixture (§10), holding what it displays to a committed record
(`docs/design/c2pa_export.md` §2.7; item 6's CC2). At 0.29.1 it displays the
fixture *Valid* with `signingCredential.untrusted` when it is given no trust
material (well-formed, signature and bindings intact, signer on no trust
list), and *Trusted* with no failure code when it is handed the device CA as
its trust anchor, where the checker reports none either. That is one tool,
at one version, on one manifest. `c2patool` is built on the `c2pa` crate,
the library the checker reads through (0.92.8 there and 0.92.10 here, the
openssl crypto backend there and `rust_native_crypto` here), so it is not a
second implementation of the C2PA specification. No other validator has been
run, and this one on no manifest but the fixture, which declares a redaction
where `export_events` declares none (§6).

The profile is a list of what a SecuraCV export manifest contains, and a
promise that its signed content contains **nothing else**. A manifest
outside it is refused by the checker, and by the writer before it is ever
written.

**What the checker does not read.** The checker judges a manifest as the
`c2pa` reader reports it: the claim, its assertions, the signature and its
chain. Three limits follow, and v1 closes none of them.

- *Bytes the claim signature does not cover.* The claim signature's COSE
  unprotected header carries a zero-filled `pad`. A writer-made manifest
  with those bytes overwritten passes every rule and checks to the same
  report (a unit test holds this sentence to the code). Nothing in such
  bytes is signed, so the device attests none of it; but "nothing else" is
  a statement about the signed content, not about every byte of the file.
- *Whose device.* A manifest names its own device key. Whether that key is
  the device's can only be said with a key from outside the manifest
  (rule 5, §2).
- *Time written another way.* Rule 21 is a scan of the assertions for the
  key names and the one date-time form §8 lists. It does not show that no
  time is encoded some other way.
- *What a time stamp shows.* Rule 24 (§12) shows that the signer of the
  token signed a digest covering the claim signature, or the sidecar bytes,
  at its `genTime` by its own clock: those bytes existed no later than that.
  The signer is a TSA the relying party pinned only when a TSA anchor was
  supplied; without one it is whoever holds the certificate the token
  carries (*not anchored*). The rule does not show when any witnessed event
  happened, and it does not evaluate the TSA's standing (a qualified or
  public status is the relying party's to judge).

## 1. Shape

One sidecar manifest store (`<bundle>.c2pa`, raw JUMBF), next to the bundle
it signs. The bundle is unchanged by the manifest's existence. The store
holds exactly one manifest (rule 1): a C2PA v2 claim (rule 2), its claim
signature, and an assertion store holding exactly:

| Assertion | Count | Section |
|---|---|---|
| `c2pa.hash.data` | 1 | §3 |
| `c2pa.actions.v2` | 1 | §5, §6 |
| `org.securacv.witness_v2` | 1 | §4 |
| `c2pa.ingredient.v3` | 0 or 1 | §7 |

Nothing else (rules 12–16).

## 2. The claim, the signature and the device-CA binding

- **Claim version 2**, signed as COSE Sign1 with **Ed25519** (rules 2, 4).
- **The certificate chain is two certificates**, leaf first: a signing leaf
  (not a CA) issued by a self-signed **device CA** (rule 4). Both keys
  derive from the device seed with HKDF-SHA256 under the versioned domains
  `securacv:c2pa:signing:v1` and `securacv:c2pa:ca:v1`, and the
  certificates are byte-reproducible from the seed (fixed validity,
  key-derived serials, deterministic signatures), so the anchor can always
  be re-derived. This is the "self-signed X.509 wrap of the device key":
  the witness chain's own key never signs a claim, and no public CA is
  involved.
- **The device-CA binding** (rule 5). The device identity key (the key that
  signs the witness chain) signs
  `"securacv:c2pa:device-ca-binding:v1" || 0x00 || SHA-256(device CA DER)`
  with Ed25519. The witness assertion carries the CA's SHA-256, that
  signature, and the key it names as the device's. A verifier holding the
  chain's verifying key can therefore recognize the device's C2PA CA
  without the seed, **provided it checks the binding under the key it
  holds**. The key a manifest names is whatever its signer wrote: another
  device's manifest names another device's key, and its binding verifies
  under that. So rule 5 has two outcomes that are not failures. Given a
  device key from outside the manifest, the checker requires the named key
  to be that key and the binding to verify under it (*pass*). Given none,
  it can only say that the binding verifies under the key the manifest
  names, and reports **not pinned**: checked, with no statement about whose
  device it is. `export_verify` always has such a key: the lineage key this
  bundle's own receipt verified under in the chain walk, which after a key
  rotation is the key that was current at that export and not a retired
  one. Verification is strict and a weak (small-order) key is refused, here
  and for the chain's X.509 signatures (rule 4): under such a key a
  signature shows no act of signing.
- **Trust** (rule 6). A relying party elevates *Valid* to *Trusted* by
  pinning the device CA (`export_events --c2pa-anchor-out` writes it;
  `export_verify` re-derives it from the seed). With no anchor supplied the
  checker reports rule 6 as **not anchored**: the manifest was checked, not
  trusted. That is never reported as a failure, and never as trust.
- `claim_generator_info` is one entry: `name` `securacv-witness-kernel`,
  `version` the bound `kernel_version` (rule 7). The `c2pa` crate adds its
  own `org.contentauth.c2pa_rs` version key to every claim it writes; the
  checker admits that one key and sets it aside.
- The title is the fixed string `SecuraCV witness export` (rule 8), so a
  file name that carries a date or a case name never reaches the manifest.
- **The instance id is derived, never random** (rule 9):
  `u = SHA-256("securacv:c2pa:instance-id:v1" || 0x00 || receipt_entry_hash
  || SHA-256(bundle))[0..16]`, with the version nibble set to 4 and the
  variant bits to `10`, printed as a lowercase hyphenated UUID. The claim's
  `instanceID` is `xmp.iid:<u>`, the manifest label `urn:c2pa:<u>`, and the
  witness assertion's `instance_id` is `<u>`. The same disclosure always
  yields the same id. The version-4 shape is a formatting requirement of
  the `c2pa` crate for a caller-chosen label; the id is not random, and the
  profile says so rather than leaning on the shape.

## 3. Exactly one hard binding

One `c2pa.hash.data` (rule 10) over the **whole bundle file**: `alg`
`sha256`, `name` `org.securacv.export_bundle`, no `exclusions`, and a hash
equal to SHA-256 of the bundle bytes (rule 11). No other hard binding
(`c2pa.hash.boxes`, `c2pa.hash.bmff*`, `c2pa.hash.collection.data`, …) and
no second data hash.

## 4. The witness assertion, `org.securacv.witness_v2`

A CBOR map with exactly these fields, no others (rule 22; the checker parses
it strictly):

| Field | Value |
|---|---|
| `receipt_entry_hash` | hex SHA-256 of the signed export-receipt entry embedded in the bundle |
| `artifact_hash` | hex hash of the artifact as that receipt committed to it |
| `device_public_key` | hex Ed25519 verifying key of the witness chain |
| `auth_mode` | `self_export` or `break_glass` |
| `ruleset_id` | the ruleset identifier, 1–128 bytes, no control characters |
| `kernel_version` | the kernel version, 1–128 bytes, no control characters |
| `profile` | `securacv-c2pa-witness-profile:v1` |
| `binding_version` | `2` |
| `ruleset_hash` | hex `ruleset_hash` the events were produced under (§5) |
| `instance_id` | the derived instance id (§2) |
| `device_ca_sha256` | hex SHA-256 of the device CA certificate in the chain |
| `device_ca_binding` | hex device-CA binding signature (§2) |

Hex is lowercase. The first six fields are the pre-profile
`org.securacv.witness` fields, unchanged, so a reader of the earlier
assertion reads a v2 manifest (§11). The label is not
`org.securacv.witness.v2`: the `c2pa` crate reads a trailing `.vN` as the
C2PA version suffix and writes the box label without it, which would make
the two versions indistinguishable on the wire.

## 5. `c2pa.created`, bound to the ruleset

The first action of the one `c2pa.actions.v2` assertion is `c2pa.created`
(rule 17), with exactly:

- `digitalSourceType` `http://cv.iptc.org/newscodes/digitalsourcetype/dataDrivenMedia`
  (the bundle is derived from sensor data by rules, not captured media);
- `parameters` holding exactly one key, `org.securacv.ruleset_hash`, whose
  value equals the witness assertion's `ruleset_hash`.

That is the capture provenance: the manifest names the ruleset the events
were produced under, and Invariant VI keeps that ruleset from reprocessing
anything else. `c2pa.created` appears once, first, and carries no other key
(rule 18).

## 6. Typed declared redactions with region maps

Every other action is a declared redaction (rule 18): `c2pa.redacted` with
exactly `action`, `reason` and `changes`.

- `reason` is one of the closed set (rule 19): `c2pa.PII.present` (privacy
  filtering), `c2pa.invalid.data`, `c2pa.trade-secret.present`,
  `c2pa.government.confidentiality`.
- `changes` is one region-of-interest object whose `region` is a non-empty
  list of ranges, each with `type` one of `spatial`, `frame`, `textual`,
  `identified` (rule 20). `temporal` is refused: a media-relative time range
  can be anchored to a wall clock (§8). For a JSON bundle the natural range
  is `identified`, with `item.identifier` `json-pointer` and `item.value`
  the pointer of the field removed.
- No `parameters`. C2PA's `parameters.redacted` names a redacted assertion
  of an ingredient manifest; the profile never carries one, and never
  redacts an assertion (`redacted_assertions` is empty, rule 16).

The redaction is declared and signed, never hidden. An event export removes
nothing after the fact (its times and zones are minimized at the source), so
`export_events` declares none; the fixture declares one so the shape is
exercised. Producing redactions from a privacy filter is item 6's CC5.
`c2pa.redacted` with a region list and no `parameters.redacted` is read
without a failure code by the `c2pa` crate 0.92.10 and, in the fixture, by
`c2patool` 0.29.1 (the interop record, §10), which decodes the action to the
values in `view.json`. Whether any other validator accepts it is unverified.

## 7. The sealed original, by claim-signature hash only

At most one ingredient (rule 23): `c2pa.ingredient.v3` with exactly
`relationship` `parentOf` and `claimSignature` (a `url` and a 32-byte
`hash`, optionally an `alg`). No title, no format, no thumbnail, no
`activeManifest`, no validation results, and never the ingredient's manifest
itself in the store (rule 1). An event export has no sealed original (it is
derived from the chain and bound to it by its receipt), so `export_events`
writes no ingredient; disclosed frames (item 6's CC4) are the first writer.
The rule is checked on the profile view; no profile manifest with an
ingredient has been signed and read back by a C2PA reader yet.

## 8. Nothing else

- **No metadata** (rule 12): no `stds.*` (EXIF, IPTC, XMP, schema.org), no
  `c2pa.metadata`, `cawg.metadata`, or any label naming EXIF, GPS or a
  location.
- **No thumbnail** of any kind (rule 13).
- **No soft binding** (rule 14): a watermark or fingerprint is a
  content-comparable correlation substrate (Invariants II and IV).
- **At most one time stamp** (rule 15, revision 1, §12): one RFC 3161
  token in the claim signature's COSE unprotected header `sigTst2`, or one
  detached token beside the sidecar, and never a `c2pa.time-stamp`
  assertion. Before revision 1 the slot was empty, and a manifest with no
  token is still the common case: an export with no TSA configured stays
  offline and carries none.
- **No precise time** (rule 21): no field named `when`, `date`, `time`,
  `dateTime`, `timestamp`, `created`, `modified` or `sigTst` (or containing
  `datetime` or `timestamp`) in any assertion, and no string holding a
  date-time off a 10-minute boundary or with non-zero seconds. v1 carries no
  time at all; the bundle's own times are already 10-minute buckets
  (Invariant III). The rule is a scan: it knows those key names and a
  date-time written `YYYY-MM-DD`, then `T` or a space, then `HH:MM`. A time
  written as a number, or in another form, is not recognized by it.
- **No other assertion**, and every assertion in the store is referenced by
  the claim and the other way round (rule 16).

## 9. The rules

The checker reports every rule, in this order, by number and failure name.
`c2pa_profile rules` prints the same table from the code (`RULES` in
`src/c2pa_profile.rs`).

| # | Failure name | The rule |
|---|---|---|
| 1 | `single_manifest` | The store holds exactly one manifest. |
| 2 | `claim_v2` | The claim is a C2PA v2 claim. |
| 3 | `signature_valid` | The claim signature, the hashed URIs and the data hash validate (a chain not rooted in a supplied anchor is rule 6's). |
| 4 | `device_chain` | Ed25519, signed by a two-certificate chain: a non-CA leaf issued by a self-signed device CA. |
| 5 | `device_ca_binding` | The device identity key signed the device CA's SHA-256: held to the device key the caller supplies; with none, checked under the key the manifest names and reported *not pinned* (§2). |
| 6 | `anchor_trusted` | With an anchor supplied, the chain validates to Trusted; with none, *not anchored*. |
| 7 | `fixed_generator` | `claim_generator_info` is the kernel's name and the bound kernel version. |
| 8 | `fixed_title` | The title is `SecuraCV witness export`. |
| 9 | `instance_id_derived` | `instanceID`, the manifest label and the binding carry the derived instance id. |
| 10 | `single_hard_binding` | Exactly one hard binding, and it is `c2pa.hash.data`. |
| 11 | `whole_file_binding` | The hard binding is SHA-256 over the whole bundle, no exclusions. |
| 12 | `no_metadata` | No EXIF, GPS, IPTC, XMP or other metadata assertion. |
| 13 | `no_thumbnail` | No thumbnail. |
| 14 | `no_soft_binding` | No soft binding. |
| 15 | `countersignature_absent` | At most one time stamp: one RFC 3161 token in `sigTst2` on the claim signature, or one detached token; no `c2pa.time-stamp` assertion, no `sigTst`, no signature time without a token (revision 1, §12; the name is kept, rule names never change). |
| 16 | `closed_assertion_set` | No assertion outside §1's set, every assertion referenced, no redacted assertion. |
| 17 | `created_with_ruleset` | The first action is `c2pa.created` carrying the bound `ruleset_hash`. |
| 18 | `closed_actions` | One actions assertion; only `c2pa.created` (first, once) and `c2pa.redacted`, with the profile's keys. |
| 19 | `redaction_typed` | Every declared redaction carries a reason from the closed set. |
| 20 | `redaction_region_map` | Every declared redaction carries a region map of admitted range types. |
| 21 | `no_precise_time` | No time field, and no date-time off a 10-minute boundary, in any assertion (a scan, §8). |
| 22 | `witness_binding_v2` | Exactly one `org.securacv.witness_v2`, well-formed (§4). |
| 23 | `ingredient_by_hash_only` | At most one ingredient: `parentOf`, by claim-signature hash only. |
| 24 | `time_stamp_checked` | A time stamp present covers what it must, its TSA signature checks, its `genTime` is in bounds; with a TSA anchor, its TSA chains to it, and with none, *not anchored* (revision 1, §12). No time stamp passes. |

`c2pa_profile check --manifest M --bundle B [--anchor CA.pem]
[--public-key HEX] [--tsa-anchor TSA.pem] [--time-stamp M.tsr] [--json]`
exits 0 only when no rule failed, 1 when any
did or when the C2PA reader cannot read the manifest at all, 2 on a usage or
file error. Exit 0 is not a statement of trust or of identity: without
`--anchor` rule 6 reads *not anchored*, without `--public-key` rule 5 reads
*not pinned*, and the verdict line says which of the two were given; the
time-stamp line after it says whether a time stamp was read and, without
`--tsa-anchor`, that its TSA is *not anchored*. The
writer runs the same check, anchored on its own CA and held to its own
device key, and refuses to return a manifest that fails it.
`export_verify --c2pa-manifest` runs it on any sidecar that carries the v2
binding, anchored and held to the key the bundle's receipt verified under,
and treats a failure as `TAMPER`. `export_events --c2pa` also runs it once
before it exports anything, over stand-in bytes with the run's own strings,
so a flag the profile does not admit is refused before a receipt is
written.

## 10. The fixture

`spec/fixtures/c2pa_witness_profile_v1/`:

| File | Written by |
|---|---|
| `bundle.json` | `gen_c2pa_witness_profile_v1.py` (stdlib only) |
| `manifest.c2pa` | `c2pa_profile fixture`: the writer's output under the published test seed in `c2pa_profile::fixture::SEED` |
| `view.json` | the same: the manifest as the rules read it |
| `report.json` | the same: the checker report anchored on that seed's device CA and held to that seed's device key (both re-derived from the seed, not committed), every rule passing |
| `interop_c2patool/` | a run of `.github/workflows/c2pa-interop.yml`: what `c2patool` printed for the fixture (`anchored.json`, `detailed.json`, `unanchored.json`) and its `--version` (`version.txt`), copied from that run, never regenerated here |
| `interop_c2patool.json` | `scripts/c2pa_interop.py --from … --write`: the reduction of those captures that the job compares each later display with |

The `c2pa` crate salts every assertion box with random bytes, so the
manifest bytes are not reproducible and are never byte-regenerated. The
checks are:

- `c2pa_profile fixture --check` (and `tests/c2pa_profile.rs`): a freshly
  signed manifest reads to exactly `view.json`; the committed manifest
  reads to `view.json` and checks to `report.json`.
- `gen_c2pa_witness_profile_v1.py --check`: `bundle.json` is current, and an
  independent JUMBF and CBOR walk of `manifest.c2pa` finds exactly the
  profile's three assertions, the hard binding over `bundle.json`, the
  derived instance id, the bound `ruleset_hash` on `c2pa.created`, and the
  same witness assertion and actions as `view.json`. It does not verify the
  signature or the chain.

- `scripts/c2pa_interop.py --check` (`c2pa-interop.yml`): the record is the
  reduction of the committed captures. Its `"confirmed": true` says only
  that `version.txt` names the pinned tool; that the captures are the tool's
  own is what each run of the job re-establishes, by running the tool and
  failing on any difference (§2.7 of the design note).

The time-stamped case has its own fixture,
`spec/fixtures/c2pa_witness_profile_v1_time_stamp/` (§12), so this one stays
byte-identical: `report.json` above is the only file revision 1 rewrote (it
gained rule 24 and the `revision` field).

The first two run in `rust.yml`. To regenerate:
`python3 -I spec/fixtures/gen_c2pa_witness_profile_v1.py && cargo run
--features c2pa-export --bin c2pa_profile -- fixture`.

## 11. Versions and readers

- A sidecar written before the profile carries `org.securacv.witness` (six
  fields) and a caller title. `export_verify` still verifies it exactly as
  before and says it predates the profile; the checker refuses it as
  outside v1 (rule 22 and rule 16, among others). Such a sidecar carries no
  device-CA binding, so nothing in it ties its CA to the witness chain's
  key: it is trusted exactly as far as the anchor it is checked against,
  and the device-key hold of rule 5 does not reach it. A verifier who is
  handed a sidecar and an anchor together should read "the profile is not
  checked" as that.
- A reader of the earlier assertion finds the v2 assertion by the same
  label prefix and reads its first six fields; the extra fields are
  ignored by such a reader and required by this one.
- A change to what a manifest's signed content may hold is a new profile
  identifier. A change that only admits unsigned material beside it (an
  RFC 3161 token) and appends a rule is a *revision* of the same identifier
  (§12), carried in the report's `revision`, under which every manifest that
  conformed still conforms. CAWG co-signing is planned
  as profile v2 ([`docs/compliance/CAWG_COSIGNING.md`](../docs/compliance/CAWG_COSIGNING.md));
  the v1 checker does not admit a `cawg.identity` assertion (rule 16).

## 12. Revision 1: the time stamp (item 6's CC3)

Revision 1 admits one RFC 3161 time stamp and says how it is checked. It is
a revision of v1, not a new profile: the identifier stays
`securacv-c2pa-witness-profile:v1` and the report carries `"revision": 1`.
The reasons, each a property the revision keeps:

- **Nothing signed changes.** A token sits in the claim signature's COSE
  unprotected header, outside the bytes the claim signature covers, or in
  a separate file. The claim, its assertions and the witness binding are
  what they were, so the binding's `profile` field could only change by
  changing signed content that has not changed.
- **Every manifest that conformed still conforms.** A manifest with no
  token passes rule 15 and rule 24 as it passed rule 15 before. Revision 1
  only widens what rule 15 admits and appends rule 24.
- **An older checker fails closed.** A revision-0 checker reads a
  time-stamped manifest as outside v1 (its rule 15), never as conforming
  with something unread.
- **`v2` is taken.** CAWG co-signing is planned as profile v2 (§11), and a
  checker reads a binding that names v2 or later as newer than itself.

Rule numbers never move: a revision appends rules (24) and may only widen
what an existing rule admits (15), whose failure name is kept.

**Where a time stamp may be.**

- *On the claim signature* (`sigTst2`): the RFC 3161 `TimeStampToken`, in
  the C2PA v2 countersignature form, in the COSE unprotected header of the
  claim signature, as the one entry of `tstTokens`. Its message imprint is
  SHA-256 of the COSE `CounterSignature` structure `["CounterSignature",
  body_protected, h'', bstr(signature)]`, so it time-stamps the claim
  signature and, through it, the claim. `export_events --c2pa-tsa NAME`
  writes it at export through the kernel's own RFC 3161 client, asking the
  TSA an anchor-policy entry names; the writer checks the token against that
  entry's CA (and its `cert_sha256` pins) before it writes it.
- *Detached*: a `TimeStampResp` (or a bare token) over SHA-256 of the exact
  sidecar file bytes, kept beside it as `<bundle>.c2pa.tsr`. Requesting it
  needs no key and no network on the hub (`c2pa_profile time-stamp-query`,
  `log_anchor query --file`, or `openssl ts -query -data <sidecar> -sha256
  -cert -no_nonce` write the same request); any machine can submit it. It
  covers every byte of the file, the unsigned `pad` included, and it changes
  none of them.

Not admitted: a `c2pa.time-stamp` assertion; a token under `sigTst` (the v1
claim-payload form); more than one token, counting a detached one; a
signature time the reader reports with no token the checker reads (rule 15).

**Rule 24.** For each token present:

1. its imprint equals the SHA-256 it must carry (of the countersignature
   structure, or of the sidecar bytes), read by the kernel's DER reader;
2. its CMS signature checks under the TSA certificate it embeds, and that
   certificate is valid at `genTime` (the `c2pa` crate's RFC 3161 verifier);
3. its `genTime` parses and lies between 2026-01-01T00:00:00Z (the fixed
   `notBefore` of every device credential: no profile manifest is older)
   and the checker's clock plus 600 s (one bucket, the offset `log_anchor
   verify` allows without a policy);
4. with a TSA anchor supplied (`--tsa-anchor`, `--c2pa-tsa-anchor`): the TSA
   certificate chains to it under the timestamping profile (the
   `timeStamping` EKU). Without one, the rule reads **not anchored**: the
   token was checked, its TSA was not pinned. That is never a failure and
   never a trust claim.

No token passes: the profile does not require one.

The TSA certificate, and its chain to a supplied anchor, are read at the
token's `genTime`, not at the time of checking, and no revocation source is
consulted. So a token stays checkable after its TSA's certificates expire
(`tests/c2pa_time_stamp.rs`, `a_token_outlives_its_tsa_certificates`, on a
committed token whose TSA certificates lasted two minutes), and what to do
about a TSA whose key is compromised later is the relying party's anchor
decision, not something this rule sees.

**The time-stamp line.** `c2pa_profile check` and `export_verify
--c2pa-manifest` end with one line: `time stamp: none (…)`, or `time stamp:
genTime <UTC>, TSA "<common name>", signer certificate sha256:<prefix>…,
<on the claim signature | detached, over the sidecar bytes>` followed by
`checked against the pinned TSA certificate`, by `TSA not anchored: …`, or
by `FAILED (rule 24)`. A TSA signs with RSA or ECDSA over X.509, so the line
says "checked against", never "verified" (which this project keeps for an
Ed25519 signature under a pinned key).

**What a time stamp discloses.** The token carries the TSA's `genTime` to
the second: the time of the export, or of the detached request, not of any
event (rule 21 still governs the assertions, and the bundle's own times
stay 10-minute buckets). Asking a TSA at export also tells the TSA, by the
request's arrival, that something was signed then; unlike `log_anchor
anchor-all`'s constant per-run requests, an export-time request is tied to
an export. That is why it is opt-in per export, and why the detached flow
lets an operator choose when the request leaves (for instance with the
scheduled anchoring run). The request itself carries a digest and a nonce,
nothing else.

**The fixture.** `spec/fixtures/c2pa_witness_profile_v1_time_stamp/`:
`manifest.c2pa` (the writer's output over the base `bundle.json`, its claim
signature time-stamped by a throwaway test TSA), `tsa_anchor.crt` (that
TSA's root certificate, PEM; its key was discarded), `detached.tsr` (the
same TSA's reply over the base fixture's `manifest.c2pa`), and the
checker's `view.json`, `report.json` and `detached_report.json`, anchored on
the seed's device CA and on `tsa_anchor.crt`. A token carries the TSA's
clock, so the manifest cannot be re-signed to the same view: `c2pa_profile
fixture --check` and `tests/c2pa_time_stamp.rs` check that the committed
files still read and check to the committed JSON. It is written by an
ignored test that runs a local TSA under `openssl` (`tests/c2pa_time_stamp.rs`,
`write_time_stamped_fixture`). That TSA's certificates were issued for two
days (to 2026-12-30T17:28:44Z); rule 24 reads them at `genTime`, so the
fixture stays current after they expire, and a tool that evaluates
certificates at the current time has to be given the token's time (`openssl
ts -verify -attime`). The stdlib-only generator does not walk it,
and no stock validator has read a time-stamped profile manifest.
