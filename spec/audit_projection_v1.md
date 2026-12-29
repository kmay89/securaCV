# The SIEM projection line format, v1 (`securacv-fhir-audit-projection:v1`)

**Status: 🟡 Draft.** Implemented by `src/audit_projection.rs` and the
`audit_projection` binary (Cargo feature `audit-projection`, off by default),
and independently by the standard-library Python reference model
`spec/fixtures/gen_audit_projection_v1.py`, which writes the goldens in
`spec/fixtures/audit_projection_v1/` that `tests/audit_projection.rs` compares
the Rust output with, byte for byte, and the table of corner records
(`corners.json`, §5) that both implementations are held to. The operator guide, with the reasons
behind each rule, is
[`docs/compliance/SIEM_PROJECTION.md`](../docs/compliance/SIEM_PROJECTION.md).

The lines are shaped as FHIR R4 `AuditEvent` resources. They are **not a
validated FHIR profile**: no `meta.profile` is claimed, no FHIR validator has
been run over them, and the FHIR, IHE and DICOM sources this format leans on
were not reachable when it was written (§8).

## 1. Files

A run writes two files and nothing else:

- `FILE.ndjson`: one `AuditEvent` per line, each line the canonical JSON of
  §2 followed by one `\n`. An empty file is a valid projection (a cursor
  that is already at every head).
- `FILE.ndjson.header.json`: the header (§6), canonical JSON and one `\n`.

An existing file of either name is never overwritten.

## 2. Canonical JSON

The kernel's `securacv-cjson-v1` subset of RFC 8785
(`src/canonical_json.rs`): object keys sorted by UTF-16 code units, no
insignificant whitespace, RFC 8785 string escapes (`\b \f \n \r \t`,
`\u00xx` lowercase for other control characters, everything else literal
UTF-8), integers only. Array order is part of the format and given below.

## 3. The row set and order

Lines come from four device-signed ledgers, in this order, each in chain
order (`ORDER BY id`):

| Ledger (table) | Line `id` prefix | Signing domain |
|---|---|---|
| `break_glass_receipts` | `bg` | `securacv:pwk:break-glass-receipt:v2` |
| `export_receipts` | `ex` | `securacv:pwk:export-receipt:v2` |
| `policy_change_history` | `pc` | `securacv:pwk:policy-change-record:v1` |
| `clock_provenance` | `cp` | `securacv:pwk:clock-provenance:v1` |

A line's `id` is `<prefix>-<seq>`, where `seq` is the row's 1-based position
in its chain. Never projected: `sealed_events`, `tsa_anchors`,
`ots_anchors`, `conformance_alarms`, `checkpoints`. Only the columns
`payload_json`, `prev_hash`, `entry_hash` and `signature` are read; the row's
insertion-time column never is.

There is no selection. A run starts each ledger at genesis or, given a cursor
(a previous header's `heads`, §6), at the row after that ledger's head, and
projects every row to the end. A cursor head whose `entry_hash` is not the
row at its `seq` is refused.

## 4. One receipt line

Every receipt line has:

| Member | Value |
|---|---|
| `resourceType` | `AuditEvent` |
| `id` | §3 |
| `meta.tag` | one coding, `securacv-projection-tag#derived-from-signed-receipt` |
| `type` | a DCM coding (system `http://dicom.nema.org/resources/ontology/DCM`, with `display`) |
| `subtype` | the DCM subtype when the kind has one, then the `securacv-receipt-kind` coding |
| `source.observer.display` | `SecuraCV device` |
| `agent[0]` | role `device`, `requestor: false` |
| `entity[0].what.identifier` | system `https://securacv.invalid/fhir/NamingSystem/receipt-entry-hash`, value the row's entry hash, lowercase hex |
| `entity[0].type` | the `securacv-receipt-kind` coding |
| `entity[0].detail` | the five handles, in this order: `ledger`, `seq`, `signing-domain`, `ed25519-signature` (128 lowercase hex), `lineage-index` (decimal; the index into the header's `lineage` of the key whose Ed25519 signature over `domain_separated_hash(domain, entry_hash)` verifies). Then the kind's own details. All are `valueString`. |

A recognized record's line also has:

| Member | Value |
|---|---|
| `recorded` | the start of the record's own signed `time_bucket`, `YYYY-MM-DDThh:mm:ssZ` |
| `_recorded.extension` | one extension, url `…/StructureDefinition/time-rule`, `valueCode: "bucket-start"` |
| `period.start` | the same instant |
| `period.end` | bucket start + bucket size − 1 s (FHIR's `Period.end` is inclusive) |
| `outcome` | per §5 |

The extension, naming-system and code-system urls share the canonical base
`https://securacv.invalid/fhir` (a `.invalid` name nobody controls, not a
locator).

### 4.1 Per kind

| Receipt row | Kind code | `type` | DCM subtype | `outcome` | Extra |
|---|---|---|---|---|---|
| break-glass `Granted` | `break-glass-granted` | 110113 Security Alert | — | `0` | requester agent, trustee agents, `case-ref` |
| break-glass `Denied` | `break-glass-denied` | 110113 | — | `4` | the `denial-code` extension (§4.2), requester agent, trustee agents, `case-ref` |
| `TokenRedeemed` | `break-glass-token-redeemed` | 110113 | 110127 Emergency Override Started | `0` | `entity[1]`: the redeemed grant's entry hash, `description: "redeemed grant"` |
| `Unsealed` | `break-glass-unsealed` | 110106 Export | 110132 Use of Restricted Function | `0` | `entity[1]`: the redemption's entry hash, `description: "redemption"` |
| `Vetoed` (custody epoch) | `break-glass-vetoed` | 110113 | — | `0` | `entity[1]`: the vetoed grant's entry hash, `description: "vetoed grant"`; no trustee agent (the row names the vetoing trustee, but a veto is not consent) |
| export, by `auth_mode` | `export-self`, `export-api`, `export-paired`, `export-break-glass`, `export-unlabeled` (absent) | 110106 | — | `0` | `batch-size`; requester agent and `case-ref` from `context.operator`; `entity[1]` the `authorizing_receipt`, `description: "authorizing grant"` |
| policy, `bootstrap: true` / `false` | `policy-bootstrap` / `policy-change` | 110113 | 110129 Security Configuration | `0` | `quorum` (`<n>-of-<m>` of the new policy), then `prior-quorum` when there is a previous policy |
| clock provenance | `clock-provenance` | 110100 Application Activity | — | `0` | `observed-offset-s` and `poll-gap-s` when recorded (whole clamped seconds) |

The requester agent (`role: requester`, `requestor: true`) appears whenever
the record carries an operator context; its `who.display` is the
`requester_name` only under `include` names. Trustee agents (`role: trustee`,
`requestor: false`) follow in the record's `trustees_used` order, with
`who.display` the trustee id under `include`, or `trustee-<n>` under `omit`,
numbered from 1 by first appearance in the file. `case-ref` is a detail that
appears only under `include`, after the kind's other details.

### 4.2 Denial codes

A `Denied` reason maps to `securacv-denial-code`, first matching prefix:
`approval count ` → `approval-count-exceeded`; `request time window expired`
→ `request-window-expired`; `unrecognized trustee approvals` →
`unrecognized-trustee`; `insufficient approvals` → `insufficient-approvals`;
anything else → `other`. The line carries
`extension: [{url: "…/StructureDefinition/denial-code", valueCoding}]`; the
reason text is never written.

### 4.3 Never written

`requester_key`, `token_id`, every key on a line, `vault_envelope_id`,
`purpose`, the denial reason, every commitment (`approvals_commitment`,
`policy_commitment`, plaintext, recipient), nonces, `request_hash`,
`change_hash`, `artifact_hash`, the export `window`, the clock record's
`anchor_id`, `token_sha256` and `kernel_version`, the insertion-time column,
and any anchor's genTime.

## 5. Records this build does not know

Before a record is read, its key sets are checked: the record's own keys and
those of `time_bucket`, `request_bucket`, the break-glass `context`, the
outcome variant's body, the export `window`, `context` and
`context.operator`, and each policy's own keys, its trustees' and its
`vault`'s. A key outside the set this build knows, a clock record whose
`schema` is not `securacv/clock_provenance/v1`, a payload that does not parse
as this build's type (an unknown outcome variant or `auth_mode` value), and a
`time_bucket` this format does not place in time all make the line
`unrecognized-record`:

- `type` 110100, `subtype` `[securacv-receipt-kind#unrecognized-record]`,
  `agent` the device only, `entity[0]` with the five handles; no `recorded`,
  `period` or `outcome`.

A `time_bucket` is placed in time only when its `size_s` is at least the
kernel's minimum bucket (`MIN_BUCKET_SIZE_S`, 300 seconds) and it ends no
later than `9999-12-31T23:59:59Z`, the last instant an RFC 3339 time can
name. So no line carries a time finer than the kernel itself would sign. The
break-glass `request_bucket` is read and never written to a line: its key set
is checked, and its extent decides nothing.

A full run reaches this section only for a record the verify pass accepted.
That pass reads break-glass receipts and policy-change records as this
build's own types, so one of those it cannot read (an outcome variant this
build does not know) stops the run at the alarm (§7, kind `unclassified`)
before any line is written. A key this build does not know is not such a
case: the kernel's types pass over it, and the key-set check here is what
catches it. Export receipts are read by that pass without their type, so an
`auth_mode` value this build does not know reaches this section too.

`spec/fixtures/audit_projection_v1/corners.json` holds a record on each side
of each edge of the time rule, with the answer. The reference model writes it
and is held to it; a unit test in `src/audit_projection.rs` holds the Rust to
the same file.

The outcome matches in the implementation are exhaustive with no wildcard
arm, so a new outcome variant in the kernel fails to compile the projection
rather than defaulting.

## 6. The header

| Key | Value |
|---|---|
| `format` | `securacv-fhir-audit-projection:v1` |
| `authority` | `none: a projection of the device-signed receipt ledgers, which are the record` |
| `fhir` | `R4-shaped AuditEvent; not a validated FHIR profile` |
| `names` | `include` or `omit` |
| `time_rule` | `bucket-start` |
| `verify` | `chain_valid`, `verdict`, `identity_verified`, `high_water_mark_checked`, `failure_kind` (null when the pass succeeded) |
| `after` | the cursor the run started after (same shape as `heads`), or null |
| `heads` | per ledger, `{seq, entry_hash}` of its last row, or null for an empty ledger; the next run's cursor |
| `lineage` | the device-key lineage, `[{index, epoch, public_key}]`; empty on the alarm. The keys only: the signed handoffs between them stay in the database |
| `lines` | the number of lines |
| `ndjson_sha256` | sha256 of the NDJSON file, lowercase hex |

The verify pass's own time reading and its timeline warnings are not in the
header: they are not facts about the receipts.

The header is not signed. Its `verify` block records what the projecting
run's pass was given and found (`verdict` is `valid` only when that run pinned
the device key out of band, and `self-consistent; identity unverified` when
it anchored on the database's own key), and its `lineage` is what that run
read from the database. A reader who has only the two files can check a
line's signature against the key the header names, which shows that the files
agree with each other; it shows who signed only when that key is compared
with the device key pinned out of band, and only for a line under the first
key (`lineage-index` 0), because the handoffs to later keys are not in the
header.

## 7. The alarm

When the verify pass fails, the file holds exactly one tool-authored line:

- `id` `source-verification-failed`; `meta.tag`
  `securacv-projection-tag#projection-alarm` (never
  `derived-from-signed-receipt`); `type` 110113; `subtype`
  `[securacv-receipt-kind#source-verification-failed]`; `outcome` `8`;
  `extension: [{url: "…/StructureDefinition/verify-failure", valueCoding:
  securacv-verify-failure#<kind>}]`, the closed failure kind (`unclassified`
  when the pass gave none); `agent` one `projection-tool`;
  `source.observer.display` `audit_projection`.
- No `recorded` or `period`: the alarm has no receipt, so no signed bucket,
  and the projection makes no clock call. R4 makes `recorded` mandatory; this
  line departs from that on purpose.

The header's `heads` equal its `after` (all null without a cursor): a failed
run never advances. The binary exits 1.

## 8. The code systems and what stays unverified

The five code systems are FHIR `CodeSystem` resources in
[`spec/fhir/`](fhir/): `securacv-receipt-kind`, `securacv-denial-code`,
`securacv-projection-tag`, `securacv-agent-role`, `securacv-verify-failure`.
Every code a golden line uses is checked against them, by the Rust tests and
by the reference model.

Unverified: the R4 (4.0.1) primary text (R4 = R4B for AuditEvent is
inferred), the id length limit, `Meta.tag` in R4, the `_recorded`
primitive-extension form, `application/fhir+ndjson`, `.invalid` canonical
URLs, our codes on extensible bindings, the DCM meanings (pydicom 3.0.2's
tables, not dicom.nema.org), and whether SIEM ingesters keep tags.
