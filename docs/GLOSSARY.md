# Glossary — every name this project uses, defined once

SecuraCV has a lot of proper nouns: a platform, a device, a daemon, five
firmware products, three radio channels, a dozen surfaces. This page is the
**one place each of them is defined**, so a newcomer — or an AI assistant
answering someone's question — never has to guess from context.

**How to use it:** each entry is one sentence of "what it is," then where the
real detail lives. Where a name is *often gotten wrong*, the entry says so
explicitly. If this page disagrees with the doc it points at, the doc wins and
this page is the bug.

Related: [the docs map](README.md) · [FAQ](FAQ.md) ·
[brand & positioning](BRAND.md) (canonical naming) ·
[the tree map](CONSOLIDATION.md) (which directory is what) ·
[`spec/witness_dictionary.json`](../spec/witness_dictionary.json) (the
machine-readable vocabulary CI checks)

---

## The three names people mix up

These are the ones that cause the most confusion. Get these right and the rest
follows.

| Name | What it is | Not |
|---|---|---|
| **SecuraCV** | The **witness** — open-source software for the cameras and sensors you already own (the witness kernel plus the signed evidence log), and the platform a Canary runs. The name on the door. | Not the device, not the company |
| **Canary** | The **device**, and the name people say out loud for one. | Not the software |
| **Errer Labs** | The **company** that makes it and holds the trademarks. | Not the product |

Say "a Canary," "your fleet of Canaries," "SecuraCV runs on it." Don't make
someone learn "witness kernel" before they understand what they're getting.
Canonical rules: [`docs/BRAND.md`](BRAND.md).

**Casing.** The platform is written **`SecuraCV`** in all prose, UI, store
listings, and legal text — capital S, capital CV. It is an initialism for
**Secure Computer Vision**. The code layer stays lowercase `securacv` (domains,
package names, bundle IDs, MQTT topics). The repository slug `securaCV` is
grandfathered code-layer history, *not* a third style to copy into prose.

---

## Core concepts

**Witness kernel** — The Rust daemon and library at [`src/`](../src) that turns
camera or sensor input into signed, hash-chained events. Ships as the
`witnessd` binary. This is "the product" in code terms; everything else in the
tree is a wrapper, a device, or a surface.
→ [`kernel/architecture.md`](../kernel/architecture.md),
[the whitepaper](securaCV_whitepaper.md)

**Witnessing (vs. watching)** — The project's central distinction. A watcher
keeps footage and can be asked who was in it. A witness keeps a *record of what
happened* that can be checked later, and structurally cannot answer "who."
→ [why witnessing matters](why_witnessing_matters.md)

**Event** — The unit of output: a short semantic statement like "large object
crossed boundary" or "presence in restricted zone," with a coarse timestamp and
a zone, and no identity. The full vocabulary is enumerated in
[`spec/witness_dictionary.json`](../spec/witness_dictionary.json) and specified
in [`spec/event_contract.md`](../spec/event_contract.md).

**Sealed event / sealed log** — Each event carries a hash of the previous one
and an Ed25519 signature, so the log is *append-only in evidence terms*: you can
add to it, but you cannot silently edit or delete history without the chain
failing verification. Tampering is not prevented — it is made **visible**.
→ [log verification](log_verify.md), [logging](logging.md)

**Evidence envelope** — The versioned, self-verifying container an export ships
in, with a dual Rust↔JS verifier so a recipient can check it without our tools.
→ [`spec/evidence_envelope.md`](../spec/evidence_envelope.md),
[evidence lifecycle](evidence_lifecycle.md)

**Break-glass** — The only path to raw footage: a time-bounded, audited unseal
that requires **n-of-m trustee approvals**. No single person — including the
owner, including us — can open a sealed envelope alone.
→ [`spec/break_glass.md`](../spec/break_glass.md),
[the operator guide](operator_guide.md),
[why exports work this way](why_secure.md)

**Trustee / quorum** — The people who hold approval keys, and the `n-of-m`
policy saying how many of them must sign for a break-glass request to
authorize. Configured once, then rehearsed — see the Operator's Bench in
the Lab.

**The Vault** — The kernel's sealed store of raw frames that break-glass
opens — by quorum, never by one person.
→ [`spec/break_glass.md`](../spec/break_glass.md)

**Vault KEK** — The key that wraps the vault master key under threshold
custody, held only as shares. Designed; not yet in use.
→ [`docs/design/threshold_custody.md`](design/threshold_custody.md)

**Custody share** — One holder's piece of the Vault KEK, a self-describing
`SHR1` file that checks itself against public commitments (`break_glass share
verify`). Any n of m open the KEK.
→ [`docs/design/threshold_custody.md`](design/threshold_custody.md)

**Split** — One dealing of the Vault KEK to a set of holders, named by its
split id. The operational split serves unseals; the recovery split can only
rebuild a lost trustee quorum.
→ [`docs/design/threshold_custody.md`](design/threshold_custody.md)

**Handoff sidecar** — The file that travels with every disclosed file,
`<file>.securacv-handoff.json` (0600): the device-signed rows of the
disclosure that released it, verbatim — the trustees' grant, the
redemption, and the unseal record or export receipt — plus anchors
referenced by hash. Unsigned itself: a carrier, and everything it does not
embed signed is labeled *declared*. Always two words.
→ [handoff sidecars](handoff_sidecars.md)

**Unseal record** — The device-signed `Unsealed` row the kernel appends
after a successful decrypt and before any byte is written: "the device
decrypted envelope E, under redemption R, to the plaintext this salted
commitment fixes." The salt lives only in the handoff sidecar, so the
ledger holds no media fingerprint.
→ [`spec/break_glass.md`](../spec/break_glass.md)

**Recipient commitment** — A salted SHA-256 commitment to the recipient the
operator *declared* at disclosure, signed into the unseal record or export
receipt; the name and salt live only in the handoff sidecar. It fixes the
declaration against later substitution — it does not verify who received
the file.
→ [handoff sidecars](handoff_sidecars.md)

**Authorizing receipt** — The field of a quorum export's receipt that names
the `Granted` break-glass receipt whose token it spent. The requester's
trustee-consented context stays on that grant, named by reference, never
copied into the export ledger.
→ [`spec/evidence_envelope.md`](../spec/evidence_envelope.md)

**Sealed snapshot** — Not the Vault. One camera frame a canary-wap seals when
an alarm it was armed for fires, encrypted to one person's X25519 key; the
Canary keeps only the public half, so it cannot open its own file. Being
single-recipient by construction, it is opened by that key's holder alone —
with `tools/unseal_snapshot.py`, or on the iPhone app's Keys tab.
→ [sealed snapshots](sealed_snapshot_vault.md)

**Coarse timestamps** — Event times are bucketed (10-minute windows) on
purpose, so the log can prove *that* something happened without becoming a
minute-by-minute behavioral diary. Precision is treated as a privacy cost, not
a feature.
→ [timestamping](timestamping.md)

**Attestation tier** — How much the system is willing to vouch for where an
event came from: `device` (the device attested it), `adapter` (an adapter host
did), `ha-bridged` (it arrived via Home Assistant). Enumerated in the witness
dictionary; the tier is shown to the user rather than flattened away.

**Verified** — A reserved word. It means *an Ed25519 signature checked against
a pinned key* — nothing looser. Never use it to mean "probably fine," "seen," or
"heard nearby." (See **presence** below for the deliberately weaker word.)

**Presence** — The weaker claim: "I heard this device recently," self-reported
and **unsigned**. Used for the nearby-device roster. Never a trust boundary.

**Sealed ✓ / Verified ✓ / Failed ⚠** — The three words a kernel event wears
in Home Assistant. *Sealed* — the kernel signed it into its chain. *Verified*
— the **integration's own walk** of the chain tail
(`GET /api/sealed-log?from_seq=`) checked every hash link and Ed25519
signature against the key it pinned when it connected, and covered this
event's type, zone and window. *Failed* — that walk rejected the chain. A
key change is none of the three: it is a Repairs question (compare
fingerprints), and the kernel's own self-check is *Chain OK
(kernel-reported)*, never Verified.
→ [the setup guide](homeassistant_setup.md#what-sealed--verified--and-failed--mean)

**Evidence pack** — What Home Assistant's **Export evidence** hands the
owner: one zip (`securacv-evidence-<date>-<id>.zip`) holding the kernel's
signed export bundle byte for byte, the offline viewer, a README for the
recipient and `WITNESS_KEY.txt` (the public witness key and its
fingerprint). Written under the owner's configuration directory, never a
public path, and downloaded only through an authenticated view with a
24-hour link; the recipient drops the whole zip on the viewer and confirms
authorship by phone with the fingerprint. Each pack is a receipted
disclosure on the kernel. → [the recipient's page](../viewer/README.md),
[the lifecycle](evidence_lifecycle.md)

**Pairing code / paired token** — How Home Assistant earns a credential on a
Docker sidecar. `docker exec securacv pair` prints a **6-digit code** once
(valid ten minutes, five attempts, single-use; the kernel keeps only its
sha256) beside the kernel key's fingerprint; Home Assistant redeems it at
`POST /api/pair` and holds the **paired token** it gets back — 32 random
bytes, long-lived, hashed at rest, the same rights as the kernel's rotating
capability token, revocable by id (`unpair <id>`, `DELETE /api/pair/<id>`,
or removing the integration). Plaintext on the LAN until TLS lands for the
sidecar. Not the Canary **claim ticket** (above), which is a one-time
Bluetooth-to-Wi-Fi second factor, and not a viewer token.
→ [Path 3](homeassistant_setup.md#path-3-home-assistant-container-and-the-docker-sidecar),
[the API](homeassistant_setup.md#pairing-the-docker-sidecar-and-home-assistant)

**Announce (the kernel's)** — The retained, kernel-**signed** MQTT message
(`witness/<kernel id>/announce`) by which a witness kernel offers itself to
Home Assistant: its id, its public verifying key, where its API listens, the
pairing posture, a bucket-start timestamp and an Ed25519 signature — never
a token, a code, the seed or (unless the operator sets
`SECURACV_ANNOUNCE_HOST`) a host. The integration discovers a sidecar by it
but pins the key only from the authenticated API, and refuses an announce a
pinned kernel did not sign. Cleared on a clean shutdown. Fleet-internal
reconciliation on a broker you run, not telemetry.
→ [the security model](security/SECURITY_MODEL.md#home-assistant-pairing-and-what-crosses-your-network)

**Claim (the kernel's)** — The retained message the **integration** publishes
on `witness/claim/<kernel id>` once it manages a kernel —
`{"v":1,"claimed":true,"nonce":…,"claimed_bucket_start":…}`, never an entry
id — on every load and hourly. While a claim fresher than 24 hours stands,
the kernel's MQTT publisher withdraws its own `pwk_*` discovery entities and
the integration's `securacv_*` entities take over; removing the integration
withdraws the claim and the `pwk_*` entities return. `witness/claim_state`
says `claimed` or `unclaimed`. Not a Canary claim ticket.
→ [the migration note](homeassistant_setup.md#entity-ids-pwk_--securacv_)

**Frigate link** — The retained `witness/frigate_link` payload the Frigate
bridge publishes (connected, the ten-minute window Frigate was last heard
in, the mode) and the diagnostic **Frigate link** sensor it drives, on iff
connected and heard within the hour — so a quiet night and a Frigate that
stopped publishing read differently. Never says which camera or what it saw.
→ [the Frigate guide](frigate_integration.md#frigate-link-health-witnessfrigate_link)

**On-glass only** — A Canary Display setting the LAN API refuses to write for
every caller, token or not: `POST /api/set` answers
`403 {"ok":false,"err":"on_glass_only"}` for `wx_direct` (the display's one
opt-in outbound path, the standalone forecast) and `wx_loc` (the coarse
location it uses), so a hand on the glass is the only thing that can flip
them. `GET /api/settings` lists the class under `on_glass`; the display's LAN
page and the iPhone app render it read-only, and neither ever carries the
grid point — only whether one is stored.
→ [the security model](security/SECURITY_MODEL.md#the-networked-products-disclosed-outbound-paths),
[display settings](hardware/display_settings.md)

**Randomart / trust card** — A drunken-bishop ASCII rendering of a device's key
fingerprint, so a human can compare a device's identity at a glance instead of
reading hex. Printed by the device and shown in the Lab.
→ [themed serial console](design/serial_console_theming.md)

**Self-manifest** — A device's own machine-readable report of what it is,
what firmware it runs, and what it can do — the basis for "plug it in and it
proves itself" and for the fleet self-report API.
→ [self-\* roadmap](design/self_star_roadmap.md),
[parity by architecture](FLEET_PARITY.md)

**Watch (a)** — A **bounded period of attention** on something the fleet
already senses: it expires by itself, learns what normal looks like rather
than asking you for a threshold, and is created in one sentence ("keep an
eye on the litter box for two weeks"). Lowercase and with an article — *a
watch*, *the litter box watch* — to keep it distinct from **The Night
Watch**, which is the bedside clock product below. A watch changes what you
are *told*, never what is *kept*, and cannot reach backward (Invariant VI).
→ [watches (design)](design/watches.md)

**Bluetooth setup door** — The way a brand-new Sense, Vision or WAP takes
its Wi-Fi from a phone with one tap: the open Improv Wi-Fi standard over
BLE (`firmware/common/network/improv_core.h`, the pure half; `improv_ble`,
the NimBLE glue; the WAP's `ble_improv`), on an encrypted Just Works link
with no bond kept. **When it is open**, in the header's own words: for a
device with no network saved (a new one nobody owns yet, or one whose
network was cleared), and for an owner's own tap — never for a device that
has an owner and a bad day. So: with **no stored credentials**, for **30
minutes after power-on** (`IMPROV_FIRST_BOOT_WINDOW_MS`; a power cycle
re-arms it, and so does clearing the credentials with the 10 s
factory-reset hold or, on a WAP that does not run standalone, Forget Wi-Fi,
which takes the API token in every mode, ledger F345 (a Forget leaves a
standalone WAP standalone, and `keyless_join_open()` keeps its door shut) —
a software restart does not, the spent time rides across it in RTC
memory); or for **60 s after a short BOOT tap** on a
Sense or Vision (the WAP has no tap door yet). A cleared unit still has an
owner (the hold keeps the witness identity, and a WAP's hold and Forget
Wi-Fi keep its token), but the door goes to whichever client connects
first, so for that half hour a stranger in radio range can give it their
network ([magic pairing](design/magic_pairing.md) §2.2). A saved network that is
*failing* raises the SoftAP recovery portal and **never** opens this door.
While open it is bounded (3 s between credential writes, 10 attempts per
open door, a 3-minute idle disconnect). The fleet beacon carries a *setup
open* bit and a "Sense-AB12" name while it is; the iPhone app's "new Canary
nearby" card (`Shared/NearbyCanary.swift`) is the other half; on a WAP the
**claim ticket** (next entry) finishes the pairing. The `SecuraCV-<kind>-XXXX`
setup network stays underneath as the break-glass path with a key. Built
and host-tested, not bench-tested.
→ [magic pairing (design)](design/magic_pairing.md)

**Claim ticket** — How a phone that just handed a WAP its Wi-Fi through
the Bluetooth setup door ends up *paired* without the bearer token ever
riding Bluetooth (`firmware/common/network/claim_ticket.h`). Once the join
succeeds the WAP mints 16 random bytes (32 hex), readable **once** by the
link that provisioned, within **180 s**, from its own companion GATT
service; the phone spends it on the home LAN with
`GET /api/provisioning-receipt?claim=<hex>`, which answers the same receipt
the BOOT-tap route serves. Two factors: the encrypted link that
provisioned **and** presence on the Wi-Fi the device just joined. A wrong
guess spends nothing; an expired one is burned; a claim that serves leaves
the BOOT tap unspent. Not a bearer token, not a bond, not a pairing key.
→ [magic pairing (design)](design/magic_pairing.md)

**Magic pairing** — The whole one-tap path, named from the person's side:
the iPhone app's "A new Canary is nearby" card → tap → pick a network from
the ones the Canary itself sees → type the password once → iOS's one-tap
pairing sheet → the Canary's own verdict — and, for a WAP, the claim ticket
and the receipt over Wi-Fi, so it is paired from that one tap. The
**Bluetooth setup door** is the device half, the **claim ticket** the
WAP's second factor. Sense, Vision and the WAP's FULL profile today; the
flagship `firmware/canary` build is a follow-up (sweep
[F251](audit/repo_todo_sweep_2026-09.md)); a display keeps its glass
QR. Nothing of it is bench-tested yet.
→ [magic pairing (design)](design/magic_pairing.md),
[the FAQ](FAQ.md#how-do-i-give-a-new-canary-my-wi-fi-do-i-have-to-type-a-setup-key)

**Household key** — Something a household member carries and presents on
purpose to change the **household posture**: a phone or watch key behind that
device's own Face ID or fingerprint, a FIDO2 security key, an NFC card or
sticker, or a button fob. It proves possession, not identity — a borrowed card
reads the same — so the system never names anyone, and a key never rewords,
quiets or delays a witnessed event. The hub-side checker is built and
host-tested; nothing on a Canary acts on a key yet.
→ [the research](research/face_id_without_faces.md),
[`spec/household_keys_v0.md`](../spec/household_keys_v0.md)

**Key satellite** — The door device a household key is presented to: an NFC
reader (a XIAO ESP32-C3 and an ST25R3916 in the reference design) that relays
a fresh hub challenge and the credential's answer, and holds no member
material. Its own device class, never a Canary: no camera, no microphone,
nothing that witnesses. **Not built**; the spec is its contract.
→ [`spec/household_keys_v0.md`](../spec/household_keys_v0.md) §6.3

**Household posture** — The household's mode, `away`, `home` or `night`, and
the only thing a household key may change. `home` lets indoor witnesses sense
tamper only, may be set only by an *intent* credential (one that needed its
holder's own user verification), and lapses on its own: at most 24 hours
after it is issued (12 by default), and a witness counts it for at most
24 hours 5 minutes of its own clock, whatever the hub's clock said; a
card or fob may set only `away` or `night`. It travels as a signed 112-byte
statement, and a witness that cannot verify one against its pinned hub key
behaves as `away`. Always "household posture," never bare "posture," which
already means a Vision event's body posture and the Pocket Canary's bird.
→ [`spec/household_keys_v0.md`](../spec/household_keys_v0.md),
[the decision record](design/household_presence_and_posture.md)

**Projection** — A file derived from receipts that adds no authority; the
receipt is the record. The first one built is the SIEM projection.
→ [`compliance/SIEM_PROJECTION.md`](compliance/SIEM_PROJECTION.md)

**FHIR AuditEvent** — HL7's audit-record resource. SecuraCV's projection is
shaped as an R4 AuditEvent, one per receipt row (not a validated FHIR
profile), written by `audit_projection` behind the off-by-default
`audit-projection` feature.
→ [`compliance/SIEM_PROJECTION.md`](compliance/SIEM_PROJECTION.md)

**IHE ATNA** — IHE's audit-trail and node-authentication profile, which
carries audit records over syslog. Transport is the operator's: SecuraCV
writes files and never sends.
→ [`compliance/SIEM_PROJECTION.md`](compliance/SIEM_PROJECTION.md)

**C2PA witness-manifest profile** — The frozen list of what the signed
content of a SecuraCV export's Content Credentials sidecar contains, and
nothing else: one hard
binding over the whole bundle, `c2pa.created` bound to the `ruleset_hash`,
typed declared redactions, the `org.securacv.witness_v2` assertion, a
derived (never random) instance id, and a device CA the witness chain's own
key vouches for; no EXIF or GPS, no thumbnails, no soft bindings, no
precise times. Profile v1 holds an export sidecar to 24 numbered rules,
checked by `c2pa_profile`
behind the off-by-default `c2pa-export` feature; revision 1 admits one
optional RFC 3161 time stamp beside the signed content (on the claim
signature, or detached over the sidecar bytes), checked by rule 24 against
a pinned TSA certificate; revision 2 adds a second kind, the *disclosed
frame* (below), with rules 25 to 29, and leaves an export's 24 rules and
report as they were. The checker reads what a
C2PA reader reports, not bytes the signature does not cover, and it can say
whose device a sidecar is from only when given that device's key
(`export_verify` gives it the key the bundle's receipt verified under). One
stock validator, `c2patool` at one pinned version, reads the profile's
fixture on a schedule and is held to a committed record of what it displays;
no other validator, and no other manifest, has been tried.
→ [`spec/c2pa_witness_profile_v1.md`](../spec/c2pa_witness_profile_v1.md),
[design](design/c2pa_export.md)

**Disclosed frame** — A raw frame the vault released under a quorum (a
trustee-approved token redeemed, the envelope decrypted, a device-signed
`Unsealed` record written first), and, with `break_glass unseal
--c2pa-png` (feature `c2pa-media`), the lossless PNG of it that carries an
embedded C2PA manifest: the profile's frame kind. Its manifest names the
`Unsealed` record as its receipt, opens a manifest-less *parent* ingredient
named from that record (the sealed original), and declares the SHA-256 of
the pixels; the PNG holds no metadata chunk, and its image data is held to
exactly the image. `c2pa_profile check --png` holds one to the profile from
the PNG alone: it does not read the ledger, so it does not show that the
record exists. No stock validator has read one yet.
→ [`spec/c2pa_witness_profile_v1.md`](../spec/c2pa_witness_profile_v1.md) §13,
[design](design/c2pa_export.md) §2.9

**CAWG identity assertion** — The Creator Assertions Working Group's
assertion that names a person in a C2PA manifest. SecuraCV's design names
only the person the cited receipt records, as publisher; designed, item 7 CP5.
→ [`compliance/CAWG_COSIGNING.md`](compliance/CAWG_COSIGNING.md)

**Qualified electronic ledger** — An eIDAS category (Arts. 45k/45l) whose
records, as commonly cited, carry a legal presumption of ordering and
integrity; the article text was not read here, so that content is unverified
(see the map). SecuraCV is not one and seeks no such status.
→ [`compliance/eidas_qualified_ledger.md`](compliance/eidas_qualified_ledger.md)

**ALCOA+** — Data-integrity attributes, as commonly listed for pharmaceutical
and medical records: attributable, legible, contemporaneous, original,
accurate, and complete, consistent, enduring, available. The list follows
common usage and is unverified against the PIC/S and MHRA guidance (see the
map).
→ [`compliance/alcoa_plus.md`](compliance/alcoa_plus.md)

**BS 10008** — The British standard on the evidential weight of electronic
information. Mapped by topic only, because the standard was not read.
→ [`compliance/BS10008_OPERATOR_PACK.md`](compliance/BS10008_OPERATOR_PACK.md)

**Validation sheet** — Per-ruleset reliability documentation: what a ruleset's
events assert and do not, and whether any validation was performed (by
SecuraCV, never). Designed, item 7 CP3.
→ [`compliance/VALIDATION_SHEETS.md`](compliance/VALIDATION_SHEETS.md)

**Compliance map** — A JSON file that maps one regime's clauses to SecuraCV
mechanisms, each row with one status from a closed vocabulary
(`structural`, `procedural`, `designed`, `not-applicable`, `not-pursued`) and
evidence a linter holds to the disk. A map, never a determination.
→ [`compliance/README.md`](compliance/README.md), [`compliance/STATUS.md`](compliance/STATUS.md)

**Fleet** — **The word for a group of Canaries.** Not "flock" — that word is
off-limits in all copy, identifiers, and comments (a company called Flock
soured it); the only exception is the Unix `flock(2)` syscall. Rule:
[`CLAUDE.md`](../CLAUDE.md), [`AGENTS.md`](../AGENTS.md).

---

## The privacy invariants

Seven structural rules the system is built around. They are `can't`, not
`won't` — the surveillance code was never written, so there is no setting to
turn off. Canonical text: [`spec/invariants.md`](../spec/invariants.md);
enforcement story: [governance & invariants](governance_and_invariants.md).

| # | Name | In one line |
|---|---|---|
| I | No raw export | Raw frame bytes have no public accessor; the only way out is break-glass |
| II | No identity substrate | No face embeddings, plate strings, re-ID vectors, or demographic estimates exist |
| III | Metadata minimization | Coarse timestamps, local-only zone IDs, single-use correlation tokens |
| IV | Local ownership | Logs stay local; no remote indexing, no telemetry |
| V | Break-glass by quorum | Raw media needs n-of-m trustee approval |
| VI | No retroactive expansion | A new ruleset cannot be applied to already-recorded data |
| VII | Non-queryable | No bulk search, no identity selectors |

**The root paradox** — The honest limit: every guarantee above assumes an
uncompromised host. What host compromise does and does not break is written
down rather than glossed over.
→ [the root paradox](root_paradox.md)

---

## Pipeline types (what an agent will meet in the Rust)

**`RawFrame`** — Pixels. `data` is private, with no public getter, no `Clone`,
no `AsRef<[u8]>`. The single escape hatch is `export_for_vault()` behind a
`BreakGlassToken`. → [`src/frame.rs`](../src/frame.rs)

**`InferenceView`** — The restricted view a detector gets: enough to detect,
never a handle it can copy pixels out of.

**`DetectorBackend`** — The trait a detection engine implements. It is an
**audit boundary**, and in the production pipeline it runs inside a forked,
seccomp-restricted child process that denies filesystem, network, `execve`,
`ptrace`, and `process_vm_*`. It is a denylist — defense in depth, not an
airtight allowlist. → [`src/detect/backend.rs`](../src/detect/backend.rs),
[inference backends](inference_backends.md)

**`DetectionResult` / `Detection`** — What a backend may return: classes and
boxes, never identity. `ObjectClass` is `Person | Vehicle | Animal | Package`,
plus `Unknown` for a detection the backend could not class — deliberately
*not* `Face` or `LicensePlate`.

**`CandidateEvent` → `SealedEvent`** — A detection becomes a candidate event,
then is sealed into the hash chain.

**`ReprocessGuard`** — The mechanism enforcing Invariant VI: it checks the
ruleset hash so new rules cannot reprocess old data.

**`FailureType`** — The system-trace vocabulary for honest failure
(`StorageFull`, `ClockSkew`, `PowerLoss`, `GapMissingData`, …). Gaps are
recorded, not hidden. → [failure semantics](failure_semantics.md)

---

## The device line

Firmware products live under [`firmware/`](../firmware). The canonical product
list is [`firmware/flavors.json`](../firmware/flavors.json); per-build feature
truth is [`firmware/build_matrix.json`](../firmware/build_matrix.json).

| Name | Status | What it is |
|---|---|---|
| **Canary WAP** | shipping | The recommended first build — captive-portal setup, SD storage, mesh. XIAO ESP32-S3 Sense. |
| **Canary Vision** | shipping | Camera + on-device person detection, reports to Home Assistant. |
| **Canary Sense** | shipping | Presence and breathing radar (60 GHz MR60BHA2) — care and wellbeing without a camera to point. |
| **Canary Pool** | design | *Design-stage* — an outdoor pool/spa water-chemistry node (pH · ORP · water temp · TDS) that publishes to the fleet; the Dash already renders its cards. ESP32 + Atlas EZO or industrial differential probes. See [pool water-monitor research](research/pool_water_monitor.md). |
| **Canary Sentinel** | design | *Phase 1a — fusion core host-tested; the signed network/witness firmware is compile-gated in CI but has not run on hardware; no released build.* Multi-sensor fusion guardian: PIR + radar + WiFi CSI + WiFi/BLE + light, scored for corroboration across physically independent channels. Lite / Standard / Heavy tiers. See `firmware/FIRMWARE_VARIANT_AUDIT.md`. |
| **Canary Doorbell** | design | *Design-stage* — the doorbell that **cannot** become a surveillance camera: no live view, no inbound talk, no clips, no faces (Invariants I/II), and in their place — as design targets, none benchmarked — a signed small-object custody chain on the doormat, radar approach/dwell, a LAN ring targeted at sub-second, and a glow ring that never lies. The released [Vision Doorbell case](hardware/enclosure/canary_vision_doorbell.scad) is a doorbell-shaped case for a Vision today (its button and glow ring are in the Vision firmware, host-tested but not yet bench-tested — [wiring](hardware/canary_vision_doorbell_wiring.md)); the Linux-core Pro is paper. See the [doorbell dossier](hardware/canary_doorbell_research.md). |
| **Canary Display** | prototype | The wall displays and dashes — the ambient surface a household actually looks at. |
| **Canary OTA** | software | The signed update engine (`firmware/common/ota`): the daily pull path and, on the WAP, BLE OTA v2 — product and version under one Ed25519 release signature, the same anti-rollback floor, a BOOT-button rescue for downgrades — with A/B rollback. |
| **Canary Fence Guard** | idea | *Concept — nothing builds yet.* Boundary/perimeter variant. |
| **The Tin Can** | design | Design-stage kids' wrist Canary on the AMOLED watch board: two kids "tie a string" and knock at each other, with **no voice, no text, no location, no cloud**. The refusal list *is* the design. |
| **The Night Watch** | design | Phase-0 bedside clock on the same AMOLED watch board. Ships `GoDark` — genuinely off, which only AMOLED allows — under one rule that outranks the owner's preference: *silence is never rendered as safety*, so fleet trouble or a clock unsure of the time breaks blackout every time. |
| **The Nightlight** | prototype | The kid-facing Canary Display flavor on the Waveshare ESP32-C3-LCD-1.47 pocket board (`canary-display-nightlight-c3`): a 7-segment clock over a lamp wash (warm Lantern orange · Rainbow · Moonbeam white), with the living canary visiting on the household's rhythm. The lamp is decor and never a status — this flavor never renders safety as light — and backlight duty is HAL-capped at 50% for heat (a `can't`, not a `won't`). Not **The Night Watch** (the AMOLED watch-board clock); this one lives in the [C3 pocket case](hardware/enclosure/README.md). |
| **The Pocket Canary** | design | Phase-0 virtual pet: Tamagotchi's charm without its guilt loop. It cannot die, has no bell, has no random reward, and stops paying growth once the day's care is done. See **the Weather / the Bond**. |
| **The Weather / the Bond** | design | The two channels the Pocket Canary keeps separate. **The Weather** is real fleet health and owns the bird's *posture* (it is diagnostic and never faked). **The Bond** is the child's own care history and owns the bird's *growth* (it is openly a game). Real household hygiene feeds the Bond as a bonus — and there is deliberately no penalty direction, because a child must never be made to feel responsible for a red fleet. |

Statuses are the evidence-derived confidence ladder from
[`canary-local/devices/figures.json`](../canary-local/devices/figures.json):
**shipping** (committed STLs + a firmware config + a released catalog variant),
**prototype** (in development — not committed to print), **idea** (a research
note and a sketch; it renders as a dashed ghost, never as a product). The
ladder's fourth rung, **confirmed**, sits between prototype and shipping; no
device-line row carries it today. Those verdicts are derived from evidence on
disk, never hand-typed. Two labels sit outside the ladder: **design** marks a
row with no figures.json entry yet — still on paper, nothing to derive a
verdict from — and **software** marks Canary OTA, a firmware subsystem rather
than a physical thing the ladder measures. Only **shipping** rows have
released, build-it-today parts.

**Board tier** — Every board is labeled `verified` (proven on real hardware)
or `compile-tested` (builds in CI, not yet bench-proven). The distinction is
published rather than blurred; see [`firmware/boards/boards.json`](../firmware/boards/boards.json)
and [what still has to be true](BRAND.md) in the brand doc.

---

## Radios & channels

Three separate channels, deliberately different trust models. Mixing them up is
the most common misreading of this project.

**Opera** — The household mesh protocol: how a household's own Canaries stay
in sync. It runs over ESP-NOW, which needs the radio on a shared channel but
not an access-point association (the WiFi bridge and BLE fallback in the spec
are not built, and the BLE control plane in the tandem doc is design only). An
`opera_secret` is never written to or read back from NVS on a board without
flash encryption (audit O2). That keeps the household secret off every
board without flash encryption; it does **not** make it confidential at rest
on a board with flash encryption on, because flash encryption does not cover
NVS.
→ [`spec/canary_mesh_network_v0.md`](../spec/canary_mesh_network_v0.md),
[BLE mesh + Opera tandem](BLE_MESH_OPERA_TANDEM.md),
[threat model](security/THREAT_MODEL.md#opera-mesh-household-trusted)

**Chirp** — The community witness channel: neighbors corroborating an event,
with ephemeral session keys (never persisted — that's the privacy firewall
between Chirp and Opera) and confirmation counted as unique signing pubkeys.
→ [`spec/chirp_channel_v0.md`](../spec/chirp_channel_v0.md)

**Beacon** — The higher-trust, narrow life-safety advisory channel, held to
smoke-detector-grade reliability. Every alert needs **two distinct device
signatures**; no automatic origination by sensors; no PII on the wire; never
impersonates an official alert (CI-linted). It is explicitly *not* a
neighborhood-watch or suspicious-person reporting system.
→ [`spec/beacon_channel_v0.md`](../spec/beacon_channel_v0.md), and the Beacon
invariants in [`AGENTS.md`](../AGENTS.md)

**WiFi CSI** — Channel State Information: sensing motion from how a room
disturbs existing WiFi, with no camera involved.
→ [CSI quickstart](csi_quickstart.md), [CSI modules](csi_modules.md)

**mmWave radar (MR60BHA2)** — The 60 GHz presence-and-breathing sensor behind
Canary Sense. → [MR60BHA2 design](canary_sense_mr60bha2_design.md)

**Meshtastic** — Third-party LoRa mesh the project integrates with for
long-range witnesses. → [Meshtastic integration](meshtastic_integration.md)

---

## Surfaces (the things a person actually touches)

**The Lab** — [`canary-local/`](../canary-local) — the offline, in-browser guide
where **the real shipping firmware, compiled to WebAssembly**, runs in the page:
flash a blank chip, watch it boot, check its cryptographic birth certificate,
all with no hardware. The project's most differentiating asset.
→ [`canary-local/README.md`](../canary-local/README.md)

**The Test bench** (was: "the Playground") — the middle workshop of the
Lab → Test bench → Factory story: the on-device peripheral bench, a
network-silent build of Canary Display (`FEATURE_PLAYGROUND`) where a maker
wires a real peripheral and reads its serial. Told at
`securacv.com/playground` — the URL keeps the historic slug, and code
identifiers (`playground.json`, the firmware `playground/` sources) keep
the old name on purpose. The Lab manifest
(`canary-local/build-line.json`) carries the rename.
→ [the help ecosystem layout](design/help_ecosystem_layout.md)

**The Factory** — "how is one born": the whole-flash factory image
(`firmware/scripts/make_factory.py`), first-flash-seeds-NVS, and the
SLSA/Rekor birth certificate, told at `securacv.com/factory`.
→ [the help ecosystem layout](design/help_ecosystem_layout.md)

**The Flasher** — The desktop app ([`desktop/`](../desktop)) that flashes and
tends devices. **Note for contributors:** there are *two* flashers — the
in-browser one (`canary-local/assets/`) and this desktop app (`desktop/src/`) —
and they share no UI code. A user-facing diagnostic added to one must be added
to the other. → [browser flasher](browser_flasher.md)

**The Lab desktop app** — [`desktop-lab/`](../desktop-lab) — a Tauri shell
around the browser Lab for Mac/Linux. A different app from the Flasher.

**The companion app (iPhone / iPad / Apple Watch)** — [`ios/`](../ios) — the
living-with-it witness console: smoke-alarm-grade alerts with honest delivery
states, the fleet on the wrist and the Lock Screen, Siri/Shortcuts/Focus, and
Ed25519 chain verification on the phone itself. Not a flasher, not a camera
app (there are no pixels to show). Built and CI-tested; App Store
availability pending. → [`ios/README.md`](../ios/README.md)

**The Hub** — Home Assistant on a Raspberry Pi, running the kernel as an app
([`privacy_witness_kernel/`](../privacy_witness_kernel)) plus the integration
([`custom_components/securacv/`](../custom_components)). Headless by default —
it never needs a screen: the desktop Flasher writes its card, and either the
Flasher or the iPhone app's Set up walkthrough finishes it after first boot
(the account, the broker, the kernel), since Home Assistant OS runs nothing
from the card itself.
→ [the full stack, end to end](full_stack_setup.md),
[Home Assistant setup](homeassistant_setup.md),
[a truly headless hub install](hub_headless_install.md)

**The hub display** — The opt-in extra (`--with display` / the Flasher's "Also
install the hub display" tick) for a hub with an HDMI touchscreen plugged in:
it installs the community **HAOSKiosk** add-on, a small browser running on the
hub itself that shows the household dashboard on that screen, touch included.
Not **Canary Display** (the ESP32 device line) and not **the Witness Wall**
(the Apple TV app) — this is a screen on the hub Pi itself. Zero footprint
unless chosen; with no screen attached the add-on simply won't start.
→ [the full stack](full_stack_setup.md),
[hub validation runbook](hub_validation_runbook.md)

**The Witness Wall** — The Apple TV surface: the *verified record* on the shared
screen for homes and venues, not a wall of live feeds. It reads a hub's fleet
roll-call (`GET /api/fleet`, next entry). From a Home Assistant add-on
install that takes two steps: enable the kernel's 8799 host port (it ships
disabled, and enabling it opens the roll-call to your LAN) and type
`http://<host>:8799` into the Wall once; on the Docker sidecar the port is
already published and the roll-call lists the kernel alone until
`SECURACV_FLEET_ROLLCALL=1`. It says *Verified* only once it is
paired: the operator mints a viewer token on the hub (`witness_api
mint-viewer-token --label <s>` on a host install; on the `witnessd` image,
`docker exec <container> witness_api mint-viewer-token --label <s>` in a
container started with a token path, as
[Mint a Witness Wall viewer token](container.md#mint-a-witness-wall-viewer-token)
walks; in the Docker sidecar, `docker exec securacv entrypoint.sh
mint-viewer-token --label <s>`), whose one-line receipt carries a token good
for `GET /api/sealed-log` alone and the kernel's key, which the Wall pins
once the receipt is pasted into its Settings → Verification; an unpaired
Wall shows the devices' own report. The add-on has no control that mints
one yet, so an add-on install gets the roll-call, not a walk.
→ [tvOS docs](tvos/README.md),
[Home Assistant setup](homeassistant_setup.md#witness-wall-the-fleet-roll-call),
[viewer tokens](homeassistant_setup.md#viewer-tokens-witness-wall)

**The fleet roll-call** — `GET /api/fleet`: the coarse fleet read a hub, a
Canary WAP and a Canary Display each answer without a token (on the hub, the
only route besides the `/health` liveness check that needs none), in coarse
words only — name, online, chain verdict,
product, and the per-room presence / occupants / breathing words while a peer
is proven online; never an event, a zone or a key. From the Home Assistant
add-on it lists the kernel first, then every Canary the MQTT bridge has heard
and pinned; the Docker sidecar, whose port is published for Home Assistant
pairing, serves only the kernel's own row unless its owner opts in with
`SECURACV_FLEET_ROLLCALL=1` — who is home is never a side effect of pairing. `online` means a signed, chain-advancing publish verified against
the pinned key within the last 180 s — stronger than a heartbeat, not a
liveness proof. Each source answers the CORS preflight; the hub admits
browser pages from an origin allow-list, the boards any origin.
→ [`tvos/discovery/DISCOVERY.md`](../tvos/discovery/DISCOVERY.md) (the
contract), [`src/fleet_peers.rs`](../src/fleet_peers.rs)

**The SecuraCV app** — The Home Assistant OS add-on
([`privacy_witness_kernel/`](../privacy_witness_kernel), store name
**SecuraCV**; the slug and the kernel device's model name keep the old
*Privacy Witness Kernel*) that runs the witness kernel in Frigate mode, with
a wizard that reads Frigate's cameras and asks for nothing, holds no
Supervisor role, and carries the integration — installed into
`/config/custom_components` only on the person's click, updated only in its
own marked copy, never with an automatic restart.
→ [Path 1](homeassistant_setup.md#path-1-home-assistant-os--the-securacv-app),
[the app's documentation tab](../privacy_witness_kernel/DOCS.md)

**The Docker sidecar** — One container ([`docker/sidecar/`](../docker/sidecar))
wrapping `witness_api`, `frigate_bridge` and `event_mqtt_bridge` beside a
Docker Frigate, for a Home Assistant Container install (or no Home Assistant
at all). Binds every interface and publishes port 8799 from the first start
so Home Assistant can pair with the 6-digit code `docker exec securacv pair`
prints; `doctor` is its setup check, `unpair` its revocation.
→ [the Frigate guide](frigate_integration.md#quick-start-docker-no-home-assistant)

**The SecuraCV dashboard** — Settings → Dashboards → Add dashboard →
**SecuraCV**: a Lovelace **strategy** (`custom:securacv`) the integration
ships, which builds the whole page from whatever SecuraCV entities exist —
the chain-status header, Today's verified timeline, one tile per camera, the
digest, health, the Canaries. The timeline card below is its centerpiece
and can be added alone. → [the dashboard and the card](lovelace_timeline.md)

**The Verified Timeline card** — The Home Assistant Lovelace card that shows
✓-badged events on a dashboard. → [Lovelace timeline](lovelace_timeline.md)

**The Doctor / checkup** — The symptom-first fix-it flow ("mine needs help") on
the website and in the Lab.

**The Builder / Showroom** — Browser tools for fitting an enclosure to your
hardware (dropdowns in, STL out) and turning every case over in 3D.

**Maker Corps** — The four-tier maker community: how someone goes from printing
one case to selling kits. Paired with the free **"Works with SecuraCV"** badge
anyone may earn under the trademark policy.
→ [`TRADEMARK.md`](../TRADEMARK.md), [trademark grants](trademark-grants.md)

---

## Process & engineering vocabulary

**Flight rules** — The engineering constitution: rules earned from real
failures, each written down once so it is never re-learned.
→ [`docs/FLIGHT_RULES.md`](FLIGHT_RULES.md)

**The witness dictionary** — [`spec/witness_dictionary.json`](../spec/witness_dictionary.json):
one machine-readable source of truth for every vocabulary that is otherwise
duplicated as constants across Rust, Python, JavaScript, firmware C++ and
Swift (the Apple apps' `EventVocabulary`). `scripts/lint_dictionary_sync.py`
parses the real source in each language and
fails CI if any copy drifts. To change a vocabulary, edit the dictionary first.

**Anchor subject** — What an RFC 3161 anchor row says it covers: `chain_head`,
`export_receipt_head`, `break_glass_receipt_head`, `policy_head`,
`clock_provenance_head`, or a bare `digest`. A label the tools re-derive from the token and the ledgers, never
trust — a court kit packages by hash, not by label.
→ [timestamping](timestamping.md)

**Anchor policy** — The operator's JSON declaration
(`securacv-anchor-policy:v1`) of which TSAs anchor which ledger heads and in
which declared role (`qualified` / `independent`); `log_anchor verify --policy`
checks countersignatures, count and distinctness against it, never legal
status. → [timestamping](timestamping.md)

**Clock provenance** — The device's own clock measured against an RFC 3161
token's `genTime`: `witnessd` seals one device-signed, hash-chained,
never-pruned record per anchor row (whole seconds, clamped to ±3600, with the
measured poll gap that bounds it, bound to the token by its SHA-256; a row
already there when a daemon starts gets a *binding-only* record). The
ledger's head is the anchor subject `clock_provenance_head`. It answers "the
device's clock was wrong" with a signed measurement; it never makes an
event's 10-minute bucket finer. → [timestamping](timestamping.md) ·
[design](design/clock_provenance.md)

**OpenTimestamps proof** — A `.ots` file over a SHA-256 digest: a chain of
hash operations from the digest to a calendar's commitment and, once the
calendar has committed it, to a Bitcoin block's merkle root. `anchor-all`
stores one per (subject, calendar) in `ots_anchors`; a court kit packages
them as `anchors/ots-NNNN-<subject>.ots`. Once its path is checked against a
block header you trust, it shows existence before that block, never identity;
a pending proof is not yet evidence of time. → [timestamping](timestamping.md) ·
[design](design/opentimestamps_leg.md)

**Calendar (OpenTimestamps)** — A public server that aggregates submitted
commitments into one Bitcoin transaction. A relay, not an authority: once a
proof reaches a Bitcoin block it needs no trust in the calendar. Declared in
the anchor policy's `ots` object by name and URL. →
[timestamping](timestamping.md)

**Commitment (OpenTimestamps)** — What a calendar receives:
`SHA256(hash ‖ 16 fresh random bytes)`, a fresh nonce per subject, calendar
and run, so no calendar sees a ledger head or an empty-ledger sentinel. →
[timestamping](timestamping.md)

**Attests Bitcoin block N / Confirmed in Bitcoin block N** — "Attests": the
proof carries a Bitcoin attestation at height N, a claim anyone can write
into a file. "Confirmed": `log_anchor verify` matched the proof's path to the
merkle root of block N's header, supplied by the verifier
(`--bitcoin-headers`). Only confirmed rows count toward an anchor policy;
court kits say "attests", because the reader runs the comparison. →
[timestamping](timestamping.md)

**Pending (not yet in a Bitcoin block)** — An OpenTimestamps proof whose only
attestation names a calendar that received the commitment. Not evidence of
time; `anchor-all` polls it for an upgrade for 7 days. →
[timestamping](timestamping.md)

**Empty-ledger sentinel** — The fixed per-subject digest `anchor-all` requests
when a ledger has no head yet, so a scheduled run always sends the same number
of requests. Stored as a `digest` anchor; proves nothing about any ledger.
→ [timestamping](timestamping.md)

**Parity by architecture** — The rule that a fleet-wide capability lives in one
host-tested `common/` core so a single edit reaches every board — never a
per-board copy-paste. → [`docs/FLEET_PARITY.md`](FLEET_PARITY.md)

**Device manifest** — `devices/<slug>/device.json`: one file per Canary that
holds the ids the seven other device files use (board, envs, emulator twin,
figure, CAD, flasher product) and, as **owner**, the board and module knobs
its case is cut around (`cad.params`; `cad.also` names a second case file of
the same build — the Vision's doorbell). `gen_cad_params.py` writes those
knobs into the `.scad`, `scripts/lint_device_manifests.py` proves every join,
and `scripts/regen_cad.py` runs everything downstream of an edit in order.
→ [`devices/README.md`](../devices/README.md)

**Broker TLS mode** — How a Canary's MQTT link is protected, one NVS byte:
`0` plain (the default on every Canary with a broker link), `1`
CA-verified, `2` SHA-256 fingerprint pin, `3` lab (no verification — chosen
by name, warns on every connect). Stored as `mqtt_tls` (the CA in `mqtt_ca`,
the pin in `mqtt_fp`) on canary-display / -sense / -vision, the
`firmware/canary` flagship and the unreleased canary-sentinel's Phase 1a
build, and as `mqtt.tlsmode` on canary-wap, which honors `0` and `1` only;
the canary-display nightstand-c6 is built plain-only and refuses every mode
but `0`. Fail-closed: a mode missing its CA or pin refuses to connect rather
than downgrading. Per-variant truth:
[`FIRMWARE_VARIANT_AUDIT.md`](FIRMWARE_VARIANT_AUDIT.md); compile-tested by
CI and host-tested, not bench-tested against a TLS broker.

**TLS pin** — `tls_cert_fp`: the SHA-256 fingerprint of a Canary's
self-signed HTTPS certificate, on a Canary that serves HTTPS — a Canary WAP
built with its HTTPS server, or a `firmware/canary` flagship built with
`FEATURE_HTTPS` (its dev builds since 2026-09; off in release, not yet
bench-tested). None does on a stock build today: the on-device certificate
step compiles out, so no unit has a certificate or a pin (F15). It is
carried in the provisioning receipt (and the WAP's
pairing QR). The iPhone app dials an https Canary only through that pin (an
exact match on the leaf certificate) and refuses one it has no pin for. Not the
broker pin (`mqtt_fp`, above), which protects the other direction.
→ [`ios/README.md`](../ios/README.md)

**The SBOM** — The software bill of materials. The firmware one,
[`sbom/sbom-firmware.cdx.json`](../sbom/sbom-firmware.cdx.json), is derived
from the build inputs by `scripts/gen_firmware_sbom.py`, committed,
byte-gated and CycloneDX 1.5 schema-validated on every PR
(`--check --validate`); the Rust and Node documents are produced in CI, and
all three are attached to every release cut from October 2026 on (the firmware,
Flasher, Lab and kernel release workflows call `sbom.yml` once published;
earlier releases mostly carry none). → [`sbom/README.md`](../sbom/README.md)

**Release buttons** — The operator's index of every release action, when to
press it and when not to. The default is **Actions → "Update everything (only
what needs it)"**. → [`docs/RELEASE_BUTTONS.md`](RELEASE_BUTTONS.md)

**Maturity labels** — Specs declare themselves 🟢 Stable / 🟡 Draft / ⚪
Spec-only, and the reader is told to check before treating any document as a
contract. → [`spec/README.md`](../spec/README.md)

**Watch profile** — A Canary Vision runtime preset that tunes one firmware
for a specific job: `room_presence` (the default person witness) or
`litter_box` (a cat-detection model watching the box — visit and wellness
alerting). Selected from HA's "Watch profile" select; applies recommended
tuning in one step and retargets the fleet beacon's detect class, while the
event vocabulary and signed witness record stay identical across profiles.
→ [`docs/hardware/grove_vision_ai_v2_guide.md`](hardware/grove_vision_ai_v2_guide.md) §9

---

## Words we deliberately do not use

| Never | Instead | Why |
|---|---|---|
| "flock" (of Canaries) | **fleet** | A company called Flock soured the word. Only exception: the Unix `flock(2)` syscall. |
| "verified" loosely | "heard," "reported," "presence" | "Verified" is reserved for a checked Ed25519 signature against a pinned key. |
| "verified" for a kernel's self-check | **"Chain OK (kernel-reported)"**, `kernel_reported_chain_ok` | A kernel vouching for itself with its own key is not a check you ran; only the integration's walk, or the recipient's viewer, earns the word. |
| face recognition, plate reading, gait, re-ID, demographics | — | Not disabled — **absent**. Invariant II; never implement. |
| "secure" as a bare adjective | the specific property | Say what can't happen and what still has to be true. |
| words that claim a standing under a regime, about SecuraCV | "maps to", "designed to support", "shaped as" | The determination belongs to the regulator, the assessor, the court or the operator; the list lives once, in `scripts/lint_compliance_map.py`. |
| performance claims without benchmarks | "varies by hardware; benchmark first" | Claims discipline. On the site, review keeps them out (no site test looks for them); here, `scripts/lint_bench_rows.py` fails the build on a pasted [benchmark](BENCHMARKS.md) table. |

---

## Where to go next

- **"What is this project?"** → [why witnessing matters](why_witnessing_matters.md)
  then [the whitepaper](securaCV_whitepaper.md)
- **"Common questions, plainly answered"** → [FAQ](FAQ.md)
- **"I want to build one"** → [getting started with Canaries](getting_started_canary.md)
- **"I'm an AI agent working in this repo"** → [`AGENTS.md`](../AGENTS.md)
- **"Which directory is which?"** → [the tree map](CONSOLIDATION.md)
