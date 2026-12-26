# Enterprise Key Custody & Assurance — tracked work

This document is the honest home for the security properties SecuraCV **does not
yet** provide, the concrete designs to close them, and the operator controls
that already exist. It exists so an auditor sees the remaining items as *known
and designed*, not latent — and so nobody trusts a guarantee the code does not
mechanically enforce.

The kernel's threat model deliberately scopes **host/root compromise out**
(`docs/root_paradox.md`, `spec/threat_model.md §2.6`). Everything below is about
raising the bar *inside* that boundary and about the separate assurance tier the
regulated markets (banking, government/classified) require. None of it weakens
the privacy invariants — it is an additive **enterprise-custody tier**, not a
change to the consumer kernel.

---

Operational companions: [`CEREMONY_RUNBOOK.md`](CEREMONY_RUNBOOK.md) scripts the
ceremonies over the shipped commands; [`CUSTODY_PRACTICE_STATEMENT_TEMPLATE.md`](CUSTODY_PRACTICE_STATEMENT_TEMPLATE.md)
is what a deployment declares. Both badge every control as shipped, procedural,
or not provided — the same honesty this tracker keeps.

## 1. Vault key custody — quorum is authorization, not the lock

**State today.** Break-glass enforces a genuine N-of-M threshold of trustee
signatures as an *authorization gate*, re-derived at the unseal gate and never
trusted from a stored outcome, and every attempt leaves a tamper-evident
receipt. But envelope confidentiality reduces to a **device-local master key**
(`vault/envelopes/master.key`; for pq/hybrid also `kem-mlkem768.key`) stored
beside the ciphertext. Trustee keys never enter the DEK wrap. An actor who
possesses the vault directory — stolen disk, backup, snapshot, or a compromised
host — can decrypt without any quorum. `kernel/architecture.md` (Invariant V) and
`spec/invariants.md` now state this honestly.

**Shipped now — passphrase keyguard (defense-in-depth).** Set
`SECURACV_VAULT_PASSPHRASE` and the vault master key is no longer a plaintext
file: it is wrapped under an Argon2id KEK in `master.keyguard` (an `MKG1`
container, AAD-bound to the vault's canonical directory — a deterrent against a
careless copy to a new path, not a cryptographic anti-exfiltration control),
and **no plaintext `master.key` is ever written** in this mode. The passphrase
is held only in memory, sourced from the environment, never on disk. Possession
of the vault directory alone stops being sufficient — the operator-held
passphrase is also required. This is honest defense-in-depth, **not** a
cryptographic quorum: a single holder of the passphrase can still decrypt (see
the threshold item below for the genuine-quorum end-state). The envelope crypto
is untouched, so every already-sealed v1/v2 envelope stays byte-identical, and a
legacy plaintext `master.key` keeps working unchanged (passphrase mode refuses
to run alongside a plaintext key so an operator must migrate deliberately).

**Still tracked (in order of strength):**

1. **Threshold-wrap the DEK/KEK.** Split the wrapping key across trustees with
   Shamir (a vetted crate + cross-impl KATs), or use threshold ML-KEM /
   threshold-ElGamal so decapsulation genuinely requires *n* trustee shares.
   Break-glass then becomes the cryptographic lock, not a policy check upstream
   of it. Pair it with `crypto_mode = pq/hybrid` so only *unseal* is
   quorum-locked (sealing uses the public KEM key). Highest-risk item: a sharing
   bug renders evidence permanently unopenable, so it ships on its own once the
   `MKG1` container is in the field.
   *Design now specified:* `spec/quorum_unseal_v2.md` §2 — a vault KEK split
   n-of-m with VSS-hardened Shamir (commitments in the receipt chain,
   self-describing share envelopes, in-memory reconstruction at the unseal
   gate), the ML-KEM-768 decapsulation key wrapped under the same KEK inside
   the custody container (spec §2.2; a seed split was rejected), a
   two-quorum operational/recovery structure, and proactive resharing as a
   first-class ceremony. The standards research behind it:
   `PROVENANCE_INTEROP.md` §1.4.
   *Primitive shipped (PR S):* the Pedersen-VSS core over ristretto255, the
   self-describing `SHR1` share envelope, the `MKC1` custody-container
   format, and cross-implementation known-answer tests (a stdlib-only Python
   generator against the Rust code). Trustees can rehearse and check shares
   (`break_glass custody rehearse`, `share verify`). **Not wired:** the
   quorum is still authorization, not the lock, until the retirement PR; the
   risk statement above stands. The design as built and to come:
   [`docs/design/threshold_custody.md`](../design/threshold_custody.md).
2. **Hardware KEK for `master.keyguard`.** Seal the KEK in an HSM / TPM /
   PKCS#11 token (a new `MKG1` kind) so even the passphrase (now shipped, above)
   is not enough without the hardware. Feasible in code; needs hardware to test,
   so excluded from default CI.

**Operator control that already exists (partial, for the DB — not the vault).**
The SQLCipher database key can already be decoupled from the device identity:
set `SECURACV_DB_KEY_SEED` to an independent secret (see
`resolve_db_encryption_key` / `derive_db_encryption_key_from_secret` in `src/lib.rs`).
Keep that secret off the device (a secrets manager, TPM, or an operator-held
passphrase), and the DB-at-rest key is no longer recoverable from a file beside
the database. This does **not** yet cover the vault master key — that is item 2
above.

---

## 2. Tamper-evidence — bind the log's length and root externally

**State today.** The hash chain proves *interior* integrity (edits, reordering,
mid-log deletion are all caught). It does not, by itself, bind its own **length
or head**: truncating the newest events, restoring an earlier whole-DB snapshot,
or wiping the log entirely can still verify as internally consistent. The
default verifier also takes its identity anchor from the DB under audit, so a
"valid" verdict is only as strong as an out-of-band pin of the device key.

**Shipped now — signed external high-water-mark + honest verdict labeling.**
Set `SECURACV_HWM_PATH` and the kernel writes a **device-signed, monotonic
`(seq, head)` mark** outside the database on every append (`master`-style
`SCVHWM01` container in `src/log/high_water_mark.rs`), where `seq` is the newest
sealed-event id at write time. `run_full_verify` (via
`run_full_verify_with_high_water_mark`, driven by `log_verify
--high-water-mark`) then **fails closed** when the live log is behind the mark.
The live high it compares against is the newest **real signed row** (`MAX(id)`)
— never the writable `sqlite_sequence` counter, which an actor with DB access
could inflate to fake progress past the mark — reconciled with the signed,
already-verified checkpoint for the full-retention-prune case (an empty table
plus a checkpoint is a legitimate prune, not a wipe). A tail truncation,
whole-file rollback, or wipe collapses that live high below the mark's `seq` (or
leaves a non-matching head at an equal `seq`), and the mark's signer must be a
genesis-anchored lineage key — the same rule the checkpoint signer obeys — so a
swapped mark cannot introduce an untrusted signer. The verdict is now **labeled
honestly** (B3): a run with no out-of-band key reports `"self-consistent;
identity unverified"` (it proves internal consistency, not identity), and only
an operator-supplied / escrowed key upgrades it to `"valid"`.

*Honest scope.* The mark is device-signed, so a holder of the signing key
forges both the log and the mark — the key/host-compromise case the threat
model scopes out (`spec/threat_model.md` §2.6). It closes the *no-key*
rollback/truncation/wipe. A rollback that restores the mark file *together with*
an old DB still needs the mark on append-only/external media (or the TSA anchor)
to defeat — the transparency-witness end-state below. The writer is best-effort
(a failed mark write logs and never blocks a witnessing append) because the
mark only ever moves forward: a lag can weaken detection of the very newest
truncation but can never cause a false verify failure.

**Still tracked:**

- **Transparency-ecosystem witnessing (the full high-water-mark end-state).**
  Lift the single signed mark to an RFC 9162 Merkle tree over the sealed hashes
  (receipt-chain heads as leaves = the cross-binding item below), C2SP
  checkpoint notes, fleet-internal witness cosigning as the default, and one
  fleet-level aggregate checkpoint anchored outward (TSA + OpenTimestamps).
  The per-device OpenTimestamps leg has shipped (`anchor-all` with an `ots`
  policy block; `docs/design/opentimestamps_leg.md`), and the structural fold
  into `run_full_verify` covers both anchor tables; the fleet aggregate stays
  open.
  *Design specified:* `spec/quorum_unseal_v2.md` §4; standards research
  `PROVENANCE_INTEROP.md` §1.5.
- **Fold anchor verification into `run_full_verify`.** *Shipped (structural):*
  every `tsa_anchors` row is checked inside `run_full_verify` — row shape,
  token imprint against the row, and for every head kind membership in the
  declared ledger keyed on signed evidence only (a live row, or a retention
  checkpoint whose device signature verifies under a lineage key). A head
  that is in neither is `anchor_regression` — truncation past an anchor, a
  rollback, or a different history than the one anchored is now a hard
  verify failure in `log_verify`, witnessd's boot verify and `POST /verify`;
  a damaged row or token is a warning (`docs/log_verify.md`). *Still
  tracked:* the CMS countersignature stays delegated to `openssl ts -verify`
  via `log_anchor verify --ca` — the kernel never links a CMS implementation
  (see §4) — so the ledger verdict says the anchored states are present, not
  that a TSA vouched for them.
- **Clock provenance at every anchor.** *Shipped:* `witnessd` seals one
  device-signed, hash-chained, never-pruned record per anchor row — the
  device clock measured against the token's `genTime` in whole clamped
  seconds, with the measured poll gap that bounds it, bound to the token by
  its SHA-256 — and the ledger's head is the fifth anchor subject
  (`clock_provenance_head`), so the next scheduled `anchor-all` fixes every
  record in external time. The chain and signatures are part of the
  `run_full_verify` verdict; a record that names a deleted or replaced
  anchor, or an offset beyond one bucket, is a warning there and a failure
  or `NOT SATISFIED` (`max_clock_offset_s`) under `log_anchor verify`;
  `court_export` packages the record of every packaged token
  (`docs/timestamping.md`, "Clock provenance"; design:
  `docs/design/clock_provenance.md`). *Still tracked:* the record is the
  device's own statement; a challenge to the device clock that also claims
  key compromise before the next `clock_provenance_head` anchor is answered
  by that anchor's cadence, not by the record.
- **Cross-bind the receipt chains.** *Partly shipped:* every receipt-ledger
  head is an anchor subject of its own (`log_anchor --subject`, `anchor-all`),
  `court_export` packages the disclosure's own receipt-head token, and
  `log_anchor verify --policy` checks two-TSA distinctness (qualification
  remains a declaration). Binding the heads *into* the sealed-event chain
  (Merkle leaves) remains tracked — it is also what removes the last
  TSA-visible imprint residual of scheduled anchoring.
- **The disclosure seam.** *Shipped:* every unseal leaves three
  device-signed rows (grant, redemption, `Unsealed` record) and every quorum
  export names its grant (`authorizing_receipt`); the verifiers check those
  links (`token_redemption`, `export_authorization`). The file that crosses
  the custody boundary carries them in its handoff sidecar
  (`docs/handoff_sidecars.md`), checkable with `sha256sum`, `openssl` and
  `jq`. The recipient in a sidecar is a declaration fixed by a salted
  commitment, not a verified identity.

---

## 3. Module isolation — invert the denylist, cover the compat ABI

**State today (hardened in this pass).** The seccomp filter now also closes the
newer escape hatches (io_uring, memfd, handle/pidfd/mount openers), and the
forked worker drops every inherited descriptor except the result pipe, so an
inherited DB handle or live socket can no longer be reused for exfiltration.

**Residual, tracked:** the filter is still a *default-allow denylist* bound to
the native ABI. To make "modules cannot open files or sockets" mechanically
true, invert it to an **allowlist** (`KillProcess` default + an explicit allow
set validated against the real inference workload) and cover the 32-bit compat
ABI. Separately, keep the signing/DB keys out of the process that forks the
sandbox worker (spawn the worker before keys are loaded, or run modules in a
key-free process) so a code-exec bug in the child never sees key pages.

---

## 4. Transport — in-process TLS on the token surfaces

**State today (shipped).** The Event API and the break-glass HTTP server now
terminate TLS **in-process** on a build with the `api-tls` feature: a
configured cert/key stands up a rustls session inside the accept loop (the same
`ServerConfig`/`StreamOwned` arrangement as the webhook adapter's
`adapter-webhook-tls` module), so "provide a cert/key" actually encrypts the
socket. The exposure gates key off TLS being **active**, never off
configuration alone:

- The Event API (`ApiConfig.tls`; `WITNESS_API_TLS_CERT` /
  `WITNESS_API_TLS_KEY` on witnessd and witness_api) allows a non-loopback
  bind when in-process TLS wraps the socket; otherwise it still refuses unless
  `WITNESS_API_ALLOW_INSECURE=1`. On a build *without* the feature, configuring
  cert/key is a **startup error** — material the build cannot terminate must
  not look like protection.
- Break-glass keeps its bind-time refusal of a routable address without TLS.
  On an `api-tls` build the configured material is terminated in-process; on
  other builds it remains what it always was, an operator's attestation that an
  external terminator fronts the socket (with a startup warning saying so).
- Bad PEM fails at spawn/bind time, not on the first connection; end-to-end
  handshake tests (rustls client against the live listener) gate the feature in
  CI, including the property that a plaintext client gets no HTTP response from
  a TLS socket.

The webhook adapter had this already (`adapter-webhook-tls`, including mTLS).
The prior fail-closed behavior is unchanged for plaintext builds:
non-loopback binds still require the explicit insecure override.

**Residual, tracked:** verify the CMS countersignature of RFC-3161 anchors
inside Rust (not only via an optional external `openssl ts -verify`). And the
break-glass/api TLS lane is server-auth only — client authentication on these
surfaces remains the capability token (mTLS on the event API would be a
further tier, mirroring `load_server_config_mtls` in the webhook module).

### 4a. PWK wizard — authenticate the mutating endpoints

**State today.** The PWK setup wizard (`privacy_witness_kernel/serve_wizard.py`)
binds `0.0.0.0:8788` and is served to the user through the Home Assistant
Supervisor **ingress** proxy (which authenticates the user). Shipped:
`do_GET` and `do_POST` both open with
`_refuse_untrusted_client()`, which answers `403` to any connection that did
not come from the ingress proxy's address (`172.30.32.2`, where the
Supervisor's watchdog probe also arrives), the add-on's own loopback, or an
address listed in `WIZARD_TRUSTED_CLIENT_IPS`. So a malicious sibling add-on,
or SSRF from one, that reaches the port directly on the Supervisor Docker
network can no longer reach `/api/save` (which writes config and mints
`device_key_seed`), `/api/restart-ha`, `/api/test-camera` or the
`/api/mesh/pair/*` proxies. **The residual:** it is an address check, not a
Supervisor-session check. Anything that can originate a connection from
`172.30.32.2` or from inside the add-on is trusted, and the request itself
carries no proof that Home Assistant authenticated a user.

**Design to close the residual.** Verify that a mutating request actually arrived through
the authenticated ingress path rather than directly on the port — the robust
form is to require the Supervisor-injected ingress session (HA sets an
`X-Ingress-Path`/session the add-on can validate against `SUPERVISOR_TOKEN`),
and/or require a per-install wizard bearer token minted at first run and handed
to the browser only through the ingress-authenticated page. Fail closed on a
direct-port request. This needs live add-on testing (a wrong cut either locks
the wizard out or gives false assurance), which is why it is tracked here rather
than patched blind. Binding to loopback is not sufficient on its own — the
Supervisor reaches the add-on over the Docker network, not loopback.

---

## 5. Seed strength

**Shipped 2026-08 (#1565).** `signing_key_from_seed` dispatches on a prefix.
A seed of the form
`seed-argon2id:v1:m=<KiB>,t=<iters>,p=<lanes>:<salt-hex>:<passphrase>`
(`ARGON2_SEED_PREFIX` in `src/lib.rs`) is derived with the memory-hard
**Argon2id** KDF, so a memorable passphrase is no longer enumerable offline
the way a single fast hash allows. The cost parameters ride inside the seed
string and are bounded on parse, so a typo'd or hostile seed cannot exhaust
memory or hang device-open. Everything *without* the prefix falls through to
the exact legacy derivation (one unsalted SHA-256 behind the 32-character
minimum), so every existing device identity is byte-for-byte unchanged —
that is the versioning: the memory-hard format carries its own `v1` tag and
the legacy form is simply "no prefix". `make_argon2id_seed` builds a seed
from a passphrase with a fresh random salt at interactive defaults, and
`validate_new_seed_strength` refuses a bare short or low-entropy passphrase
for a *new* device. As of 2026-09-06 `break_glass init` applies that check
when it creates a new database (an existing database opens as before, so no
provisioned device is locked out); `witnessd` first run and the HA add-on
wizard do not call it yet.

**Still tracked:** the memory-hard form is opt-in; `witnessd` first run and
the HA add-on wizard still accept any legacy seed and no provisioning flow
steers a human-typed passphrase into the Argon2id form by default. Operators
should keep using full-entropy seeds (`openssl rand -hex 32`) unless they
deliberately choose a passphrase seed.

---

## 6. Regulated-market assurance tier

These are procurement requirements for banking / government / classified, absent
by design in a privacy-first consumer kernel. They belong in a **separate tier**,
not bolted onto the invariants (the kernel's non-queryable, local-ownership,
host-out-of-scope philosophy is structurally at odds with SOC-2 / 800-53
audit-centralization).

| Control | Status | Path |
|---|---|---|
| FIPS 140-2/3 validated crypto | Missing | Build `rustls` on `aws-lc-rs` FIPS mode; validated module for the sealing/signing path |
| HSM / secure-element key custody | Missing on host | §1 item 2 |
| PKI / mutual-TLS device identity | Missing | CA + certificate lifecycle + revocation; SPIFFE/x.509 |
| RBAC + least privilege | Missing | Role model (operator / auditor / admin) atop the quorum |
| Audit export to SIEM (CEF/syslog/OTLP) | Absent from the default build | Opt-in, tier-only export that does not violate non-queryability; built: the read-only FHIR R4-shaped AuditEvent projection behind the off-by-default `audit-projection` feature, [`docs/compliance/SIEM_PROJECTION.md`](../compliance/SIEM_PROJECTION.md); syslog framing is item 7 CP4 |
| Tamper detection + response (host) | Firmware only | Host-side key zeroization on tamper |
| Formal compliance mapping | In part | Part 11, Annex 11, ALCOA+, HIPAA 164.312, US evidence, eIDAS ledgers, C2PA program, BS 10008 and FIPS-vocabulary maps in [`docs/compliance/`](../compliance/README.md); SSP, SOC 2, ISO 27001, NIST 800-53, CC and CJIS remain unmapped |

---

## 7. Advisory gate — triage toward `--deny`

The `cargo audit` job currently fails only on *vulnerabilities*, not on
informational advisories. Making it `--deny unmaintained --deny unsound --deny
yanked` is the goal, but it must be a **deliberate triage**, not a blind flip:
the tree carries the advisories below, and `.cargo/audit.toml` policy requires a
written reachability analysis per ignore (never ignore just to quiet the gate).
Flip the gate only after each is either bumped or given a real justification:

| Advisory | Crate | Class | Note |
|---|---|---|---|
| RUSTSEC-2024-0370 | `proc-macro-error` | unmaintained | build-time proc-macro helper under `c2pa` (`c2pa-export` builds only); not in the runtime binary |
| RUSTSEC-2025-0134 | `rustls-pemfile` | unmaintained | small stable PEM parser; TLS-feature builds only |
| RUSTSEC-2026-0543 | `chrono` | unmaintained | under `c2pa` and its `rasn` ASN.1 crates; `c2pa-export` builds only |

That is everything `cargo audit` reports for the root `Cargo.lock` as of
2026-12-12: three unmaintained crates, none with a fixed release, and no
unsound or yanked entry. Closed since this table was first written: the
unmaintained `pqcrypto-*` crates (RUSTSEC-2026-0161, -0162, -0163 and -0166)
left the tree when the kernel moved to `ml-dsa` and `ml-kem`, and `paste`
(RUSTSEC-2024-0436) left with them; lockfile bumps took the fixed `memmap2`
0.9.12 (RUSTSEC-2026-0186), `rustix` 1.1.6 (RUSTSEC-2026-0486) and `tokio`
1.54.1 (RUSTSEC-2026-0386), all three unsound, and replaced the yanked `spin`
0.9.8, `chacha20` 0.10.0 and `pin-project-lite` 0.2.17 with 0.9.9, 0.10.2 and
0.2.19. On 2026-12-12 the yanked `serde`, `serde_core` and `serde_derive`
1.0.229, `ecdsa` 0.17.0 and `p521` 0.14.0 gave way to 1.0.230, 0.17.1 and
0.14.1, with the fixed `serde_json` 1.0.157 (`SECURITY.md` Group 10).

Toolchain/image supply-chain items handled in this pass: the PWK builder
pins an exact Rust toolchain (was the moving `stable`), every `FROM` in
`privacy_witness_kernel/Dockerfile` carries a literal tag and `@sha256:` digest
(the runtime bases and the build stage, now on Alpine 3.24), and the rustup
installer and the cargo-chef tarball are checked against pinned sha256 values
before they run (`RUSTUP_INIT_SHA256_*`, `CARGO_CHEF_SHA256_*`; 2026-11-06,
#1932, the base moved to 3.22 in the 0.9.1 add-on, and to 3.24 on main in
#2017, which no released add-on carries yet).

---

*This file is the canonical tracker; link findings here rather than restating
them. Update it as items land.*
