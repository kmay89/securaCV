# Break-Glass Protocol (Invariant V)

The break-glass workflow provides quorum-gated access to sealed vault envelopes.
It is designed to be auditable, time-bounded, and usable only with trustee
approval. This document describes the protocol implemented by the
`break_glass` CLI and the kernel data model.

## Overview

The break-glass flow has four phases:

1. **Policy configuration**: Store an `n-of-m` trustee quorum policy in the
   kernel database.
2. **Request creation**: Generate a time-bucketed unlock request and share the
   request hash with trustees.
3. **Trustee approvals**: Trustees sign the request hash and produce approval
   files.
4. **Authorization + unseal**: An operator authorizes the request with the
   approvals, receives a time-bounded token, and unseals the envelope.

Every authorization attempt logs an immutable receipt (granted or denied), and
tokens are only valid for a specific envelope + ruleset + time bucket.

**Scope note — event exports.** The quorum gate is mandatory for sealed vault
envelopes and unsealing. For the privacy-filtered *event artifact*
(`export:events`), break-glass is one of two authorization modes: the owner may
also self-export it with the device key seed alone
(`export_events --self-export`), in which case the signed export receipt is
labeled `auth_mode: "self_export"` instead of `"break_glass"` (see
`spec/evidence_envelope.md` §8). Vault access never has a self-service path.

## Policy configuration

The quorum policy is stored in the kernel database and must be configured
before any authorization can occur.

```bash
DEVICE_KEY_SEED=devkey:your-seed \
  break_glass policy set \
  --threshold 2 \
  --trustee alice:0123... \
  --trustee bob:4567... \
  --db witness.db
```

Each trustee entry is `id:HEX_PUBLIC_KEY`, where the public key is the
hex-encoded 32-byte Ed25519 verifying key. The policy is required by
`break_glass authorize` and by receipt verification (`break_glass receipts`).

## Policy changes — quorum-gated

Configuring a policy on an **empty** database is the bootstrap: there is no
quorum yet to consult, so the device key seed alone suffices, and the change
is recorded as a bootstrap in the policy-change history.

**Changing a live policy — roster, threshold, or `vault.crypto_mode` — is
quorum-gated**: it requires `n` distinct approvals from the *current*
trustees, signed under a dedicated policy-change domain (disjoint from unlock
approvals, so neither consent can stand in for the other). Without this gate,
one actor holding the device key seed could replace the roster and then
satisfy "quorum" with keys they minted (Invariant V; design rationale in
`spec/quorum_unseal_v2.md` §3.1).

```bash
# Operator: write a proposal file carrying the FULL current + proposed policies
break_glass policy propose \
  --threshold 2 --trustee alice:0123... --trustee bob:4567... \
  --output change.proposal --db witness.db

# Each current trustee: review the displayed diff, then sign.
# The tool recomputes the change hash from the proposal's full contents —
# a tampered proposal is refused, not signed.
break_glass policy approve \
  --proposal change.proposal --trustee alice \
  --signing-key alice.tkey --output alice.policy-approval

# Operator: apply with the collected approvals (within the same
# 10-minute freshness window the proposal was created in)
break_glass policy set \
  --threshold 2 --trustee alice:0123... --trustee bob:4567... \
  --approvals alice.policy-approval,bob.policy-approval --db witness.db
```

Every accepted change (bootstrap included) appends a chained, device-signed
record to the **policy-change history** (`break_glass policy history`
verifies and prints it), carrying the full previous and new policies and the
approvals, so an audit can reconstruct the roster's lineage and tie each
receipt's `policy_commitment` to the era that produced it. The record binds a
commitment to the authorizing approvals **inside** the signed payload, and the
audit **authenticates the whole ledger** before trusting any era: it checks the
hash chain, the device signature, that the recorded approvals match the signed
commitment, and that every non-bootstrap transition actually carries its prior
era's N-of-M consent. A fabricated era therefore cannot launder a forged
receipt — a device-key holder can sign a row but cannot manufacture the prior
trustees' consent.

Guided setup (`break_glass init` + `trustee enroll`) commits the policy once
the roster is **complete** — enrollment before that point edits only the
draft, never a live policy. Growing or shrinking a live roster afterwards is
an ordinary quorum-gated policy change.

Honest scope note: within the threat model's host-trust boundary this gate is
a procedural and audit control — an actor with host access can still rewrite
database rows out of band, but such a rewrite leaves no valid history record.
Making the quorum the *cryptographic* lock is the threshold-custody tier
(`docs/security/ENTERPRISE_CUSTODY.md` §1).

The policy also carries **vault crypto settings**. `vault.crypto_mode` controls
how v2 vault envelopes protect their per-object DEK:

- `classical`: master-key wrap only
- `pq`: ML-KEM (FIPS 203) encapsulation + KDF-derived DEK
- `hybrid`: both classical wrap and ML-KEM — the DEK is derived from the
  ML-KEM shared secret *and* a master-key-wrapped classical secret, so an
  envelope opens with both or not at all (`kem_alg: hybrid-ml-kem-768`;
  envelopes written as `ml-kem-768` with a wrap of the DEK itself are the
  earlier either-secret shape and remain readable)

If `vault.crypto_mode` is omitted, it defaults to `classical`.

## Request creation

An unlock request binds the envelope id, ruleset hash, purpose, a 10-minute
time bucket, and the **operator context** (`spec/quorum_unseal_v2.md` §3.6):
the printed name of the person asking (`--requested-by`), a structured
reason code from a closed vocabulary (`--reason`; the list is enumerated
once, in `REASON_CODES` in `src/break_glass/core.rs` — codes name the
process a disclosure serves, never a claim about what the evidence will
show), and optionally a case reference (`--case-ref`) and a claimed
requester public key (`--requester-key`). All of it is bound into the
request hash, so trustee consent covers exactly who asked and why. Write
the full request context to a file for trustees:

```bash
break_glass request \
  --envelope envelope_id \
  --purpose "incident response" \
  --requested-by "Alice Operator" \
  --reason incident-review \
  --case-ref case-2026-0042 \
  --ruleset-id ruleset:v0.3.0 \
  --output-request unlock.request
```

Every consent-bound text field (envelope id, purpose, requester name, case
reference) is capped at 512 bytes and may not contain control characters,
line or paragraph separators, or Unicode format and default-ignorable code
points (bidirectional controls, zero-width and other invisible characters,
variation selectors, the TAG block) — these strings are shown to trustees
before they sign and rendered into the permanent record, so no field may
forge a line or hide a character, and two names that differ only by an
invisible code point cannot hash differently while rendering identically.
Tools display them through `display_safe`, which neutralizes anything a
record from another build could carry; the served console's `displaySafe`
mirrors the same code-point set.

Send trustees the **context file** (format `securacv-unlock-request:v2`),
not a bare hash — their tool can then show them exactly what they are
consenting to. v1 files from older tools are still accepted, with a notice
that they carry no operator context; a file claiming v1 while carrying
context fields is refused (the v1 hash cannot bind them). (Without
`--output-request` the CLI still prints the request hash for the legacy
flow.)

**Approvals redeem only in the bucket the request was opened in.** A
request whose 10-minute window has rolled over is denied at authorization
with a full receipt (no trustees recorded as used) — approvals collected in
bucket T cannot be banked and spent later, and a served session cannot hold
a request open across windows. The custody epoch's cooling-off (below)
layers ON TOP of this rule as explicit receipted state: approvals still
expire with the request bucket, and the token's single redemption bucket
moves to the not-before; the redemption window itself is never widened.

## Trustee approvals — sign what you see

Each trustee's own tool recomputes the request hash locally from the context
file's fields, displays the decoded request (envelope, purpose, ruleset, UTC
validity window), and only then signs with the trustee's local Ed25519 key.
A context file whose fields do not hash to its claimed request hash is
refused, not signed — so a relay that swaps the displayed meaning while
keeping the hash gets caught at the trustee's machine, and a "just sign this
hash" social-engineering call has nothing the tool will accept.

```bash
break_glass approve \
  --request unlock.request \
  --trustee alice \
  --signing-key /path/to/alice.tkey \
  --output alice.approval
```

`--request-hash <hex>` remains available for compatibility; it is **blind
signing** — the tool cannot show what it authorizes — and prints a warning
saying so. (Design rationale: `spec/quorum_unseal_v2.md` §3.2.)

On the served console, the trustee signing link carries every field the hash
binds (as the server normalized them) and the signer page recomputes the
request hash from those fields in the browser before enabling the signature;
Sign ships disabled and is enabled by exactly one path — the displayed fields
reproduce the hash. A link whose fields do not produce its hash is refused,
and so is a link carrying only a hash (an older console, or a full link
stripped down in transit): a signature over a number nobody can read is not
consent, and that trustee signs from the request file instead. The link
carries the request fields in clear text and persists in browser history, so
it travels over the trustees' precommitted channel like the request itself.
The status endpoint likewise exposes the bound operator context, so the
served surface shows what the hash covers rather than only the hash.

Approvals are collected by the operator and passed to the authorization step.

## Authorization and token issuance

Authorization checks the approvals against the stored quorum policy, logs a
receipt, and (if granted) issues a token bound to the envelope id and time
bucket. The token is sensitive and **must be written to a file** with
`--output-token`; it is not printed to stdout.

```bash
DEVICE_KEY_SEED=devkey:your-seed \
  break_glass authorize \
  --request unlock.request \
  --approvals alice.approval,bob.approval \
  --db witness.db \
  --ruleset-id ruleset:v0.3.0 \
  --output-token /path/to/break_glass.token
```

`--request <file>` is the preferred input: authorize re-verifies the file
and reproduces the exact hash the trustees consented to, operator context
included. The field flags (`--envelope`, `--purpose`, and the §3.6 context
flags) remain available, but every value must match what `request` used or
the approvals will not count.

The receipt records the purpose and operator context alongside the outcome,
trustees used, and policy commitment — the receipt, not anyone's memory,
answers who asked and why. Verification re-derives the request hash from
those recorded fields and refuses a receipt whose recorded context is not
what the trustees signed.

The approvals recorded on a receipt are those over its request hash, in the
order they were presented. An approval over another hash (a stale file for an
earlier request, handed in beside the right ones) never counts and is neither
committed nor stored; one over this hash from a trustee whose signature does
not verify is recorded but never counted.

## Unsealing

Use the token file to unseal the envelope. The output is written to the
specified output directory (default: `vault/unsealed`) with restricted file
permissions.

```bash
DEVICE_KEY_SEED=devkey:your-seed \
  break_glass unseal \
  --envelope envelope_id \
  --token /path/to/break_glass.token \
  --db witness.db \
  --ruleset-id ruleset:v0.3.0 \
  --vault-path vault/envelopes \
  --output-dir vault/unsealed
```

`unseal` needs the device key seed, not only the database key: redeeming a
token writes a device-signed receipt (below), so a holder of the database key
alone cannot redeem one.

Name who receives the file with `--recipient-file r.json`
(`{"name": …, "organization"?: …, "key"?: …}`, preferred: it stays out of
shell history) or `--recipient-name` / `--recipient-org` / `--recipient-key`.
The recipient is **declared** — the device does not check who received the
file — and is validated before anything is spent.

After the burn and a successful decrypt, and before any byte is written, the
device appends one more signed row, `Unsealed { redemption_entry_hash,
plaintext_commitment, recipient_commitment? }`: the device decrypted that
redemption's envelope to the plaintext the salted commitment fixes. The
salts exist only in the **handoff sidecar** written beside the file
(`<envelope>.raw.securacv-handoff.json`, 0600), never in the database, so the
never-pruned ledger holds no media fingerprint and no recipient name. The
order is fail-closed: before the burn an earlier sidecar at the output path
is moved aside — restored on any later failure, deleted once the new unseal
succeeds — and the sidecar path is proven writable (a failure refuses with
nothing recorded); the `Unsealed` row, then
the sidecar, then the `.raw` — a failure at any step discards the cleartext
and writes nothing (`docs/handoff_sidecars.md` names every message). Anchor
the disclosure record afterwards (`log_anchor … --subject
break_glass_receipt_head`), not the media digest.

A file at `<output-dir>/<envelope>.png` is read as the frame PNG of an
earlier unseal and follows the sidecar's rule, in every build: moved aside
before the burn, restored if nothing is released, deleted once a new release
succeeds. A directory at that path refuses the unseal with nothing recorded.
With `--c2pa-png` (Cargo feature `c2pa-media`) the declared frame size is
held, before the burn, to the number of bytes the envelope holds, and the
PNG is written after the release as a step of its own: a failure there
leaves the release standing and says so
([`c2pa_witness_profile_v1.md`](c2pa_witness_profile_v1.md) §13).

**Upgrade order.** `Unsealed` is a new receipt variant: a reader built before
it fails on such a row, and a `witnessd` of that era boots into safe mode.
Upgrade `witnessd`, `break_glass`, `log_verify`, `envelope_verify`,
`court_export` and every observer host before the first unseal recorded by
this build — the same rule `TokenRedeemed` carried.

### Redemption — single use, recorded twice

A token is spent exactly once, and the spending is recorded **before any
cleartext exists**, in one transaction, in this order (and the decrypt is
recorded once more, by the `Unsealed` row above):

1. **Burn.** The token's nonce is inserted into the unsigned
   `consumed_break_glass_tokens` table. A nonce already there, or already
   shown redeemed by the receipt chain, is refused.
2. **Receipt.** A `TokenRedeemed { nonce, receipt_entry_hash }` row is
   appended to the `break_glass_receipts` chain, device-signed under the
   receipt domain and hash-linked like every other receipt. It restates the
   `Granted` receipt it redeems — envelope, ruleset, request hash, policy
   commitment and the grant's bucket — names no trustee and carries no
   approvals: consent was given once, on the grant.

The burn table alone was the open item in the 2026-11 pass: it is unsigned,
so an actor with a database handle and no signing key could delete the row
and present the token again while its bucket was still live. The signed row
closes that — the gate refuses any nonce the chain already shows redeemed,
whatever the unsigned table says — and the verifier (below) treats a burn
without a row, or a row without a burn, as a failure, not a quiet pass.

Honest scope note: a redemption row at the chain **tail** can be dropped
together with its burn row without breaking any hash in the middle. The
ledger walk cannot see that; the anchored receipt head (`log_anchor`,
`BreakGlassReceiptHead`) can, which is why the head is anchored at ceremony
close. Inside the host-trust boundary this remains a procedural control
(`docs/root_paradox.md`); it is now a signed record rather than an unsigned
one.

## Auditing receipts

Receipts form an append-only, signed chain in the kernel database. Use the
`break_glass receipts` command (or `log_verify`) to validate the chain and
confirm that approvals align with the stored quorum policy. An approval that
does not count (over another request hash, from a trustee outside the
receipt's policy era, or with a signature that does not verify) is skipped,
never a failure, on every outcome: a `Granted` receipt still needs `n`
distinct valid approvals and must name exactly the trustees whose approvals
verify. Verification
also re-derives each receipt's request hash from its recorded purpose and
operator context. The audit path tolerates a receipt that recorded no
context (a pre-§3.6 build's row has nothing to bind and is reported as it
is), but the unseal gate does not: a `Granted` receipt without a recorded
purpose and request bucket is refused before any cleartext is released,
because every receipt this build writes records both, so that shape is
either an older build's token or a re-signed row with the consent-bound
context stripped. Either way the remedy is to re-authorize.

Every walk of the chain — `break_glass receipts`, `log_verify`, the boot
verification in `witnessd`, and the evidence-envelope verifier — also checks
token redemptions, and fails (`FailureKind::TokenRedemption`) when:

- one nonce is redeemed twice, or one `Granted` receipt is redeemed by two
  nonces (a grant mints exactly one token);
- a `TokenRedeemed` row names a receipt hash that is not an earlier
  `Granted` receipt, restates that grant's envelope, ruleset or request hash
  wrongly, is stamped outside the grant's redemption bucket (the grant's
  bucket, or under a custody-epoch delay the not-before bucket), or carries
  approvals or named trustees;
- on a live database, a nonce is burned in `consumed_break_glass_tokens`
  with no signed redemption row behind it — a token the ledger shows was
  spent by a build that wrote no redemption rows, or whose row was removed
  from the chain tail — or a redemption row has no burn row (the two are
  written together, so a missing burn row was deleted);
- an `Unsealed` row names no earlier redemption (U1), is the second for one
  redemption (U2), completes the redemption of an `export:events` token
  (U3), does not restate its redemption's envelope, ruleset, request hash or
  bucket (U4), or carries approvals or named trustees (U5);
- a `Vetoed` row names no earlier `Granted` receipt (V1), is the second veto
  of one grant (V2), does not restate the grant's envelope, ruleset, request
  hash or policy commitment (V3), carries approvals or named trustees (V4),
  or misstates whether the grant was already redeemed (V5); or a grant is
  redeemed after its veto (V6).

The policy-aware walks (`break_glass receipts`, `log_verify`, boot
verification) also check, as `FailureKind::PolicyViolation`, that a veto's
signature verifies against the vetoing trustee's key in the grant's policy
era (V7), and that a scheduled receipt's custody terms are the ones that
era's custody epoch implies (the not-before, the emergency threshold met,
every trustee listed to notify). The evidence-envelope verifier and the
browser viewer carry no policy, so, as for the quorum, they check V1–V6
only.

Export receipts that name the Granted receipt whose token authorized them
(`authorizing_receipt`) are checked against this chain by every walk that
holds both ledgers, and fail as `FailureKind::ExportAuthorization`
(`export_authorization`) when (R0) the field is not a 32-byte array, (R1) the
receipt's `auth_mode` is not `break_glass`, (R2) no Granted receipt has that
hash, (R3) the grant is for another envelope than `export:events`, (R4) the
grant was never redeemed, (R5) two export receipts name one grant, or (R6)
the receipt restates an operator context beside it (a quorum export's
operator is its grant's).

An evidence envelope carries the chain but not the burn table, so the last
rule runs only against the database itself. A database unsealed by a build
before redemption rows existed carries burned nonces no row explains; the
verifier names each one. The redeemed count is reported beside the granted
and denied counts.

`break_glass receipts --verbose` additionally prints each receipt's
deterministic human-readable record — printed name, UTC time, and the
meaning of every signature (the 21 CFR 11.50 triad) — so the same receipt
renders as the same record on every tool. A redemption row renders as
`TOKEN REDEEMED`, naming the nonce and the grant it spent; an unseal row as
`UNSEALED`, naming its redemption, with the recipient commitment labeled
"declared by the operator, not verified". The receipts list labels it
`UNSEALED` and the total counts the unseal records.
A veto row renders as `VETOED` (or, recorded after the token was spent,
with "changes nothing"); a delayed grant as `GRANTED-DELAYED` and an
emergency grant as `GRANTED-EMERGENCY` in the list.

## Custody epoch — cooling-off, veto, emergency profile

Design and rationale: `docs/design/custody_epoch.md`
(`spec/quorum_unseal_v2.md` §3.5). Opt-in per policy; a policy without it
behaves, hashes and commits exactly as before.

**Policy.** `break_glass policy propose|set ... --cooling-off <24h|90m|2d|
default|off> [--emergency-threshold N|none]` writes
`custody_epoch {version: 1, delay_s, emergency_threshold?}`: `delay_s` a
positive whole number of 10-minute buckets, at most 30 days (`default` is
24 h); the emergency threshold, if any, with `n < threshold ≤ m`. It is a
policy term, so changing it is a quorum-gated policy change, and it is
committed into the policy commitment every receipt records.

**Request.** Under an epoch, `break_glass request` reads the policy (it
needs `--db` and the device key) and binds one schedule into the request
hash: `delayed {not_before_s}` (suffix `0x02 ‖ le64`) or, with
`--emergency`, `emergency {threshold}` (suffix `0x03 ‖ u8`). The file is
`securacv-unlock-request:v3`. The trustee's `approve` shows the not-before
or the emergency label before signing.

**Bucket rule.** `not_before_s = request_bucket.start + 600 + delay_s`, a
bucket boundary. The gate admits a delayed grant when
`floor(now / 600) · 600 >= not_before_s`, which is exact because both sides
are boundaries. Coarsening can lengthen the delay by up to one bucket and
never shortens it. The token is minted at authorization with its single
redemption bucket `[not_before_s, not_before_s + 600)`; missing that bucket
means re-authorizing.

**Authorization** denies, with a recorded receipt, a request under an epoch
with no schedule, a schedule under a policy with none, a not-before or
threshold the policy does not imply, and an emergency request below its
threshold (`insufficient approvals: x/y (emergency profile)`). A scheduled
receipt records `custody_terms {version: 1, schedule, notify_trustees}`; the list
is every trustee on the roster.

**Gate.** Every token-honoring path (unseal, export, frame sealing,
redemption) refuses a vetoed grant for good and a delayed grant before its
not-before, against the kernel clock.

**Veto.** Any one trustee, signer or not: `break_glass veto --grant <hex>
--trustee <id> --signing-key <id>.tkey --output <id>.veto` (TKG1 or a
plaintext seed; the passphrase from the terminal or `--passphrase-fd`,
never argv or the environment) signs Ed25519 under
`securacv:pwk:break-glass-veto:v1` over the grant's entry hash, into a
`securacv-break-glass-veto:v1` file. `break_glass record-veto --veto
<file>` verifies it against the trustee's pinned key in the grant's policy
era and appends a device-signed `Vetoed {receipt_entry_hash, trustee,
signature, after_redemption}` row. A non-trustee, a bad signature, an
unknown or non-granted receipt, and a second veto are refused with nothing
recorded. **A veto after redemption is recorded with `after_redemption:
true` and changes nothing**: the cleartext was already released.

**Notification and anchoring.** `break_glass pending` lists grants in their
cooling-off or redemption window, each with its not-before, the trustees to
notify, and whether it is vetoed. The device sends no notification;
delivering it over each trustee's precommitted channel is the operator's
duty. `authorize` prints the `log_anchor ... --subject
break_glass_receipt_head` command that fixes the pending grant in time; it
makes no network call and nothing checks that the anchor was taken.

**Console.** The in-browser console unseals in one sitting and answers
`409 custody_epoch_cli_only` under an epoch policy.

**Upgrade order.** Upgrade `witnessd`, `break_glass`, `log_verify`,
`envelope_verify`, `court_export` and every observer host before setting a
custody epoch. An older build ignores the new fields, so its policy and
request-hash re-derivation fails (a reported failure, or safe mode), never
a silent pass.
