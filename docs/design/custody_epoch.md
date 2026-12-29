# The custody epoch: cooling-off, veto, emergency profile (design, as built)

**Status:** built in `witnessd` and `break_glass` (PR M). This is roadmap item 4
of [`spec/quorum_unseal_v2.md`](../../spec/quorum_unseal_v2.md) §3.5, minus
the credential hardening of §3.7. The operator's contract is
[`spec/break_glass.md`](../../spec/break_glass.md), "Custody epoch". This
page records the decisions, the shapes, and what stays procedural.

A break-glass grant used to be redeemable in the bucket it was granted in.
Every trustee who might object had to be in the room, or already too late.
The custody epoch adds a fixed wait between "n trustees said yes" and "the
cleartext comes out". During that wait any **one** trustee can stop the
unseal with a signed veto. It takes n people to open and one to stop, and
the asymmetry is the point. An emergency profile with a higher threshold
skips the wait. Speed costs consensus, but it is never forbidden.

## 1. Opting in, and what does not change

The epoch is a policy term, set through the same quorum-gated policy
change as the roster:

```sh
break_glass policy propose ... --cooling-off 24h --emergency-threshold 3
```

| Field | Rule |
|---|---|
| `custody_epoch.version` | `1` |
| `custody_epoch.delay_s` | > 0, a whole number of 10-minute buckets, at most 30 days. `--cooling-off default` is 24 h; `off` removes the epoch |
| `custody_epoch.emergency_threshold` | optional; `n < threshold ≤ m` |

**Backward compatibility.** A policy without the field serializes without
the key. Its era commitment (`commitment()`) and its full commitment are
byte-identical to an older build's. A request with no schedule hashes
exactly as before. A receipt with no custody terms has no `custody_terms` key.
So every existing policy, request file, approval and receipt keeps
verifying and behaving exactly as it did. Nothing applies retroactively:
a grant made before an epoch was set is not delayed by it.

With an epoch present, the commitments append
`b"securacv-custody-epoch" ‖ le32(version) ‖ le64(delay_s) ‖ (0x01 ‖ e | 0x00)`.
Changing the delay is therefore a policy change, which needs n current
trustees, and every receipt names the terms it was granted under.

## 2. The schedule is fixed into what the trustees sign

Under an epoch, the request carries one `UnsealSchedule`, and the schedule
is part of the request hash that every approval signs:

| Profile | Request-hash suffix | Meaning |
|---|---|---|
| `delayed { not_before_s }` | `0x02 ‖ le64(not_before_s)` | redeemable only from `not_before_s` |
| `emergency { threshold }` | `0x03 ‖ u8(threshold)` | needs `threshold` approvals, no delay |

The suffix follows the context block (tag `0x01`). A trustee's tool shows
the not-before, or the emergency label, before signing. A relay that moves
the not-before breaks the hash, and the trustee's tool refuses the file. The
request file is `securacv-unlock-request:v3`, written only when a schedule
is present. v1 and v2 files refuse schedule fields.

`authorize` re-derives the schedule from the stored policy. It denies the
grant, and records the denial, when any of these is true:

- a request under an epoch has no schedule;
- a request has a schedule but the policy has no epoch;
- the not-before is not the one the policy implies;
- the emergency threshold is not the policy's;
- an emergency request has fewer approvals than its threshold
  (`insufficient approvals: x/y (emergency profile)`).

## 3. The bucket rule (Invariant III)

Every time here is a 10-minute bucket boundary:

```
not_before_s = request_bucket.start + request_bucket.size + delay_s
```

That is, the end of the bucket the request was opened in, plus the delay.
`delay_s` is a whole number of buckets, so `not_before_s` is always a
boundary. Authorization happens inside the request bucket, because approvals
do not outlive it. So between `delay_s` and `delay_s + 600` seconds really
elapse before the not-before. **Coarsening can lengthen the delay by up to
one bucket, and never shortens it.**

The unseal gate reads the kernel clock as a bucket,
`now = floor(clock / 600) · 600`, and admits a delayed grant only when

```
now.start_epoch_s >= not_before_s
```

Since `not_before_s` is a boundary, this is exact: the comparison holds from
the instant `not_before_s` onward and never one second before. A delayed
token is minted with `expires_bucket = [not_before_s, not_before_s + 600)`.
The single-bucket token check already in v1 (`assert_token_valid`) pins
redemption to that bucket. The window **moves** and does not widen: the
token is good for one bucket, as before, just later. Miss it and you
re-authorize. An emergency token keeps the authorization bucket.

The receipt walk applies the same rule to the record. A `TokenRedeemed` row
must be stamped in its grant's **redemption** bucket: the not-before bucket
for a delayed grant, the grant bucket otherwise. A device-key holder who
writes a redemption inside the cooling-off fails the walk.

## 4. The veto

Any one trustee on the grant's roster may veto, whether or not they signed.

1. **Trustee:** `break_glass veto --grant <hex> --trustee bob --signing-key
   bob.tkey --output bob.veto`. This reuses the TKG1 loader. The passphrase
   comes from the terminal or `--passphrase-fd`, never from argv or the
   environment. The tool signs Ed25519 under the domain
   `securacv:pwk:break-glass-veto:v1` over the grant's 32-byte entry hash.
   An approval over the same bytes is not a veto, and a veto is not an
   approval.
2. **Operator:** `break_glass record-veto --veto bob.veto`. The kernel finds
   the grant and resolves the roster of its policy era. The current policy
   is used when the commitments match; otherwise the authenticated policy
   history is used. The kernel then verifies the signature against that
   trustee's **pinned** key and appends a device-signed `Vetoed` row. It
   refuses, recording nothing, any of these: a non-trustee, a bad
   signature, an unknown grant, a non-`Granted` row, and a second veto.
3. **Gate:** `Kernel::break_glass_receipt_outcome` (every token-honoring
   path) refuses a vetoed grant for good. Frame sealing goes through the
   same gate.

**A veto after redemption is recorded and changes nothing.** The row's
`after_redemption` flag says so, and so does the CLI. The cleartext was
already released; the record shows the objection came too late. The veto is
meant for the cooling-off window.

### Frozen shapes

- **Veto file** (trustee to operator), `VETO_FILE_FORMAT =
  "securacv-break-glass-veto:v1"`, carries `{format, grant_entry_hash (hex),
  trustee, signature (hex)}`.
- **Veto row** (`BreakGlassOutcome::Vetoed`) carries `{receipt_entry_hash,
  trustee, signature, after_redemption}`. The row restates the grant's
  envelope, ruleset hash, request hash and policy commitment. Its
  `time_bucket` is the bucket the veto was recorded in. Its `trustees_used`
  and approvals are empty, so a veto never reads as consent.
- **Custody terms** on a `Granted` or `Denied` receipt whose request carried
  a schedule: `custody_terms: {version: 1, schedule: {profile: "delayed",
  not_before_s} | {profile: "emergency", threshold}, notify_trustees: [...]}`.

The receipt field is `custody_terms`, not `custody`: threshold custody
(`threshold_custody.md` §9) plans a `custody` field on the redemption row
for the share-release session, and the two must not share a name.

Golden bytes in `src/custody_epoch_tests.rs` pin the request hashes, the
policy and terms JSON, the veto file, and a veto row's digest.

## 5. The emergency profile

An emergency request needs the policy's `emergency_threshold` (strictly
greater than n) valid approvals and skips the delay. It is still a
`Granted` outcome, but labeled distinctly everywhere it is shown: "GRANTED
UNDER THE EMERGENCY PROFILE" in the human receipt, `GRANTED-EMERGENCY` in
`break_glass receipts`, and the `emergency` profile in the record. The
policy-aware audit refuses an "emergency" grant whose valid approvals fall
short of the threshold its era's policy names. Delayed grants show as
`GRANTED-DELAYED`.

## 6. Notification: a recorded duty, not a delivery

`notify_trustees` lists **every** trustee on the roster, signers and
non-signers, and the granted receipt prints them ("Trustees to notify … the
device sends nothing"). `break_glass pending` lists grants in their
cooling-off or redemption window: each one's not-before, the notify list,
and whether it is vetoed. The device has no network path to a trustee
(Invariant IV), so it never claims delivery. Telling the m trustees over
their precommitted channels is the operator's documented duty
([`CEREMONY_RUNBOOK.md`](../security/CEREMONY_RUNBOOK.md) C3).

## 7. Prompt anchoring: procedural

`authorize` prints the exact command that fixes the pending grant in time
externally:

```sh
log_anchor --db <db> request --policy <anchor-policy.json> --subject break_glass_receipt_head
```

`authorize` makes no network call. Anchoring the head is a separate,
operator-run step with the existing two-TSA anchoring. Nothing checks that
it happened before the not-before. A missing anchor shows up in the audit
as an anchor gap, never as a refusal.

## 8. What the walks check

| Rule | Checked by | Failure kind |
|---|---|---|
| V1 a veto names an earlier `Granted` row | every walk: Rust receipts, envelope, JS twin | `token_redemption` |
| V2 one veto per grant | every walk | `token_redemption` |
| V3 the veto restates its grant (envelope, ruleset, request hash, policy commitment) | every walk | `token_redemption` |
| V4 no approvals, no `trustees_used` | every walk | `token_redemption` |
| V5 `after_redemption` matches the chain | every walk | `token_redemption` |
| V6 no redemption after a veto of its grant | every walk | `token_redemption` |
| redemption stamped in the grant's redemption bucket | every walk | `token_redemption` |
| V7 the veto signature verifies against the era's pinned trustee key | policy-aware audit (`verify_receipt_quorum`) | `policy_violation` |
| custody terms match the era's epoch (not-before, threshold, notify list), and emergency met its threshold | policy-aware audit; also the kernel's own receipt lookup | `policy_violation` |

The envelope walk and the JS viewer carry no trustee policy. Like the
quorum itself, V7 and the custody-terms checks are out of their reach. They
check the structure (V1 to V6), and the policy-aware `log_verify` /
`break_glass receipts` checks the rest. `log_verify` and `envelope_verify`
add a `vetoed` count, which is absent while zero, so existing reports are
byte-identical.

## 9. Upgrade order, and other limits stated once

- **Upgrade every reader first.** An older build ignores the unknown
  `custody_epoch`, `schedule` and `custody_terms` fields. Its commitment and
  request-hash re-derivation then fails, so it reports a failure, or boots
  into safe mode on the policy. It does not report a silent pass. This is
  the same rule as for the `Unsealed` and `TokenRedeemed` rows.
- **The console is CLI-only for this.** The in-browser break-glass console
  authorizes and unseals in one sitting, which a cooling-off cannot
  survive. It answers `409 custody_epoch_cli_only` under an epoch policy.
- **A policy change during the cooling-off spends nothing but voids the
  token.** The gate refuses a grant whose policy commitment is not the
  active policy's (the existing fail-closed rule). Changing the roster or
  the epoch while a grant cools off means re-authorizing under the new
  policy.
- **A delayed sealing token is delayed too.** witnessd's frame-sealing path
  honors tokens through the same gate. Under an epoch, use the emergency
  profile when sealing cannot wait.
- **The device key is trusted for the clock.** The gate reads the kernel's
  clock. A host with a moved clock redeems early, and the walk catches the
  stamped bucket only if the device's clock was honest when it wrote the
  row. Anchoring the grant (section 7) is the external check.
- **A veto must reach the operator.** A trustee's veto file does nothing
  until `record-veto` runs. The share-release protocol of
  [`threshold_custody.md`](threshold_custody.md) §9, where each holder
  checks their own veto folder, is what makes a veto bind without the
  operator. It is not built.
- **Dead-man and auto-unseal stay rejected** (§7 of the v2 spec). Nothing
  here unseals without n current approvals.
