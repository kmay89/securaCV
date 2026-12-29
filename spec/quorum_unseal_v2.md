# Quorum & Unseal v2 — Threshold Custody, Ceremony, Spine, Disclosure
Status: Draft v0.1
Intended Status: Design Specification (spec-only; not implemented except where noted)
Author: The Witness Project
Last Updated: 2026-09-06

## 0. Scope and status

This document specifies the target design for the next generation of the
break-glass quorum and unseal process. It is the engineering distillation of
the standards research recorded in
[`docs/security/PROVENANCE_INTEROP.md`](../docs/security/PROVENANCE_INTEROP.md),
and it upgrades — never replaces — the shipped v1 protocol in
[`break_glass.md`](break_glass.md).

**Maturity:** ⚪ spec-only, with four exceptions that are implemented and
normative as of this revision: **quorum-gated policy mutation** (§3.1),
**WYSIWYS approval** (§3.2), and **human-context fields** (§3.6, break-glass
path — see its inline annotation) and the **custody epoch** (§3.5: the
`not_before` delay, the single-trustee veto, the emergency profile — see
its inline annotation) — all documented operationally in
`break_glass.md` — plus **`court export` for event-export bundles** (§5, see
its inline annotation) and the per-device anchoring primitives of §4 (typed
subjects, two-TSA policy). Everything else here is design: treat it as the
agreed direction, not a shipped contract. Known gaps this design closes are
tracked canonically in
[`docs/security/ENTERPRISE_CUSTODY.md`](../docs/security/ENTERPRISE_CUSTODY.md);
this spec is the "how", that tracker is the "whether it shipped yet".

The design is one coherent machine with four layers:

1. a **threshold lock** (quorum custody of key material, §2),
2. a **scripted human ceremony** around it (§3),
3. a **witnessed anchoring spine** under it (§4),
4. a **court-ready disclosure surface** on top (§5).

Nothing in it weakens an invariant (`invariants.md`); every externally
visible artifact adopts a ratified format rather than a bespoke one.

## 1. Design principles

- **The quorum must be the lock, not a gate in front of the lock.**
  Possession of the vault directory must be insufficient to decrypt
  (closes ENTERPRISE_CUSTODY §1).
- **Changing the approver set is at least as hard as what the approvers
  gate.** (Implemented; §3.1.)
- **Humans sign what they see** (WYSIWYS). A bare hash is never the primary
  input to consent. (Implemented; §3.2.)
- **Verify possession, knowledge, and context binding — never face or
  voice.** Real-time deepfake detection is a losing race; the protocol must
  not depend on winning it.
- **Attribution is sacred.** Authorization is always individual, per-trustee
  signatures. Threshold *signing* (e.g. FROST) is never the authorization
  record.
- **Time is a defense.** Deliberation windows with unilateral veto beat
  instant execution for a process whose entire purpose is exceptional.
- **No automated agent may construct, transmit, or approve a break-glass
  artifact.** Approval authority is human and non-delegable. AI assistance
  ends where consent begins.
- **Fail closed, receipt everything, anchor the receipts.**

## 2. Layer 1 — Threshold custody (the lock)

### 2.1 Key hierarchy

v2 introduces a **vault KEK** between trustee custody and the existing
master key, which still wraps the per-envelope DEKs:

```
trustee shares (n-of-m, Pedersen VSS)  ──reconstruct──►  KEK (k, r)
KEK ──opens──► MKC1 custody container ──► master key + ML-KEM-768 decapsulation key
master key / ML-KEM key ──unwrap / decapsulate (unchanged)──► per-envelope DEK ──decrypts──► envelope payload
```

- The KEK is split n-of-m with **Shamir secret sharing hardened by
  verifiable secret sharing** (Feldman or Pedersen commitments). Raw Shamir
  is rejected: its silent-wrong-reconstruction failure mode is an
  operational hazard the VSS commitments eliminate (any share is provably
  valid or invalid against the public commitments, at issuance and at every
  unseal). This design uses **Pedersen** commitments over ristretto255.
  Feldman's public `k·G` would give a quantum adversary the KEK from the
  policy alone. The KEK is a fresh scalar pair `(k, r)` that wraps the
  existing master key and the ML-KEM-768 decapsulation key, so every sealed
  envelope stays byte-identical.
- VSS commitments are recorded in the receipt chain at the issuance
  ceremony (in the quorum-approved, device-signed policy history:
  `custody.kek`).
- Every share lives in a **self-describing envelope** (split UUID, n, m,
  share index, checksum, digest of the master secret — the SLIP-0039
  lesson): a share found in a drawer years later identifies itself and its
  quorum. The digest of the master secret is the share's KEK commitment
  `C_0 = k·G + r·H` (perfectly hiding; it costs no entropy).
- Shares are **encrypted at rest to a separate recipient key that the
  trustee binds to their signing key by signature, or wrapped at rest under
  the trustee's passphrase**. An Ed25519-derived key is rejected: FIDO2
  signing credentials cannot perform ECDH, and conversion cannot carry
  ML-KEM.
- Reconstruction happens **only in memory inside the unseal gate**, after
  quorum authorization, and is zeroized immediately after DEK unwrap — the
  KSK storage-master-key model; "split knowledge" in the FIPS 140-3 /
  ISO/IEC 19790 sense of the term (no FIPS level or module validation is
  claimed; `docs/compliance/fips_140_3_vocabulary.md`).

### 2.2 Post-quantum layer

The ML-KEM-768 decapsulation key is **wrapped under the vault KEK** inside
the custody container (`MKC1`), so it is under the identical n-of-m custody
as the classical layer. A seed split was rejected: the decapsulation keys of
existing vaults have no recorded seed, and the Rust binding in use exposes no
seed-based key generation. When a standardized threshold KEM exists, it
replaces this wrap without changing the envelope format.

### 2.3 Two quorums

Following the KSK operational/recovery pattern:

- **Operational quorum**: the existing trustees, threshold n, used for
  unseal.
- **Recovery quorum**: a higher-threshold, organizationally independent set
  holding escrow shares of the same KEK (e.g. 5-of-7 vs the operational
  3-of-7), for trustee-set loss. Enrollment, storage, and exercise of the
  recovery quorum are ceremonies (§3.4) with their own receipts.

### 2.4 Share lifecycle

- **Proactive resharing is a first-class ceremony from day one** (same KEK,
  new polynomial, old commitments marked revoked in the receipt chain),
  triggered by any personnel change or by the liveness process below —
  trustee sets decay; the design assumes it.
- **Liveness attestations**: quarterly, each trustee signs a nonce;
  the verifier warns when the count of demonstrably live trustees
  approaches n.
- **Revocation**: `policy revoke-trustee` emits a signed policy-change
  receipt and forces resharing before the next unseal.

### 2.5 Consumer tier (before/without enrolled custody trustees)

Installs that do not enroll custody trustees get the cheap step first:
`master.key` wrapped under an Argon2id passphrase or a TPM/PKCS#11 KEK held
**outside** the vault directory — possession of the vault files alone stops
being sufficient (ENTERPRISE_CUSTODY §1 item 2). This tier is honest about
what it is: single-custodian confidentiality, quorum-gated authorization.

## 3. Layer 2 — The approval protocol (the ceremony)

### 3.1 Quorum-gated policy mutation *(implemented)*

Changing the trustee roster, the threshold, or vault crypto settings when a
policy already exists requires approvals from the **current** quorum:

- A **policy-change proposal** binds the current policy's commitment, the
  proposed policy's commitment, and a time bucket. Its hash is signed by
  trustees under a dedicated domain
  (`securacv:pwk:policy-change-approval:v1`) — disjoint from unlock-request
  approvals, so neither signature can stand in for the other.
- `policy set` verifies ≥ n distinct current-trustee keys over the proposal
  hash, where the previous-policy commitment is **recomputed from the stored
  policy**, never trusted from the proposal file.
- **Bootstrap:** on a database with no policy, device-key-only configuration
  is permitted (there is no quorum yet to consult) and the stored history
  row records that fact visibly.
- Every accepted mutation appends a **policy history record** (previous and
  new policy JSON, proposal hash, the approvals, device signature), so an
  audit can reconstruct the roster's full lineage and tie each break-glass
  receipt's `policy_commitment` to the era that produced it.

Rationale: without this gate, one actor holding `DEVICE_KEY_SEED` could
replace the roster and satisfy "quorum" with keys they minted. Every system
surveyed (IANA KSK, HSM quorum administration, MPC custody policy engines)
makes approver-set mutation at least as hard as the act the approvers gate.

### 3.2 WYSIWYS approval *(implemented)*

The dynamic-linking half of the protocol was already present: the request
hash binds envelope + ruleset + purpose + time bucket, so any change
invalidates approvals. v2 adds the display half:

- `request` emits a **request-context file** containing every field plus the
  derived hash.
- `approve --request <file>` **recomputes the hash locally from the
  fields**, verifies it against the file's claimed hash, displays every
  decoded field (envelope, purpose, ruleset, UTC window), and only then
  signs. The trustee's tool — not the requester — is the source of what is
  being consented to.
- Hash-only input (`--request-hash`) remains for compatibility and prints a
  loud blind-signing warning naming the risk.

This neutralizes the two documented top attack paths at once: a deepfaked
"urgent — sign this hash" call fails against a tool that wants full context,
and a compromised operator machine fails because each trustee independently
recomputes the hash from displayed fields (the Bybit lesson).

### 3.3 Human protocol (normative once implemented)

- Requests travel as **full context over channels precommitted at
  policy-set time** — never as bare hashes over voice or video.
- Nothing is signed on the strength of a live call. A call may *initiate*;
  consent flows only through the trustee's own tool.
- Each trustee registers a **verification phrase and a duress phrase** at
  enrollment (hashed into the policy record). Face and voice are never
  identity signals.
- **No automated agent** may construct, transmit, or approve a break-glass
  artifact; agent output may inform a human, never substitute for one.

### 3.4 Ceremony mode

For high-stakes unseals and all custody ceremonies (issuance, resharing,
recovery):

- The ceremony **script is hash-committed before approvals are gathered**;
  the script hash rides inside the signed request hash, so consent covers
  the procedure, not just the object.
- Steps are walked in order; deviations become **first-class exception
  receipts** rather than notes.
- An optional **non-trustee witness principal** co-signs "observed,
  exceptions as listed" — the KSK internal-witness role.
- The receipt head is **anchored (RFC 3161) at ceremony close**.
- A sanitized transcript is exportable. A ceremony runbook
  ([`docs/security/CEREMONY_RUNBOOK.md`](../docs/security/CEREMONY_RUNBOOK.md))
  and a Custody Practice Statement template
  ([`docs/security/CUSTODY_PRACTICE_STATEMENT_TEMPLATE.md`](../docs/security/CUSTODY_PRACTICE_STATEMENT_TEMPLATE.md),
  modeled on the KSK DPS) make deployments assessable. *(Both published. The
  runbook is procedure over the shipped v1 `break_glass` commands; the
  ceremony-mode mechanics above — hash-committed script, exception receipts,
  witness co-signature, anchor at close — remain design until they land in
  code, and the runbook badges every such step as procedural rather than
  enforced.)*

### 3.5 Token semantics and cooling-off

*(Implemented as the opt-in custody epoch — PR M; design
[`docs/design/custody_epoch.md`](../docs/design/custody_epoch.md), contract
`break_glass.md` "Custody epoch". Built: the delay as a policy term (24 h
by default for a policy that opts in; existing policies unchanged), bound
into the request hash and enforced at the unseal gate in whole 10-minute
buckets; the signed single-trustee veto as a device-signed row; the
emergency profile; the notify list on every scheduled receipt and
`break_glass pending`. Procedural, not code: delivering the notification
(the device sends nothing) and anchoring the authorization receipt
(`authorize` prints the `log_anchor` command; nothing runs it). The
default-on wording below is the target; as built, the epoch is opt-in per
policy so no existing deployment changes retroactively.)*

- Tokens are **single-use** (durably consumed at the unseal gate —
  implemented) and bucket-bounded as in v1. Redemption is recorded twice,
  burn first: the nonce goes into the unsigned anti-replay table, then a
  device-signed `TokenRedeemed { nonce, receipt_entry_hash }` row is appended
  to the receipt chain, restating the `Granted` receipt it spends — so a
  deleted burn row does not reopen a token, and every chain walk fails on a
  nonce redeemed twice or a burn with no signed row behind it
  (`break_glass.md`, "Redemption"). What the walk cannot see — a redemption
  row dropped from the chain **tail** with its burn row — is what anchoring
  the receipt head (§3.4) is for.
- v2 adds a default-on **`not_before` delay** (default 24 h) between
  authorization and unseal, with:
  - notification of **all m trustees** (signers and non-signers) over their
    precommitted channels,
  - a **single-trustee signed veto** that cancels the token (n to open, 1 to
    stop — the asymmetry is the point),
  - prompt anchoring of the authorization receipt, so the pending unseal is
    externally fixed in time,
  - an **emergency profile** with a higher threshold (e.g. m-of-m) that
    bypasses the delay under a distinctly labeled receipt: speed costs
    consensus; it is never forbidden.
- Dead-man / auto-unseal mechanisms are **rejected**: automatic disclosure
  without distributed consent violates Invariant V.

### 3.6 Human-context fields *(implemented for break-glass)*

Unseal and export record, inside the signed receipts (and only there —
Invariants II/III):

- a **structured reason** (short vocabulary + free text),
- an **operator principal** (display name, optional registered key),
- and receipts gain a deterministic **human-readable rendering** — printed
  name, UTC time, meaning of each signature (the 21 CFR 11.50 triad).

*(Implemented on the break-glass path: `OperatorContext` — requester name,
closed `REASON_CODES` vocabulary, optional case reference and claimed
requester key — binds into the request hash so trustee consent covers it,
is recorded inside the signed receipt, is re-derived at audit and at the
unseal gate (a receipt whose recorded context does not re-derive its
consented hash is refused), and renders deterministically via
`BreakGlassReceipt::render_human`. Operationally documented in
`break_glass.md`. A quorum export receipt names its operator principal **by
reference** — `authorizing_receipt`, the Granted receipt whose recorded
context the trustees approved — and never restates it; a self-export may
carry the owner's **declared** `context.operator`.)*

### 3.7 Trustee credentials

- Baseline: trustee signing keys are **Argon2id-passphrase-wrapped at rest**
  (two-component consent; converges with ENTERPRISE_CUSTODY §5).
  *(Shipped as a tool, not enforced: `break_glass trustee keygen` /
  `trustee wrap` write a TKG1 file — the MKG1 keyguard layout under the AAD
  domain `securacv-trustee-key-v1`, bound to the trustee id and public key —
  and the passphrase comes from the terminal or `--passphrase-fd`, never argv
  or the environment. A plaintext key still signs, with a warning. The policy
  records nothing about wrapping, because the hub cannot check it.)*
- Policy knobs: **hardware-held trustee keys** (FIDO2/PIV/OpenPGP,
  non-exportable, touch-gated), enforced per-trustee at authorize; and
  **enrollment attestation** recorded beside the trustee entry and surfaced
  in receipts.

## 4. Layer 3 — Anchoring and witnessing (the spine)

- An **RFC 9162 §2.1.1 Merkle tree** (0x00/0x01 domain separation) is
  maintained over the same sealed-event hashes as the linear chain. The
  break-glass and export receipt-chain heads are included as ordinary
  leaves — cross-binding all chains so the audit trail cannot be truncated
  independently (ENTERPRISE_CUSTODY §2).
- The head is emitted as a **C2SP tlog-checkpoint signed note** (origin,
  decimal size, root). A signed `(size, root)` pair can detect rollback; a
  bare head hash cannot.
- Every hub/Canary runs a small **tlog-witness endpoint**; fleet peers
  cross-cosign each other's checkpoints on the sealing cadence. The freshest
  cosigned checkpoint, stored outside the DB, is the **fail-closed
  high-water-mark** for `run_full_verify`. No metadata leaves the home.
- The hub aggregates per-device heads into **one fleet checkpoint**; only
  that aggregate goes outward: RFC 3161 to two TSAs (one eIDAS-qualified,
  one independent) plus **OpenTimestamps** as a trust-kind-independent leg.
  Public witness networks / Sigsum are enterprise-tier opt-ins with a
  rotatable origin. *(Implemented in part: typed anchor subjects, anchor
  policy with declared roles, anchor-all, distinctness check; OpenTimestamps
  leg implemented for per-device subjects (`docs/design/opentimestamps_leg.md`);
  the fleet-aggregate checkpoint remains design.)*
- Each anchor seals a **clock-provenance event** (the measured device-clock
  vs TSA `genTime` offset) — the direct rebuttal to timestamp challenges.
  *(Implemented: `witnessd` seals one device-signed, hash-chained record per
  anchor row into the never-pruned `clock_provenance` ledger, whose head is
  the anchor subject `clock_provenance_head`; `log_anchor verify`,
  `run_full_verify` and `court_export` check it.
  `docs/design/clock_provenance.md`.)*
- Verification trust is a **tlog-policy file** (device-key pin + witness
  quorum). Without one, `run_full_verify` reports "self-consistent,
  identity unverified" — vocabulary deliberately aligned with C2PA's
  Well-Formed / Valid / Trusted tiers.
- `log_review attest` lets a named principal sign
  `(reviewed_through_head, count, findings)` — simultaneously the GxP
  audit-trail-review artifact and a second, human-signed monotonic floor.

## 5. Layer 4 — Disclosure surface (the product of an unseal)

- Every unseal emits **per-file handoff sidecars** (SHA-256 + disclosure
  receipt naming recipient, purpose, approvals, anchor reference) so
  downstream chain-of-custody systems dock onto ours with a verifiable seam.
  *(Implemented: `break_glass unseal`, the console, the drill and
  `export_events` write `<file>.securacv-handoff.json` — the device-signed
  grant, redemption and `Unsealed` record (or export receipt) verbatim, a
  salted plaintext commitment, a declared recipient fixed by a salted
  commitment, anchors referenced by token hash; `handoff_sidecar emit |
  verify | redact`. Guide: `docs/handoff_sidecars.md`; design:
  `docs/design/handoff_sidecars.md`.)*
- **`court export`** assembles the litigation bundle: media in native
  container; digests; chain excerpt; receipts rendered as a
  custody-and-control record; both timestamp tokens; auto-filled draft
  FRE 902(13)/(14) certifications (28 U.S.C. § 1746 form); the versioned
  plain-English system description (the "silent witness" foundation);
  per-file acquisition-metadata sheets (SWGDE practice); and a
  VERIFICATION file whose steps need only `sha256sum` and `openssl`. It
  refuses — or loudly warns — when the covered period is unanchored.
  *(Implemented for event-export bundles: the `court_export` tool packages a
  verified bundle with custody/identity binding, anchor tokens, certification
  drafts, and an explicit unanchored warning — `docs/court_export.md`. Vault
  unseal outputs remain design; OpenTimestamps proofs are packaged in the court
  kit.)*
- Exports optionally carry the frozen **C2PA witness-manifest profile**:
  COSE claim under a self-signed X.509 wrap of the device key, exactly one
  hard binding, `c2pa.created` with capture provenance bound to
  `ruleset_hash`, **typed declared redactions** with region maps for privacy
  filtering, the sealed original as an ingredient by claim-signature hash
  only, RFC 3161 countersignature — and nothing else: no EXIF/GPS, no
  thumbnails, no soft bindings, no precise event times. Stock validators
  report *Valid*; relying parties elevate to *Trusted* by pinning the device
  certificate.
  *(Implemented for export sidecars as profile v1:
  [`c2pa_witness_profile_v1.md`](c2pa_witness_profile_v1.md) — 24 numbered
  rules, written by `export_events --c2pa`, checked by `c2pa_profile` and
  `export_verify`, pinned by a committed fixture. The RFC 3161
  countersignature is in, as revision 1: opt-in at export through the
  kernel's TSA client (`--c2pa-tsa`), or detached over the sidecar bytes for
  an offline export, checked by rule 24 against a pinned TSA anchor; an
  export with no TSA carries none. Disclosed frames are in, as revision 2:
  `break_glass unseal --c2pa-png` (feature `c2pa-media`) writes the released
  frame as a lossless PNG with an embedded manifest, `c2pa.opened` on a
  manifest-less parent ingredient named from the device-signed `Unsealed`
  record, checked by rules 25 to 29; the parent is named by a derived
  instance id rather than by claim-signature hash, which the `c2pa` crate
  cannot write for a manifest-less ingredient, and no stock validator has
  read a frame manifest. Typed redactions are written when declared but no
  privacy filter produces them yet, and "report *Valid*" has been
  observed for one stock validator on one manifest: `c2patool` 0.29.1 on
  the fixture, *Trusted* when handed the device CA (§6, CC2). For any other
  validator it is still the expectation.)*
- Machine **claims** ("person detected") are packaged separately from
  machine **recordings**, with per-ruleset validation sheets keyed to
  `ruleset_hash` (the durable answer to expert-reliability scrutiny of
  analytic output).

## 6. Sequencing

1. Gate fixes: §3.1 + §3.2 *(done)*, §3.6 fields *(done for break-glass)*,
   ceremony/runbook docs *(done — `docs/security/CEREMONY_RUNBOOK.md` and
   `CUSTODY_PRACTICE_STATEMENT_TEMPLATE.md`; the §3.4 ceremony *mode* in code
   is not, and stays on this line)*.
2. `court export` + anchoring upgrades (§5, §4 anchor items) *(anchoring
   upgrades: in part)*.
3. Merkle tree, checkpoints, fleet witnessing, tlog-policy, `log_review`.
4. Token delay/veto (§3.5) + trustee-credential hardening (§3.7).
   *(§3.5 done as the opt-in custody epoch — PR M, see its annotation;
   notification delivery and prompt anchoring stay procedural. §3.7: TKG1
   key wrapping done; hardware keys are not.)*
5. VSS-Shamir threshold wrap with resharing (§2) — the one large build;
   everything before it makes it meaningful (in progress: the core, share
   envelope and KATs — PR S; nothing is wired).
6. C2PA profile (§5). *(In part: profile v1 — the spec, the device-CA
   binding, the `org.securacv.witness_v2` assertion, the derived instance
   id, the `c2pa_profile` checker, the `export_events` and `export_verify`
   wiring and the fixture — CC1; a scheduled, never-required job that runs
   the stock `c2patool` over the fixture and holds its display to a
   committed record, confirmed from its first run (`c2patool` 0.29.1:
   *Valid*, and *Trusted* with the device CA pinned) — CC2; the RFC 3161
   time stamp on the claim signature through the kernel's TSA client, the
   detached offline flow, rule 24 and the time-stamp line (profile revision
   1) — CC3; disclosed frames, `break_glass unseal --c2pa-png` writing a PNG
   whose embedded manifest binds the release's signed `Unsealed` record,
   with the frame rules 25 to 29, the frame fixture and two fuzz targets
   (profile revision 2) — CC4. Produced redactions and the court-kit
   section are still to come.)*
7. Enterprise-tier projections (FHIR AuditEvent, CAWG, conformance-program
   and qualified-ledger tracking). *(In part: compliance and tracking maps,
   `docs/compliance/`; the FHIR AuditEvent projection, `audit_projection`
   behind the `audit-projection` feature.)*

## 7. Explicit rejections

Recorded so they are decisions, not omissions: soft bindings
(watermark/fingerprint identifiers); FROST-as-authorization; dead-man
auto-unseal; face/voice trustee verification; per-home-device public
witnessing by default; any AI agent holding approval authority.
