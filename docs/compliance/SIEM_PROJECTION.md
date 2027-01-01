# SIEM projection — operator guide

**Status: built (item 7 CP2), behind the off-by-default `audit-projection`
Cargo feature.** This page is what the `enterprise_assurance` row
`siem-export` and the `hipaa_164_312` row `164.312(b)-siem` point at. The
line format is [`spec/audit_projection_v1.md`](../../spec/audit_projection_v1.md).
Shipping the file as syslog (the `atna-syslog` row) is item 7's CP4 and is
not covered here. Every FHIR and DICOM detail below that rests on a source we
could not fetch is marked unverified (the HL7, IHE and DICOM hosts were
unreachable when it was written).

## What it is, and what it is not

A **projection**: a file derived from the device-signed receipt ledgers that
reshapes each receipt row into a FHIR R4-shaped `AuditEvent`, one per line
(NDJSON), for a security-monitoring system to ingest. It adds no authority.
The receipts are the record; the file says so on every line (the tag
`derived-from-signed-receipt`) and in its header (`authority`).

- It is written by a read-only binary, `audit_projection`, behind a Cargo
  feature `audit-projection` that is off by default, so the consumer build
  carries no SIEM shaper. It opens the database read-only and runs the same
  full verify pass as `log_verify` before it reads a single row.
- It is a file the operator ships with the operator's own forwarder. There
  is no listener, no route, no push and no network code.
- It is not a validated FHIR profile: no `meta.profile` is claimed, because
  the IHE BALP disclosure profiles require a Patient entity this record does
  not have, and no FHIR validator has been run over the lines.

## Build and run

```sh
cargo build --release --features audit-projection --bin audit_projection

# First run: every ledger from genesis.
audit_projection project --db witness.db --public-key <genesis key hex> \
  --omit-names --out audit-0001.ndjson

# Later runs: only the rows after the previous header's heads.
audit_projection project --db witness.db --public-key <genesis key hex> \
  --omit-names --after audit-0001.ndjson.header.json --out audit-0002.ndjson

# Re-derive a file byte for byte from the database.
audit_projection check --db witness.db --public-key <genesis key hex> \
  --in audit-0002.ndjson
```

- The database key comes from `--db-key` (or `SECURACV_DB_KEY`), else is
  derived from `--device-key-seed` (or `DEVICE_KEY_SEED`), else from the seed
  file `witnessd` keeps beside the database, as with `log_verify`. The seed
  only ever supplies the database key.
- `--public-key` / `--public-key-file` pins the genesis key out of band.
  Without it the run anchors on the database's own key and the header's
  `verify.verdict` says `self-consistent; identity unverified`: the database
  agrees with itself, and nothing was checked about whose it is. `check`
  prints the same verdict when it matches. A pinned key that is not the
  database's fails the pass at the first check that needs it, and the run
  writes the alarm with that failure's kind. Which kind depends on what the
  database holds: a sealed event's signature gives `signature-mismatch`,
  and a policy-change row's, which is what a database with only receipts
  reaches first, has no kind of its own yet and gives `unclassified` (sweep
  A157). A swapped database and a mistyped key read the same from the
  receiving end, whatever the kind: compare the key first.
- `--high-water-mark` (or `SECURACV_HWM_PATH`) makes the verify pass fail
  closed against the signed external high-water-mark, as in `log_verify`.
- `--include-names` or `--omit-names` is required on every run; there is no
  default.
- The tool never overwrites a file: pick a new name per run.

Exit status: `0` written (or `check` matched); `1` the ledgers did not
verify and the alarm was written (or `check` found a difference); `2` a usage
or I/O error, with nothing written. A write that fails takes back what that
run had made: a file cut short, or a file whose header could not be written.
A run that is killed, or loses power, cannot do that. The header is written
last and holds the file's sha256, so what such a run leaves does not pass
`check`: there is no header, or it does not parse, or its digest is not the
file's. Delete what it left and run again.

## The decisions

| Question | Decision |
|---|---|
| Which rows | Every device-signed receipt row: break-glass, export, policy change, clock provenance. Never `sealed_events`, `tsa_anchors`, `ots_anchors`, conformance alarms or checkpoints (not device-signed, or not receipts, or holding a precise time). |
| Header | A sidecar `<file>.header.json` (format `securacv-fhir-audit-projection:v1`): the verdict of the verify pass, the ledger heads, the device-key lineage, the names mode, the time rule, the cursor the run started after and the file's sha256. The NDJSON holds only AuditEvents. |
| Selection | None. Every run projects every ledger contiguously, from genesis or from the row after the previous header's heads (`--after`). There is no window, name, case, reason or outcome filter (Invariant VII). |
| Names | A forced choice, `--include-names` or `--omit-names`, with no default; the header records which. Omitted mode numbers trustees per file (`trustee-1`, …) so two files cannot be linked through labels. |
| Never projected | `requester_key`, `token_id`, keys, envelope ids, purpose text, denial text, commitments, nonces, the row's insertion-time column (never even selected), genTime. |
| Denials | A closed `denial_code` by prefix: `approval-count-exceeded`, `request-window-expired`, `unrecognized-trustee`, `insufficient-approvals`, `other`. The reason string itself never reaches the file. |
| Newer rows | A key-set check turns any record with a field this build does not know into `unrecognized-record`, with its handles; an exhaustive match over the outcome enum has no wildcard arm. |
| Receipt for the projection | None. The projection exports no event record; forwarding it is the operator's disclosure, recorded procedurally in the CPS. |

## The mapping

Codes are DICOM's (DCM; meanings from pydicom 3.0.2's tables generated from
PS3.16, **unverified** against dicom.nema.org) and five `securacv-*` code
systems under the `.invalid` canonical base `https://securacv.invalid/fhir`,
a name nobody controls rather than a locator. Their definitions are FHIR
`CodeSystem` resources in [`spec/fhir/`](../../spec/fhir/).

| Receipt row | Receipt-kind code | type | DCM subtype | outcome |
|---|---|---|---|---|
| break-glass `Granted` | `break-glass-granted` | 110113 Security Alert | — | 0 |
| break-glass `Denied` | `break-glass-denied` | 110113 | — | 4 |
| `TokenRedeemed` | `break-glass-token-redeemed` | 110113 | 110127 Emergency Override Started | 0 |
| `Unsealed` | `break-glass-unsealed` | 110106 Export | 110132 Use of Restricted Function | 0 |
| `Vetoed` (custody epoch) | `break-glass-vetoed` | 110113 | — | 0 |
| export (self, api, paired, break-glass, unlabeled) | `export-self`, `export-api`, `export-paired`, `export-break-glass`, `export-unlabeled` | 110106 | — | 0 |
| policy bootstrap, policy change | `policy-bootstrap`, `policy-change` | 110113 | 110129 Security Configuration | 0 |
| clock provenance | `clock-provenance` | 110100 Application Activity | — | 0 |
| a record this build does not know | `unrecognized-record` | 110100 | — | absent |
| the verify pass failed | `source-verification-failed` | 110113 | — | 8 |

DCM 110144 and 110138 are not used: the first is outside the R4B sub-type
value set, and the second means an override stopped, which is not a veto.

## Time

Every time in a line is the start of the receipt's own signed bucket: 10
minutes as the kernel writes them, and never finer than the kernel's
5-minute minimum, because a record with a smaller bucket gets an
`unrecognized-record` line, which carries no time. `period.end` is the bucket
start plus its size minus one second, because FHIR's `Period.end` is
inclusive. The database's insertion-time
column is never read: a source test in `tests/audit_projection.rs` asserts
that the projection module and its binary name neither that column nor a
clock call. No anchor's genTime is projected; the clock-provenance offset is
a clamped difference. The verify pass the tool reuses reads the clock for its
own report (its timeline audit); nothing from that reading reaches the file
or the header.

An `unrecognized-record` line and the alarm carry no time at all: the first
has no bucket this build can trust, the second has no receipt. R4 makes
`recorded` mandatory; those two lines depart from it on purpose, and an
ingester will stamp them on arrival.

## Identity

Only names the signed receipts already carry (the requester, trustee ids, a
case reference), and only under `--include-names`. Never a key, a token id
or a recipient identity.

## The alarm

When the ledgers do not verify, the file still goes through the same pipe a
SIEM reads: exactly one tool-authored AuditEvent of kind
`source-verification-failed`, outcome 8, tagged `projection-alarm` (never
`derived-from-signed-receipt`), with the closed failure kind
(`securacv-verify-failure`; `unclassified` when the pass gave none, as when
the database cannot be read with the key given). Nothing is projected, the
exit status is 1, and the header's heads equal the `--after` cursor (all
null without one), so the next run starts from the same place. Alert on the
tag and on the exit status both.

## `check`

`audit_projection check --db … --in FILE.ndjson` checks the file's sha256
against its header, re-runs the verify pass, then re-derives every line byte
for byte from the database's receipts (refusing a broken `prev_hash`
sequence), and compares the header too. It reads the names mode, the cursor,
the heads and the key lineage from the header, and re-derives only that
interval: receipts the device appended after the file was written, and a
later key rotation, do not fail it, while a recorded head this database does
not hold is a mismatch. A file that is an alarm never matches: an alarm
projects nothing to check.

A match prints the verdict of its own verify pass, and that verdict is all
the match rests on. With `--public-key` it is `valid`: the receipts' Ed25519
signatures were checked against the key you pinned. Without it, it is
`self-consistent; identity unverified`: the file agrees with a database that
agrees with itself.

A mismatch says which of three things it is about:

- **The database.** When this run's verify pass fails, nothing re-derives,
  and the reason says so with the failure kind. That is a finding about the
  database, or about the key it was checked against, and not about the file.
- **The lines.** The reason names the first line that differs.
- **The header.** The reason names the members that differ. The `verify`
  block is told apart from the rest, because it records what the projecting
  run was given: run `check` with the `--public-key` and `--high-water-mark`
  choice that run had, or the block cannot re-derive even though every line
  does. The reason then gives both blocks.

Each line also carries the receipt's entry hash, an Ed25519 signature over
it, its signing domain and an index into the header's key lineage. A reader
without the database can check that signature against the key the header
names. The header is not signed and travels with the file, so on its own
that shows only that the two files agree with each other. It shows that the
device signed the entry hash when the key is compared with the device key
you pinned out of band, and only for a line under the lineage's first key:
the signed handoffs to later keys are in the database, not in the header.
Either way the signature covers the entry hash and nothing else on the line.
Only `check` against the database shows that the line's other fields match
the receipt.

## How it is tested

`tests/audit_projection.rs` builds a deterministic fixture database through
the kernel's own writers (every receipt kind, a denial for each code, names,
and one export receipt with a key this build does not know), pins its rows to
`spec/fixtures/audit_projection_v1/rows.json`, and compares the Rust output
with the goldens written by
[`spec/fixtures/gen_audit_projection_v1.py`](../../spec/fixtures/gen_audit_projection_v1.py),
an independent standard-library Python implementation that also re-checks the
rows' chains and Ed25519 signatures. The same file drives the binary
(`project`, `check`, the forced names choice, the alarm's exit status, what a
match prints with and without a pinned key) and holds the never-projected
fields out of every golden, and it pins each reason `check` can give. The
unit tests in `src/audit_projection.rs` cover the denial prefixes, the time
rule, the key-set check, trustee numbering and the alarm, and hold the Rust
to `corners.json`: records on each side of each edge of the time rule, which
the fixture database has no way to hold, with the answer both
implementations must give.

## What stays unverified

The R4 (4.0.1) primary text (R4 = R4B for AuditEvent is inferred), the id
length limit, `Meta.tag` in R4, the `_recorded` primitive-extension form,
`application/fhir+ndjson`, `.invalid` canonical URLs, our codes on extensible
bindings, whether SIEM ingesters keep tags, whether any FHIR validator
accepts the lines (none has been run), and every RFC 5424 framing rule CP4
documents. No SIEM product has ingested a file in this tree.
