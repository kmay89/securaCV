# Ceremony runbook — custody and break-glass over the shipped commands

Status: Operational runbook v0.1 (2026-09-06)
Scope: procedure over **shipped** tooling — `break_glass`, `break_glass_serve`, `log_anchor`, `log_verify`, and the `SECURACV_VAULT_PASSPHRASE` / `SECURACV_HWM_PATH` environment.
Design source: [`../../spec/quorum_unseal_v2.md`](../../spec/quorum_unseal_v2.md) §3 (ceremony), §4 (anchoring spine), §2 (threshold custody — design).
Tracker: [`ENTERPRISE_CUSTODY.md`](ENTERPRISE_CUSTODY.md). Companion: [`CUSTODY_PRACTICE_STATEMENT_TEMPLATE.md`](CUSTODY_PRACTICE_STATEMENT_TEMPLATE.md) — what a deployment declares; this file is how a declared ceremony is actually run.

The lesson SecuraCV takes from the root-zone KSK ceremonies
([`PROVENANCE_INTEROP.md`](PROVENANCE_INTEROP.md) §1.4) is that credibility
does not come from the mathematics. It comes from a script published before
the room fills, a witness whose only job is to record deviations, an artifact
for every step, and an archive that outlives the people. Some of that is code
in this repository today; the rest is paper. This runbook never blurs the two.

## Control-status badges

Every control statement below carries exactly one badge. There is no unbadged
"must" in this document.

- **CODE** — enforced by the tool today; the badge names the command or the
  refusal that enforces it.
- **PROC** — a human rule today; the badge names the spec section that will
  replace it with an enforced mechanism.
- **GAP** — no tooling exists; the runbook says how to live without it and
  the tracker item that covers it.

## 0. What this is, and what it is not

This is the operator's script for eight ceremonies over one kernel database,
one vault directory, and one trustee roster. It is not a threat model
([`../../spec/threat_model.md`](../../spec/threat_model.md)), not the protocol
specification ([`../../spec/break_glass.md`](../../spec/break_glass.md)), and
not a compliance claim (no ceremony here makes anything "admissible" or
"certified").

Three facts frame every step, stated once so no step has to hedge:

1. **The quorum is an authorization gate, not the cryptographic lock.** The
   vault master key is a single device-local secret — plaintext `master.key`,
   or `master.keyguard` wrapped under one custodian's passphrase. Possession
   of the vault directory (plus the passphrase, in keyguard mode) decrypts.
   What the quorum governs is who may *authorize* a disclosure, and what it
   guarantees is that every attempt leaves a signed, hash-chained record.
   Threshold custody of the key itself is design (`quorum_unseal_v2.md` §2;
   `ENTERPRISE_CUSTODY.md` §1).
2. **Host compromise is out of scope.** Every guarantee holds within the
   host-trust boundary. A host-level actor can rewrite rows; the promise is
   that such a rewrite leaves no valid record — tamper-evident, never
   tamper-proof.
3. **No automated agent constructs, transmits, or approves any artifact in
   these ceremonies.** An assistant may draft the script or explain a
   refusal; consent is human and non-delegable. **PROC** — this rule is not
   enforced by code (`quorum_unseal_v2.md` §1, §3.3).

## 1. Roles

The KSK ceremony roles, mapped onto ours. "Trustee" is the SecuraCV word;
"crypto officer" appears only in this table.

| KSK role | SecuraCV role | Holds | Runs | May not | Status |
|---|---|---|---|---|---|
| Ceremony Administrator | **Operator** | access to `DEVICE_KEY_SEED` on the host | `init`, `trustee enroll`, `policy propose` / `set`, `request`, `authorize`, `unseal`, `receipts`, `doctor`, `db-key` (derives the database key for observers), `log_anchor`, `log_verify` | hold a trustee signing key in the same ceremony | **PROC** — nothing stops one person holding both; the record must say so |
| Crypto Officer | **Trustee** (one of *m*) | one Ed25519 trustee key file on their own machine, wrapped under a passphrase (TKG1, mode 0600; a plaintext 64-hex seed still signs, with a warning) | `approve --request`, `policy approve --proposal` | sign anything their own tool did not display | **CODE** — `approve --request` recomputes the hash from the file's fields before signing; `--request-hash` is labeled blind signing |
| Requester of the act | **Requester** | nothing cryptographic | supplies `--requested-by`, `--reason`, `--case-ref`, `--requester-key` | — | **CODE** — consent-bound and recorded in the receipt; the requester key is recorded, not checked against a registry. The requester is often the operator; write that down |
| Internal Witness | **Ceremony witness** — a person who is neither trustee nor operator | the exceptions register | nothing on the kernel | approve, operate | **PROC** → §3.4 witness co-signature. No kernel principal exists for this role |
| Safe Security Controller | **Device-key custodian**; in keyguard mode also the **Vault-passphrase custodian** | where `DEVICE_KEY_SEED` lives; `SECURACV_VAULT_PASSPHRASE` (environment or secrets manager, never on disk) | sets the environment for the operator's commands | — | **CODE** for the on-disk part (the keyguard never writes the plaintext key); custody itself **PROC** |
| Recovery Key Share Holder | **none** | — | — | — | **GAP** → §2.3 recovery quorum. If fewer than *n* current trustees remain, there is no in-band recovery |
| External witness / auditor | **Observer** | `device.pub` (the genesis public key), `tsa-ca.pem` (or the anchor policy file and each TSA's CA), and the **database key** from the operator's `break_glass db-key` (passed as `--db-key` / `SECURACV_DB_KEY`) — never `DEVICE_KEY_SEED` | `receipts --public-key-file`, `policy history --public-key-file`, `policy show`, `log_verify --public-key-file`, `log_anchor verify --ca`, `log_anchor verify --policy` | change anything; hold the signing seed | **CODE** — every one of these opens the database with the database key alone and writes nothing (`log_anchor list` / `verify` / `query` open it read-only); the database key signs nothing, so an observer cannot forge what they audit |

Vocabulary: a *ceremony witness* is a person. The *witness kernel* and a
*tlog witness* are software. Beacon/Chirp co-signing is unrelated.

**The consumer-tier collapse.** In a household deployment one person is often
operator, a trustee, and the device-key custodian. Nothing in the code
prevents it. What is lost is separation, not integrity: every record is still
signed and chained. Write the overlap into the ceremony record and the CPS
(§1.3) rather than pretend otherwise.

## 2. Conventions shared by every ceremony

- **Time is bucketed** (**CODE**). Requests, approvals, and policy proposals
  live in 10-minute buckets. Approvals redeem only in the bucket the request
  was opened in; `policy set --approvals` must land in the same bucket as
  `policy propose`. Schedule so every signer is live in one window, or use the
  served console. Confirm the host clock (NTP) before starting (**PROC**).
- **Ceremony record directory** (**PROC** → §3.4 transcript). On
  operator-controlled media, never in the vault directory:
  `ceremonies/<YYYY-MM-DD>-<type>-<seq>/` containing `SCRIPT.md` (the verbatim
  copy of the ceremony section being run), `SCRIPT.sha256`, `ATTENDANCE.md`,
  `BUILD.md` (binary SHA-256, git commit, enabled features such as `tsa`,
  `api-tls`, `pqc-signatures`), `EXCEPTIONS.md`, `CLOSEOUT.md`,
  `MANIFEST.sha256`, plus every file artifact a step names.
- **Script hash-commitment** (**PROC** → §3.4). Hash `SCRIPT.md` before any
  approval is gathered and send the hash to every trustee over the
  precommitted channel. Interim binding, labeled a workaround: put
  `script=sha256:<hex>` inside the request's `--purpose` text so it rides
  inside the hash the trustees see and sign. The code binds the purpose
  (**CODE**); the convention is **PROC**; this is not the §3.4 mechanism.
- **Channels** (**PROC** → §3.3). The channel list is fixed at issuance and
  written into the CPS. Request-context files travel over it. A call may
  *initiate* a request; consent never travels by voice or video, and face or
  voice never identify anyone.
- **Exceptions** (**PROC** → §3.4 exception receipts). Numbered entries in
  `EXCEPTIONS.md` (`E-01`, `E-02`, …): step, what deviated, decision
  (continue / abort), who decided, witness initials. A tool refusal is **not**
  an exception — it is a control working. Log it as the step's outcome and
  restart the step.
- **Witness statement** (**PROC** → §3.4). `CLOSEOUT.md` ends with
  "observed, exceptions as listed" and the witness's signature — a scanned
  handwritten signature or a detached signature from a key the witness
  controls, kept outside the kernel.
- **Anchoring at close** (**CODE** primitives, **PROC** composition): §6.
- **Retention**: §7. Each trustee keeps their own approval files; the
  `log_verify` guidance to "compare against trustees' own records" depends on
  it.
- **Privacy of the record.** Names, reasons, and case references live only
  inside signed receipts and the ceremony record (Invariants II/III). Never in
  file names that leave the deployment, never in anchors (which carry only a
  hash). Consumer deployments may use pseudonymous trustee ids.
- **Every `break_glass`, `log_verify`, `export_verify`, and `court_export`
  command here runs with `--ui plain`** so stage markers are plain lines
  rather than a spinner, and the transcript can be captured with
  `2>&1 | tee`. The markers are `==> <stage>` on entry and, on exit,
  `✔ <stage> (<elapsed>)` for a stage that did what its name says or
  `✖ <stage> failed (<elapsed>)` for one that did not (an error, a refusal,
  a verification that came back broken). A stage that failed never closes
  with the check mark. The exit status is still read: a command can exit
  non-zero after every stage closed as done (`log_verify --strict` on
  warnings does). The elapsed time differs run to run, so compare
  transcripts line by line with that suffix ignored, never byte for byte.
  `log_anchor` and `break_glass_serve` have no `--ui` flag.

## 3. Pre-ceremony checklist

Common to every ceremony; each ceremony adds its own preconditions.

| Check | Command | Expect | Status |
|---|---|---|---|
| Vault and policy health | `break_glass doctor --db witness.db --vault-path vault/envelopes --device-key-seed "$DEVICE_KEY_SEED"` | exit 0; capture output (the plaintext-`master.key` warning is expected unless C6 was run) | **CODE** |
| Ledger verdict | `log_verify --db witness.db --device-key-seed "$DEVICE_KEY_SEED" --public-key-file device.pub [--high-water-mark hwm.bin]` (an observer passes `--db-key` instead of the seed) | verdict `valid` — not `self-consistent; identity unverified`; the `anchors: N checked (structural; …)` line present and no `=== Anchor Audit ===` block (every anchor row still points at a state the database holds; a missing anchored head fails the verdict as `anchor_regression`) | **CODE** labels; distributing `device.pub` out of band is **PROC** |
| Roster matches the CPS | `break_glass policy show --db witness.db --device-key-seed "$DEVICE_KEY_SEED"` | ids and fingerprints match CPS App. C | **CODE** prints; the comparison is **PROC** |
| History intact | `break_glass policy history --db witness.db --device-key-seed "$DEVICE_KEY_SEED" --public-key-file device.pub` | `Verifying key: pinned out of band …` then `History chain VALID (<k> entries).` — rows signed before a key rotation verify under the lineage | **CODE** |
| Anchor countersignatures | `log_anchor --db witness.db --device-key-seed "$DEVICE_KEY_SEED" verify --ca tsa-ca.pem` or `verify --policy anchor-policy.json` (the step `log_verify` prints: the ledger verdict checked the anchors structurally, not the TSA signatures) | no anchor `UNVERIFIED`; with a policy, `anchor policy anchor-policy.json: SATISFIED`; note the newest anchor's age | **CODE** |
| Receipt baseline | `break_glass receipts --db witness.db --device-key-seed "$DEVICE_KEY_SEED" --public-key-file device.pub` | `Verifying key: pinned out of band …`, `Total: <k>`, no INVALID; record *k*. Without `--public-key-file` the tool says `self-consistent; identity unverified` and the baseline is not evidence | **CODE** |
| Room | attendance, roles, channel check, script hash distributed, clock check, `BUILD.md` written | — | **PROC** |

## 4. Ceremony catalog

Each ceremony follows the same skeleton: purpose and trigger; roles present;
preconditions; numbered steps, each naming the artifact it produces and who
holds it; ceremony-specific exceptions; close-out; retention; and a controls
table.

### C1 — Quorum issuance (bootstrap)

**Purpose / trigger.** The first roster on a database that has no policy.
Bootstrap is device-key-only and the history row says so (**CODE** — the row
is labeled `bootstrap`).

**Roles present.** Operator, all *m* trustees (in person or on the
precommitted channel), ceremony witness, device-key custodian.

**Preconditions.** `policy show` reports no policy. Each trustee's key custody
decided in advance (see step 2).

**Steps.**

1. Operator opens the draft:
   ```sh
   break_glass --ui plain init --threshold 2 --trustees 3 \
     --db witness.db --device-key-seed "$DEVICE_KEY_SEED"
   ```
   → `witness.db.setup-draft.json` (public keys and counts only; idempotent —
   an existing draft is reported, never clobbered) and the pinned device
   identity, printed as `✓ device identity pinned: <fingerprint>`
   (**CODE**). Copy the fingerprint into `ATTENDANCE.md`: every later receipt
   is signed under this identity.
2. Per trustee, one of two key paths, chosen in advance and recorded:
   - **Trustee-generated (preferred).** On their own machine the trustee
     runs `break_glass trustee keygen --id alice --output alice.tkey`
     (**CODE**): the key is wrapped under their passphrase (TKG1: Argon2id,
     ChaCha20-Poly1305, bound to the id and public key), written mode 0600,
     and the tool prints the public key and its fingerprint, never the
     secret. The trustee sends only the public key. Operator:
     `break_glass trustee enroll --id alice --public-key <hex> --db witness.db --device-key-seed "$DEVICE_KEY_SEED"`.
     A trustee who already holds a plaintext key wraps it with
     `break_glass trustee wrap --signing-key alice.key --id alice --output alice.tkey`,
     then destroys the plaintext file (**PROC**; the tool does not delete it).
   - **Operator-minted (deprecated).** `break_glass trustee enroll --id bob --generate --output bob.key --db witness.db --device-key-seed "$DEVICE_KEY_SEED"`
     → `bob.key` (plaintext hex seed, mode 0600, written symlink-safe —
     **CODE**), handed to Bob in person; the operator's copy is securely
     deleted (**PROC**), and Bob wraps it with `trustee wrap`. The tool
     prints a deprecation warning, because the operator transiently held
     Bob's secret; say so in the record.
   A reused public key is refused (**CODE**).
3. Read-back. Each trustee confirms their own public-key fingerprint from the
   draft over the precommitted channel (**PROC** → §3.7 enrollment
   attestation). Verification and duress phrases, if the deployment uses
   them, are registered in the ceremony record only (**PROC** → §3.3; they
   are not in the policy today).
4. On the *m*-th enrollment the policy commits as history row 1 (`bootstrap`)
   and the tool prints `✓ quorum policy is live: 2-of-3` (**CODE** — only a
   complete roster commits; earlier enrollments edit the draft only).
   Artifacts: `policy history` and `policy show` output, captured.
5. `break_glass doctor …` → captured output.
6. `break_glass drill --threshold 2 --trustees 3` → last line
   `Result: DRILL PASSED — break-glass works end to end on this build.`
   (sandbox; proves the build, not the roster — see C4).
7. Publish the device public key and its randomart trust card to relying
   parties out of band (**PROC**). This is what makes their `log_verify`
   verdict `valid` rather than `self-consistent; identity unverified`.

**Served-console variant.** `break_glass_serve` bound to loopback (its
default) shows a one-time setup panel while no policy exists; **Store policy**
posts the roster to `POST /breakglass/policy`, validated as `policy set`
validates it and written as the same `bootstrap` history row (**CODE**). It is
accepted only while no policy exists — afterwards `409
policy_already_configured` (**CODE**), and changes go through C2. Whoever
holds the capability token first wins the bootstrap, so run it before the
console is reachable on a routable address (**PROC**). The panel takes public
keys only, and it neither reads nor clears an `init` setup draft — use the
panel or the draft (steps 1–2 and 4), not both. Steps 3 and 5–7 still apply.

**Exceptions.** Draft already complete → re-run `init` (it reports state).
Key-reuse refusal → not an exception; choose another key. A trustee who cannot
confirm their fingerprint → do not enroll them (E-entry).

**Close-out.** §6. Anchor the sealed-log chain head and the policy-change
head (`--subject policy_head`) and record the history row count (the head is
not printed by `policy history` yet — **GAP** for the display, **CODE** for the
anchor).

**Retain.** The draft (public data), the key-custody record (never the keys),
`policy history` and `policy show` captures, the drill output.

| Control | Status |
|---|---|
| Complete-roster commit | **CODE** |
| Bootstrap labeling in history | **CODE** |
| Distinct trustee keys | **CODE** |
| Trustee key wrapped at rest | **PROC** + **CODE** tool → §3.7: `trustee keygen` / `trustee wrap` wrap it (TKG1); whether each trustee does is declared per trustee in the record. Hardware keys: **GAP** |
| Verification / duress phrases | **PROC** → §3.3 |
| Enrollment attestation | **PROC** → §3.7 |

### C2 — Roster, threshold, or crypto-mode change

Also covers trustee key rotation and trustee removal: there is no
`policy revoke-trustee`; removal *is* revocation today (§2.4 resharing is
design).

**Purpose / trigger.** Any change to a live policy: add or remove a trustee,
replace a trustee's key, raise or lower *n*, change `vault.crypto_mode`.
The mode is never silently downgraded — `policy set` defaults to the stored
mode (**CODE**).

**Roles present.** Operator, at least *n* **current** trustees, witness; the
incoming trustee (if any) for read-back.

**Steps.**

1. Operator writes the proposal (full current and proposed policies):
   ```sh
   break_glass --ui plain policy propose --threshold 2 \
     --trustee alice:<hex> --trustee bob:<hex> --trustee dana:<hex> \
     --output change.proposal --db witness.db --device-key-seed "$DEVICE_KEY_SEED"
   ```
   → `change.proposal` (**CODE**).
2. Each current trustee, on their own machine, offline:
   ```sh
   break_glass --ui plain policy approve --proposal change.proposal \
     --trustee alice --signing-key alice.tkey --output alice.policy-approval
   ```
   A wrapped key asks for its passphrase on the terminal with echo off; with
   no terminal, pass `--passphrase-fd N`. It is never read from the command
   line or an environment variable (**CODE**). A plaintext key still signs
   but prints a warning naming `trustee wrap`: record it as an E-entry.
   The tool recomputes the change hash from the proposal's full contents and
   displays the diff; a tampered proposal is refused, not signed; the
   signature domain is disjoint from unlock approvals (**CODE**).
3. Operator, in the **same 10-minute bucket** as the proposal:
   ```sh
   break_glass --ui plain policy set --threshold 2 \
     --trustee alice:<hex> --trustee bob:<hex> --trustee dana:<hex> \
     --approvals alice.policy-approval,bob.policy-approval \
     --db witness.db --device-key-seed "$DEVICE_KEY_SEED"
   ```
   → history row `change` carrying previous and new policy plus the
   approvals. The prior-era commitment is recomputed from the **stored**
   policy, never taken from the file (**CODE**). Fewer than *n* valid current
   approvals → `policy change denied` (**CODE**).
4. `policy history` → `History chain VALID`; `policy show`; `doctor` —
   captured.

**Exceptions.** Bucket rolled over → re-propose (approvals cannot be banked;
**CODE**). Fewer than *n* current trustees alive → **no in-band path**
(**GAP** → §2.3 / §2.4); a host-level row rewrite would leave no valid history
record and is an incident, not a procedure. A cooling-off period before
applying a roster change is **PROC** → §3.5.

**Retain.** The proposal, every policy-approval file (each trustee keeps
theirs), the history capture.

### C3 — Unseal (break-glass)

Two profiles: **standard**, and **high-stakes**, which adds the witness, the
script hash, and a cooling-off (in code under a custody-epoch policy, procedural otherwise).

**Roles present.** Requester, operator, at least *n* trustees, witness
(high-stakes), and the named recipient of the cleartext.

**Steps (CLI).**

1. Operator opens the request with the operator context
   (`spec/break_glass.md` "Request creation"):
   ```sh
   break_glass --ui plain request --envelope cam-porch-0007 \
     --purpose "insurance claim, porch camera, sealed 2026-07-19" \
     --requested-by "Alice Operator" --reason legal-request \
     --case-ref CLM-2026-0042 --ruleset-id ruleset:v0.3.0 \
     --output-request unlock.request
   ```
   → `unlock.request` (format `securacv-unlock-request:v2`). Text fields are
   capped at 512 bytes and may not carry control or text-direction
   characters (**CODE**). Reason codes name the process a disclosure serves
   (`incident-review`, `legal-request`, `legal-hold`, `owner-recovery`,
   `safety-check`, `maintenance-audit`, `drill`), never what the evidence
   will show (**CODE** — the vocabulary is closed). Note that `request`
   accepts `--db` but does not consult the roster; a roster mismatch
   surfaces only at `authorize` (**GAP**).
2. Send the context **file** to each trustee over the precommitted channel
   (**PROC**). Never a bare hash.
3. Each trustee, on their own machine:
   ```sh
   break_glass --ui plain approve --request unlock.request \
     --trustee alice --signing-key alice.tkey --output alice.approval
   ```
   The passphrase is asked for as in C2 step 2.
   The tool recomputes the request hash from the file's fields and displays
   every field before signing (**CODE**). `--request-hash` prints a
   blind-signing warning: any use is an E-entry, and in the high-stakes
   profile an abort (**PROC**).
4. High-stakes only — cooling-off. Under a policy with a custody epoch
   (`policy propose ... --cooling-off 24h`; `docs/design/custody_epoch.md`)
   the delay is **CODE**: the request binds a not-before into the hash the
   trustees sign, `authorize` mints a token redeemable only in the
   not-before bucket, and the gate refuses it earlier. After `authorize`:
   run `break_glass pending`, notify **all** *m* trustees over the
   precommitted channels (**PROC** — the device sends nothing), and take the
   anchor `authorize` prints (**PROC**). Any one trustee may stop the unseal
   with `break_glass veto`, which the operator records with `break_glass
   record-veto` (**CODE**; a veto file not recorded binds nothing, so
   recording every veto received is **PROC**). Then unseal in the not-before
   bucket. The emergency profile (`request --emergency`) needs the policy's
   higher threshold and skips the delay under a distinct label (**CODE**).
   Without an epoch the cooling-off stays procedural and happens **before
   step 1**: announce the intended request to all *m* trustees, wait the
   declared period, treat any trustee's objection on the channel as a veto,
   and only then open the request.
5. Operator authorizes from the file, which reproduces the consented hash
   exactly:
   ```sh
   break_glass --ui plain authorize --request unlock.request \
     --approvals alice.approval,bob.approval \
     --db witness.db --device-key-seed "$DEVICE_KEY_SEED" \
     --output-token unlock.token
   ```
   → a single-use token file (mode 0600) and a receipt row — granted **or**
   denied, both chained — recording purpose, operator context,
   `policy_commitment`, and the request's own bucket (**CODE**). A rolled-over
   window is denied *with* a receipt (**CODE**).
6. Operator unseals:
   ```sh
   break_glass --ui plain unseal --envelope cam-porch-0007 --token unlock.token \
     --db witness.db --device-key-seed "$DEVICE_KEY_SEED" \
     --vault-path vault/envelopes --output-dir vault/unsealed \
     --recipient-file recipient.json
   ```
   → cleartext in `--output-dir` with restricted permissions; the token
   nonce is durably consumed before any cleartext exists, so a replay is
   refused (**CODE**). At the gate the receipt's recorded context must
   re-derive the consented hash and its named trustees must match the valid
   approvals (**CODE**). Prefer `--recipient-file` to `--recipient-name`
   (shell history). After the decrypt the device appends a signed unseal
   record and writes the handoff sidecar beside the `.raw`, sidecar first,
   fail-closed (**CODE**). Hand over the file **and** its sidecar. Then
   anchor the disclosure record right away: `log_anchor … --subject
   break_glass_receipt_head` (**CODE**; operator-initiated).
7. Audit:
   ```sh
   break_glass --ui plain receipts --db witness.db \
     --device-key-seed "$DEVICE_KEY_SEED" --public-key-file device.pub --verbose
   ```
   → per receipt: `prev_hash`, `entry_hash`, signature, and the deterministic
   human-readable record (printed name, UTC bucket, meaning of each
   signature) (**CODE**). Capture it into the ceremony record.
8. Disclosure handoff (**CODE**: `docs/handoff_sidecars.md`). Every
   released file has its handoff sidecar: the grant, the redemption and the
   unseal record verbatim, the salted plaintext pairing, the declared
   recipient fixed by a salted commitment. Record in `CLOSEOUT.md` the
   SHA-256 of every released file and of its sidecar, and the unseal record
   hash `unseal` printed; the receiving party runs `handoff_sidecar verify
   --file <raw> --public-key-file device.pub` or the shell recipe. To
   forward a sidecar without the recipient's name, `handoff_sidecar redact`.
   `court_export` packages event-export bundles, not unseal outputs
   (**GAP**).

**Served-console variant** (`break_glass_serve --addr 127.0.0.1:8800 --db witness.db --device-key-seed "$DEVICE_KEY_SEED" --vault-path vault/envelopes --output-dir vault/unsealed --token-path serve.token`).
The operator connects with the capability token from `--token-path`; the
server computes the request hash over every field including the operator
context (**CODE**); the trustee signing link carries every field the hash
binds, and the signer page recomputes the hash in the browser and enables
Sign only on a match — a link whose fields do not produce its hash is refused,
and so is a link that carries only the hash (that trustee falls back to
`approve --request`) (**CODE**). The link carries the request fields in clear
text and persists in browser history, so it travels over the trustees'
precommitted channel, not a shared chat (**PROC**). Binding a non-loopback
address requires `--tls-cert` / `--tls-key` (**CODE**). Record that the
trustee pasted a key seed into a browser tab; offline trustees use the CLI. The console writes no per-request
log — the durable trace is the receipt row and the consumed-token row, so the
transcript must capture the HTTP replies itself (**GAP**).

**Exceptions.** A denied receipt is evidence; record it, never delete it.
Expired window → new request. Context-mismatch refusal → not an exception
(control working); investigate the relay. Duress phrase heard (**PROC**) →
abort and open an incident. The emergency profile (higher threshold, distinct
label) is **PROC** → §3.5: today, label it in `--purpose` and in the record.

**Retain.** The request file, every approval, the `receipts --verbose`
capture, the handoff record. The token file: record its SHA-256, then
securely delete it — it is sensitive and useless once consumed.

| Control | Status |
|---|---|
| Sign what you see (recompute + display before signing) | **CODE** |
| Consent-bound operator context, recorded in the receipt | **CODE** |
| Single-use token, bucket-bounded redemption | **CODE** |
| Receipt for every attempt, granted or denied | **CODE** |
| Truthful trustee attribution in the record | **CODE** |
| Precommitted channels | **PROC** → §3.3 |
| Cooling-off, veto, emergency profile | **CODE** under a custody-epoch policy (`docs/design/custody_epoch.md`); **PROC** otherwise |
| Notify all *m* trustees; anchor the pending grant | **PROC** (the list and the command are printed; nothing is sent) |
| Handoff sidecars for unseal outputs | **CODE** (`docs/handoff_sidecars.md`) |

### C4 — Rehearsal

Two different things; never conflate them.

- **C4a — Sandbox drill.** `break_glass drill --threshold 2 --trustees 3`
  → last line `Result: DRILL PASSED — break-glass works end to end on this
  build.`, exit 0 (**CODE**). Temporary database,
  temporary vault, ephemeral keys; it touches nothing real and leaves **no**
  receipt in the real ledger. It proves the build and host can execute
  break-glass end to end. With `SECURACV_VAULT_PASSPHRASE` set it exercises
  the keyguard path. Retain the captured output with `BUILD.md`.
- **C4b — Recorded rehearsal.** A full C3 against a designated rehearsal
  envelope, with `--reason drill` (**CODE** — a real reason code), the real
  roster, and the real channels → a real receipt in the real chain, labeled
  by its reason code. This is the shipped stand-in for §2.4 liveness
  attestations (**GAP**) and the only rehearsal that exercises trustee
  custody.

- **C4c — Custody rehearsal.** Each holder, on their own machine, makes a
  recipient key bound to their trustee key (`break_glass custody recipient
  keygen --holder <id> --role trustee --signing-key <id>.tkey --output-key
  <id>.reckey --output-public <id>.recipient`) and reads its fingerprint
  aloud; the operator deals a throwaway split to those public files
  (`break_glass custody rehearse --threshold N --recipient <files…>
  --output-dir <dir>`); each holder checks theirs (`break_glass share verify
  --share <file> --recipient-key <id>.reckey --split-record <split8>.split.json`)
  and wraps it at rest (`break_glass share protect`). The tools are **CODE**;
  their use is **PROC**. A rehearsal share protects nothing, touches no vault
  and leaves no receipt; no command issues real shares yet.

Cadence (**PROC**): C4a on every build change; C4b quarterly and after every
C2. The Lab's Operator's Bench is training material with recorded output; it
is never evidence.

### C5 — Anchoring (RFC 3161)

**Subjects** (**CODE**): `chain_head` (default), `export_receipt_head`,
`break_glass_receipt_head`, `policy_head`, `clock_provenance_head`
(`--subject`), and `digest` (`--digest <hex>` / `--file <path>`). A head subject anchors the newest
`entry_hash` of that ledger; `--file` hashes a file's bytes in-tool (the
export-bundle digest `court_export` looks for). The subject is what the row
*claims*; `verify` re-derives membership from the ledger the row names.

**Anchor policy** (`anchor-policy.json`, format `securacv-anchor-policy:v1`;
example in `docs/timestamping.md`): names each TSA, its CA file, and the role
the operator *declares* for it — `qualified` or `independent` — plus the
ledger heads to anchor and the coverage rule (`require_roles`,
`min_distinct_tsas`). The roles are declarations: whether a TSA is
eIDAS-qualified is checked against the trusted list by a person and written
into the entry's `declaration` (**PROC**; see `PROVENANCE_INTEROP.md` §1.1).
Count, distinctness, and which TSA a token is attributed to are checked
(**CODE**): a row is attributed to the entry whose CA validates its
countersignature under `openssl ts -verify`; `cert_sha256` pins break
CA-overlap ties (two TSAs chaining to one public root) only after that
countersignature check has succeeded, and otherwise only contradict.

**Steps, online** (a build with `--features tsa`; the cron entry):
```sh
log_anchor --db witness.db --device-key-seed "$DEVICE_KEY_SEED" anchor-all --policy anchor-policy.json
```
Every run sends `|subjects| × |TSAs|` requests — an empty ledger is anchored
over its sentinel — so the schedule carries no signal (**CODE**); the imprints
themselves are visible to the TSA (**PROC**: fixed schedule, and see
`timestamping.md` for the residual). A second token over an unchanged head is
an expected duplicate row, not a defect. Single heads can still be anchored
by hand with `request --url A --url B [--subject S]`; a hand-run request is
not a schedule, so the manual verbs refuse an empty ledger rather than
anchoring its sentinel.

**Steps, offline / air-gapped:**
```sh
log_anchor --db witness.db --device-key-seed "$DEVICE_KEY_SEED" anchor-all --policy anchor-policy.json --offline-dir out/
# move out/*.tsq to a connected machine, submit every .tsq to every TSA (the
# tool prints one curl line per pair), bring out/*.tsr back
log_anchor --db witness.db --device-key-seed "$DEVICE_KEY_SEED" import --policy anchor-policy.json --response out/*.tsr
log_anchor --db witness.db --device-key-seed "$DEVICE_KEY_SEED" verify --policy anchor-policy.json
```
**OpenTimestamps leg** (**CODE**; header source **PROC**): add an `ots`
block to the policy — only once every policy reader, the observer's binary
included, is upgraded:
```json
"ots": { "calendars": [ { "name": "alice", "url": "https://alice.btc.calendar.opentimestamps.org" },
                        { "name": "bob",   "url": "https://bob.btc.calendar.opentimestamps.org" } ],
         "required": false }
```
On the same cron (a build with `--features tsa,ots`), `anchor-all` submits
`|subjects| × |calendars|` nonced commitments and polls earlier pending
proofs; offline, `--offline-dir` also writes the `.ots-request.json` /
`.ots-commitment` / `.ots-upgrade.json` files and the curl lines, and
`import --policy anchor-policy.json --ots-dir out/` brings the `.otsr`
answers back. The observer verifies with a header file from a node they run:
```sh
for h in <heights>; do echo "$h $(bitcoin-cli getblockheader $(bitcoin-cli getblockhash $h) false)"; done > headers.txt
log_anchor --db witness.db --db-key "$SECURACV_DB_KEY" verify --policy anchor-policy.json --bitcoin-headers headers.txt
```
`confirmed in Bitcoin block N against the supplied header` is the only line
that counts toward coverage; with `"required": true`, `verify --policy`
refuses to run without `--bitcoin-headers`. The proof-of-work check on each
header is a sanity check, not evidence of the real chain.

Bring the responses back within the retention window (default 7 days); a
head pruned before import can only be stored as `digest`. `import` labels the
anchor by the ledger the response's imprint is found in: a hit in any ledger
is stored under that ledger's head subject; a miss is stored as `digest` with
the stderr note `imprint … is not in this DB's chain or receipt-ledger
history`; a sentinel is named as such (**CODE**). Nothing is refused for a
miss; with `--policy` and `openssl` on `PATH`, a response that does not
verify under its declared TSA's CA is refused (**CODE**). Receipt heads
imported before this release stay `digest` — no membership check, no policy
credit; re-anchor them with typed subjects at the next C5 for policy credit
(the court kit already packages a `digest` row over the disclosure's own
receipt by hash).

**Check:** `log_anchor … list`, then `log_anchor … verify --policy
anchor-policy.json` → `anchor policy anchor-policy.json: SATISFIED` and no
anchor `UNVERIFIED` (**CODE** — without `--ca` or `--policy` nothing is
cryptographically verified and the tool says so; `verify --policy` refuses to
run without the `openssl` CLI rather than degrade). `current head: NO` is
normal between ceremonies (the chain head moves with every heartbeat); at
close-out pass `--require-current`. `witnessd` writes the clock-provenance
ledger, one record per anchor row it observes — this run's own rows included
— so `clock_provenance_head` reads current when every record after the
covered hash seals a later anchor row: `current head: yes (advanced since
only by N record(s) of later anchor rows; …)` (**CODE**;
`docs/timestamping.md`). On a new database, and on the first `anchor-all`
after the upgrade that added the clock-provenance ledger, that ledger is empty
and only its sentinel is anchored; `witnessd` then seals records, and the
subject reads `NOT covered` until the next run. **At upgrade, run `anchor-all`
twice, the second about 5 s after the first, before this check** (**PROC**).
A policy that lists `clock_provenance_head` in `subjects` is refused by an
older `log_anchor`; omit `subjects`, or upgrade every policy reader first.

**Version mix:** upgrade `witnessd` before anchoring chain heads with these
tools — an older `witnessd` prunes anchored heads at every retention pass
(only this release's `witnessd` keeps an anchored chain head as a signed
checkpoint row). A head already lost that way reports `anchored hash is not
in chain history`; `log_anchor … relabel --id <n> --subject digest` records
that membership is no longer asserted without touching the token (it refuses
a head newer than the signed retention cutoff, or any head when no retention
checkpoint exists — either shape is truncation, not a legacy prune — refuses
receipt-ledger and policy heads outright, and never upgrades a subject)
(**CODE**). Record every
`relabel` in the exceptions register (**PROC**).

**`policy_head` note:** the policy-change history is empty only on a database
whose policy came solely through the ungated library API (fixtures, `drill`
sandboxes); every runbook path (`policy set`, guided setup, the served
console) is gated and writes the history row. `anchor-all` anchors the
sentinel for an empty ledger; the manual verbs report
`policy-change history is empty: nothing to anchor`.

**Honest scope.** The structural half of anchor checking is part of the
ledger verdict: `log_verify` / `run_full_verify` (and so witnessd's boot
verify and `POST /verify`) check every anchor row's shape and imprint and,
for every head subject, membership in the declared ledger keyed on signed
evidence — a head in no live row and no signature-verified checkpoint fails
the verdict as `anchor_regression`; a damaged row is a warning under
`=== Anchor Audit ===` (**CODE**; `docs/log_verify.md`). The countersignature
is still checked only by `log_anchor verify` when `--ca` or `--policy` is
given, with two-TSA count / distinctness under `--policy` — the kernel never
links a CMS implementation, so a `valid` ledger verdict says the anchored
states are present, not that a TSA vouched for them (**GAP** → §4;
`ENTERPRISE_CUSTODY.md` §2). The anchors table is not itself chained: export
`tsa_anchors.token_der` with every backup (**PROC**). Clock provenance is
**CODE**: `witnessd` seals one device-signed record per anchor row (the
device clock against the token's `genTime`), `log_anchor verify` prints a
`clock:` line under every anchor and fails on a record whose anchor was
deleted or replaced, and `--policy` counts offsets beyond
`max_clock_offset_s` into `NOT SATISFIED` (`docs/timestamping.md`, "Clock
provenance"). The anchoring host's clock still needs the NTP check above
(**PROC**): a `note: host clock:` line names a disagreement, it does not fix
one. The OpenTimestamps leg is **CODE** for per-device subjects (the fleet
aggregate of §4 stays **GAP**): with an `ots` block in the policy,
`anchor-all` also submits a nonced commitment of every subject to every
declared calendar and upgrades earlier pending proofs (at most one fetch per
pending row younger than 7 days), and `verify --bitcoin-headers headers.txt`
says `confirmed` only against a header the observer supplied
(`docs/timestamping.md`, "The OpenTimestamps leg"). The header source and the
cadence are **PROC**: the observer brings `headers.txt` from a node they run. No shipped image enables the `tsa` feature: online
`anchor-all` runs from an operator host (**PROC**). The Debian-based
`witnessd` image carries the `openssl` CLI (via `ca-certificates`), so
`verify --ca` / `--policy` can run inside it against a mounted CA or policy
file; the Alpine add-on image does not install it, and there those checks
run from an operator host (**PROC**).

### C6 — Keyguard issuance (vault passphrase)

**When.** A **new** vault directory, before the first seal. There is no
migration tool for an existing plaintext `master.key` vault (**GAP**), and the
tool refuses to run in passphrase mode beside a plaintext key rather than
guess (**CODE**).

**Steps.**

1. The vault-passphrase custodian generates the passphrase and never writes
   it to disk (**PROC**).
2. Set `SECURACV_VAULT_PASSPHRASE` in the environment of `witnessd` and of
   every vault-touching tool (`break_glass unseal`, `break_glass_serve`,
   `break_glass drill`). `doctor` never opens the vault — it only inspects
   `master.key` metadata (step 4) — so the variable does nothing there.
3. The first open writes `master.keyguard` — an MKG1 container, Argon2id-wrapped,
   bound to the canonical vault path — and never writes a plaintext
   `master.key` (**CODE**). This is a deterrent against casual copying of the
   directory, not an anti-exfiltration control.
4. `break_glass doctor …` → capture. **GAP**: `doctor` reports only
   `master.key` today and does not recognize `master.keyguard`; in passphrase
   mode expect it to describe the vault as not initialized. Record the
   keyguard file's presence and SHA-256 manually.
5. A keyguard vault opened without the passphrase is refused (**CODE**).

**Custody record** (**PROC**). Who holds the passphrase, where (secrets
manager, TPM-backed store), and the escrow arrangement. A procedural split
("two people each hold half") is a paper split, not verifiable secret
sharing — say so. **Loss of the passphrase is permanent loss of every
envelope sealed under it.** Passphrase rotation: **GAP**.

Honesty line for the CPS: single-custodian confidentiality, quorum-gated
authorization (`quorum_unseal_v2.md` §2.5).

### C7 — Key rotation

Four different keys; the ceremony depends on which.

- **Trustee key** → C2 (replace the roster entry).
- **Device signing identity** → `break_glass rotate-identity --db <db>
  --generate` with every process that opens the database stopped (**CODE**,
  over `Kernel::rotate_device_identity`). The retiring seed is
  `--device-key-seed` / `DEVICE_KEY_SEED`, else `--seed-file`, else
  `<db>.ed25519.seed`; a retired seed is refused before anything changes. The
  successor is minted from the OS RNG and staged as a fsynced 0600
  `<file>.new` beside every seed file that must follow the identity
  (`--seed-file`, and `<db>.ed25519.seed` whenever it exists) *before* the
  rotation commits, renamed over the live file after it, and proven by a
  reopen; the command prints the retiring, current and genesis public keys
  (the genesis key is the one verifiers pin) and the lineage epoch, never a
  seed (**CODE**). `--new-seed` takes an operator-chosen successor instead. Prerequisite: `SECURACV_DB_KEY_SEED` set
  as an independent secret so the database key does not change with the
  device key — the command refuses without it unless `--rekey-db-to <secret>`
  re-keys the database in the same ceremony (**CODE**). A rotation produces a
  `KeyRotation` chain record signed by the retiring key plus a
  `device_key_history` row; verification follows the genesis-anchored lineage
  (**CODE**). Post-rotation duties (**PROC**): update `DEVICE_KEY_SEED`
  wherever a deployment exports it (the add-on and sidecar key files —
  point `--seed-file` at them), redistribute the pin and lineage
  (`log_verify --lineage`) to every relying party; note that post-quantum keys
  are not rotated. `receipts`, `policy history`, and `log_verify` all verify
  rows under the genesis-anchored lineage, so with the genesis key pinned rows
  signed before the rotation stay VALID and the §3 checklist does not fire a
  Class D exception on a legitimate rotation (**CODE**). `log_verify` handed
  only the new seed says the seed derives a later epoch and verifies
  self-anchored — `self-consistent; identity unverified`, not a failure
  (**CODE**); the genesis pin is what makes it `valid`.
- **Database encryption key** → `break_glass rekey-db --db <db>
  --new-db-key-seed <secret>` (or `SECURACV_NEW_DB_KEY_SEED`) with the
  database closed (**CODE**, over `rekey_database_file`): the current key is
  `--old-db-key`, else derived from `--old-device-key-seed` /
  `DEVICE_KEY_SEED` (honoring `SECURACV_DB_KEY_SEED`), else from
  `<db>.ed25519.seed`; a no-op is refused. Stop every process first, and start
  every one afterwards with `SECURACV_DB_KEY_SEED` set to the new secret.
- **Vault master key / keyguard passphrase** → no rotation path (**GAP**).

Not ceremonies: capability tokens for `break_glass_serve` and `witness_api`
rotate per bucket automatically.

### C8 — Verification baseline

- **Out-of-band key pin.** Deliver the genesis public key
  (`device_metadata.public_key`) and its randomart card to every verifier
  (**PROC**); their `log_verify --public-key-file device.pub` then reports
  `valid` (**CODE** label). Without it the honest verdict is
  `self-consistent; identity unverified`.
- **High-water-mark.** Set `SECURACV_HWM_PATH` to append-only or external
  media; the kernel writes a device-signed, monotonic `(seq, head)` mark
  (`SCVHWM01`) as the sealed log grows (**CODE**).
  `log_verify --high-water-mark <path>` fails closed on truncation, rollback,
  or a wipe (**CODE**). Residuals to record in the CPS: a mark stored beside
  the database rolls back in lockstep with it; the writer is best-effort; a
  device-key holder can forge both; the mark advances on sealed-event appends
  only, so receipt-only activity during a ceremony does not move it.

## 5. Exception handling

- **Class A — tool refusal (fail-closed).** Tampered proposal or request file,
  expired bucket, keyguard beside a plaintext key, reused trustee key,
  unknown reason code, partial operator context. Not an exception: log the
  outcome, restart the named step.
- **Class B — procedural deviation.** Wrong channel, blind-signing use,
  witness absent, script hash not distributed. E-entry; continue or abort per
  the ceremony (blind signing → abort in the high-stakes profile).
- **Class C — environmental.** TSA unreachable → offline flow (C5); clock
  skew → wait for the next bucket; host reboot → re-run the pre-ceremony
  checklist.
- **Class D — security-relevant.** Duress phrase, an unexpected receipt or
  history row, INVALID anywhere, a verdict other than `valid`, an
  `UNVERIFIED` anchor at close → abort, open an incident, no override.
- Exception receipts as chain entries: **GAP** → §3.4.

## 6. Close-out

1. Receipt audit: `receipts --public-key-file … --verbose`,
   `policy history --public-key-file …`, and
   `log_verify [--high-water-mark …] --public-key-file …`, captured; counts
   before and after the ceremony.
2. Anchor (C5): `anchor-all --policy` then `verify --policy
   --require-current` — `SATISFIED`, nothing `UNVERIFIED`.
   `clock_provenance_head` reads `current head: yes (advanced since only by
   N record(s) of later anchor rows; …)` while `witnessd` runs — the records
   it sealed for this run's own rows — and that counts as current. Right
   after the upgrade that added the ledger, run `anchor-all` twice first
   (C5, "Check").
3. `CLOSEOUT.md`: participants, script hash, every artifact with its SHA-256
   (`MANIFEST.sha256`), the exceptions summary, the witness statement, anchor
   ids and TSA `genTime`.
4. Sanitized transcript (**PROC** → §3.4): redact names and case references
   from anything that leaves the deployment.
5. Distribute: each trustee keeps their own files; an observer receives the
   sanitized transcript.

## 7. Retention

| Artifact | Produced by | Holder | Keep | The question it answers |
|---|---|---|---|---|
| Setup draft (`<db>.setup-draft.json`) | `init` / `trustee enroll` | operator | life of the deployment | which public keys were enrolled, in what order |
| Trustee public keys and fingerprints | draft, `policy show` | operator, CPS App. C | life of the deployment | who the roster was |
| Proposal and policy-approval files | C2 | operator; each trustee keeps theirs | life of the deployment | who consented to each roster change |
| Request file and approval files | C3 | operator; each trustee keeps theirs | retention window + legal hold | who consented to each disclosure, and to exactly what |
| Token file | `authorize` | nobody — record its SHA-256, then delete | — | that a token existed and was consumed |
| Receipts | kernel database (authoritative); `receipts --verbose` capture | operator; capture in the record | life of the database; captures per legal hold | every attempt, its outcome, its context |
| Policy history | kernel database; `policy history` capture | operator | life of the database | the roster's lineage |
| Anchor tokens (`tsa_anchors.token_der`, `.tsq`, `.tsr`) and OpenTimestamps proofs (`ots_anchors.proof`, `.ots`, `.otsr`, the request and upgrade files, the observer's `headers.txt`) | `log_anchor` | operator; exported with every backup; the observer keeps `headers.txt` | life of the deployment | that a state existed no later than a third party's time, or before a Bitcoin block |
| High-water-mark copies | kernel (`SECURACV_HWM_PATH`) | operator, external media | rolling; snapshots at each ceremony | that the log was never shorter than this |
| `doctor`, `log_verify`, drill outputs | the tools | ceremony record | per ceremony | the state of the system on the day |
| `SCRIPT.md` + hash, `EXCEPTIONS.md`, `CLOSEOUT.md` + witness signature, `BUILD.md` | the ceremony | ceremony record | life of the deployment | what was supposed to happen, what did, who saw it |
| The CPS version in force (with its SHA-256) | the deployment | record store | every version, forever | what the deployment had declared at the time |

## 8. Control-status matrix

| Control | Status | Enforced by / stand-in |
|---|---|---|
| Sign what you see (WYSIWYS approval) | **CODE** | `approve --request` recomputes and displays; served signer page recomputes in-browser |
| Quorum-gated policy mutation | **CODE** (procedural against a host-level actor) | `policy set --approvals`, prior-era commitment from the stored policy |
| Console bootstrap limited to the first policy | **CODE** | `POST /breakglass/policy` → `409 policy_already_configured` once a policy exists; the quorum-gated write re-reads the stored policy under the database write lock, so a policy the CLI stored while the console ran is never replaced |
| Bootstrap labeled in history | **CODE** | history row `bootstrap` |
| Complete-roster commit at issuance | **CODE** | `trustee enroll` |
| Single-use token; bucket-bounded redemption | **CODE** | durable nonce burn; same-bucket rule with receipted denial |
| Receipt for every attempt | **CODE** | `authorize` |
| Consent-bound operator context; closed reason vocabulary; field hygiene | **CODE** | `request`; `REASON_CODES`; 512-byte cap and character rules |
| Truthful trustee attribution | **CODE** | `verify_trustee_attribution` at audit and at the gate |
| Human-readable receipt rendering | **CODE** | `receipts --verbose` |
| Keyguard container for a new vault | **CODE** | `SECURACV_VAULT_PASSPHRASE` → MKG1 |
| Signed high-water-mark; fail-closed verify | **CODE** | `SECURACV_HWM_PATH`; `log_verify --high-water-mark` |
| Anchor verification labeling | **CODE** | `log_anchor verify --ca …` / `--policy`; `UNVERIFIED` otherwise |
| Two-TSA distinctness, count, and declared roles | **CODE** (attribution by CA under openssl; pins for CA overlap) / **PROC** (legal qualification) | `log_anchor verify --policy` |
| Receipt heads anchored as typed subjects | **CODE** | `--subject`, `anchor-all` |
| Constant per-run anchor request count (no event-correlated egress) | **CODE** | `anchor-all`: subjects × TSAs, empty-ledger sentinel |
| OpenTimestamps leg (nonced commitments; Bitcoin confirmation against an operator-supplied header file) | **CODE** / **PROC** (header source, cadence) | anchor-all, log_anchor verify --bitcoin-headers |
| Verdict honesty | **CODE** | `valid` vs `self-consistent; identity unverified`; `receipts` / `policy history` print `Verifying key: pinned out of band` vs `read from the audited database` |
| Observer verification without the signing seed | **CODE** | `--db-key` / `SECURACV_DB_KEY` on every verifier, including `policy history` / `policy show`; `break_glass db-key` derives it |
| History verified under the rotation lineage | **CODE** | `policy history` checks each row against every validated lineage key |
| Seed strength at provisioning | **CODE** (`break_glass init` on a new database) / **GAP** (`witnessd` first run, HA add-on) | `validate_new_seed_strength` |
| Script hash-commitment | **PROC** → §3.4 | hash in `SCRIPT.sha256`; interim `script=` marker in `--purpose` |
| Exception receipts | **PROC** → §3.4 | `EXCEPTIONS.md` |
| Witness co-signature | **PROC** → §3.4 | signed `CLOSEOUT.md` |
| Sanitized transcript export | **PROC** → §3.4 | manual redaction |
| Precommitted channels | **PROC** → §3.3 | CPS §3.6 |
| Verification / duress phrases | **PROC** → §3.3 | ceremony record |
| Cooling-off, veto, emergency profile | **CODE** with a custody epoch / **PROC** without → §3.5 | `break_glass pending`, `veto`, `record-veto`; without an epoch, the before-request announcement and wait |
| Notify-all, prompt anchoring of the grant | **PROC** → §3.5 | the notify list on the receipt and in `pending`; the printed `log_anchor` command |
| Trustee key wrapping | **PROC** + **CODE** tool → §3.7 | `trustee keygen` / `trustee wrap` (TKG1, passphrase from the terminal or `--passphrase-fd`); a plaintext key still signs, with a warning; declared per trustee in the record (the policy cannot check it) |
| Hardware trustee keys, enrollment attestation | **GAP** → §3.7 | read-back of the fingerprint |
| Recovery quorum | **GAP** → §2.3 | none — loss of quorum has no in-band recovery |
| Share check on the holder's own machine | **CODE** (tool) / **PROC** (use) | break_glass share verify; no command issues real shares yet |
| Proactive resharing, liveness attestations | **GAP** → §2.4 | recorded rehearsals (C4b) |
| Anchors cross-bound into full verify (`log_verify`) | **CODE** (structural) / **GAP** (countersignature) → §4 | every anchor row's shape, imprint and declared-ledger membership are part of the ledger verdict (`anchor_regression`); the TSA countersignature stays with `log_anchor verify --ca` |
| Clock provenance sealed per anchor | **CODE** | `witnessd` seals the device-clock-vs-`genTime` record of every anchor row; `log_anchor verify` (`clock:` lines, `max_clock_offset_s` under `--policy`), `log_verify` (`=== Clock Provenance ===`), `court_export` (`clock_provenance/`, "Time source") |
| Handoff sidecars for unseal outputs | **CODE** | `break_glass unseal` writes `<file>.securacv-handoff.json` (signed grant, redemption, unseal record; salted pairing; declared recipient); `handoff_sidecar verify` / the shell recipe; `CLOSEOUT.md` records both digests |
| Device-key rotation and database re-key commands | **CODE** | `break_glass rotate-identity`, `break_glass rekey-db` |
| Device seed file private to its owner | **CODE** | a seed file with any group/other permission bit is refused, naming `chmod 600` |
| Trustee key generation / public-key helper | **CODE** | `break_glass trustee keygen` (run by the trustee; prints the public key and fingerprint, never the secret), `break_glass trustee pubkey` |
| Keyguard migration and passphrase rotation | **GAP** | new vault only |
| `doctor` awareness of `master.keyguard` | **GAP** | manual keyguard record |
| Signed audit-trail review (`log_review attest`) | **GAP** → §4 | review log in the record store |

## 9. Keeping this document honest

Every command, flag, file format id, and quoted message above is taken from
the shipped source (`src/break_glass/cli.rs`, `src/break_glass/trustee_key.rs`,
`src/crypto/passphrase.rs`, `src/bin/break_glass_serve.rs`,
`src/bin/log_anchor.rs`, `src/bin/log_verify.rs`, `src/crypto/mod.rs`, `src/vault/mod.rs`,
`src/log/high_water_mark.rs`, `src/ui.rs` for the stage markers). When a badge here says **PROC** or **GAP** and
the code later enforces the control, the badge changes in the same pull
request — the tracker entry in
[`REMEDIATION-2026-08.md`](REMEDIATION-2026-08.md) ("Ceremony runbook pass")
lists the gaps this document was written around.
