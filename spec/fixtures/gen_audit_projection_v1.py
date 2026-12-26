#!/usr/bin/env python3
"""Write the goldens of the SIEM projection (spec/audit_projection_v1.md;
operator guide docs/compliance/SIEM_PROJECTION.md) from the committed fixture
rows, spec/fixtures/audit_projection_v1/rows.json.

Python 3 standard library only, and an implementation of its own: the
key-set check, the closed denial codes, the receipt-kind mapping, the time
rule, the names modes, the cursor, the alarm, the header and the canonical
JSON are written here from the spec, not ported from src/audit_projection.rs.
Before projecting, it re-checks every ledger's chain (sha256 over prev_hash
and the literal payload) and verifies every row's Ed25519 signature over the
domain-separated entry hash (RFC 8032 section 5.1.7, written out below)
against the fixture's key lineage; the lineage index on each line is the key
that verified. tests/audit_projection.rs builds the fixture database through
the kernel's own writers, pins its rows to rows.json, and compares the Rust
projection with the files this writes, byte for byte. A disagreement is a
stop-ship, never a golden edit.

    python3 -I spec/fixtures/gen_audit_projection_v1.py           # write
    python3 -I spec/fixtures/gen_audit_projection_v1.py --check   # compare

--check regenerates in memory, compares bytes, names the first differing
file and exits 1 on any difference. Exit 2 when the rows themselves fail the
chain, signature or code-system checks, or when this model answers a corner
record other than the table says.

It also writes corners.json: records at the edge of the time rule, each a
fixture row's own payload with one bucket rewritten, and whether a line for
it carries a time. The answers are written by hand in corner_cases, from the
spec. This model is held to them here, and the Rust projection is held to
the same file by a unit test in src/audit_projection.rs, so the two cannot
drift apart on a record the fixture database has no way to hold.
"""

import argparse
import datetime
import hashlib
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
DIR = os.path.join(HERE, "audit_projection_v1")
FHIR_DIR = os.path.join(os.path.dirname(HERE), "fhir")

FORMAT = "securacv-fhir-audit-projection:v1"
BASE = "https://securacv.invalid/fhir"
DCM = "http://dicom.nema.org/resources/ontology/DCM"
TIME_RULE = "bucket-start"

# Projection order, table name, id prefix, signing domain.
LEDGERS = [
    ("break_glass_receipts", "bg", "securacv:pwk:break-glass-receipt:v2"),
    ("export_receipts", "ex", "securacv:pwk:export-receipt:v2"),
    ("policy_change_history", "pc", "securacv:pwk:policy-change-record:v1"),
    ("clock_provenance", "cp", "securacv:pwk:clock-provenance:v1"),
]

SECURITY_ALERT = ("110113", "Security Alert")
EXPORT = ("110106", "Export")
APPLICATION_ACTIVITY = ("110100", "Application Activity")
OVERRIDE_STARTED = ("110127", "Emergency Override Started")
RESTRICTED_FUNCTION = ("110132", "Use of Restricted Function")
SECURITY_CONFIGURATION = ("110129", "Security Configuration")

CLOCK_SCHEMA = "securacv/clock_provenance/v1"

# ---------------------------------------------------------------------------
# Ed25519 verification (RFC 8032 section 5.1.7), for the lineage index.
# ---------------------------------------------------------------------------

P = 2**255 - 19
L = 2**252 + 27742317777372353535851937790883648493
D = (-121665 * pow(121666, P - 2, P)) % P
SQRT_M1 = pow(2, (P - 1) // 4, P)


def _add(a, b):
    x1, y1, z1, t1 = a
    x2, y2, z2, t2 = b
    aa = (y1 - x1) * (y2 - x2) % P
    bb = (y1 + x1) * (y2 + x2) % P
    cc = 2 * t1 * t2 * D % P
    dd = 2 * z1 * z2 % P
    e, f, g, h = bb - aa, dd - cc, dd + cc, bb + aa
    return (e * f % P, g * h % P, f * g % P, e * h % P)


def _mul(s, pt):
    q = (0, 1, 1, 0)
    while s > 0:
        if s & 1:
            q = _add(q, pt)
        pt = _add(pt, pt)
        s >>= 1
    return q


def _equal(a, b):
    x1, y1, z1, _ = a
    x2, y2, z2, _ = b
    return (x1 * z2 - x2 * z1) % P == 0 and (y1 * z2 - y2 * z1) % P == 0


def _decode_point(s):
    if len(s) != 32:
        return None
    y = int.from_bytes(s, "little")
    sign = y >> 255
    y &= (1 << 255) - 1
    if y >= P:
        return None
    x2 = (y * y - 1) * pow(D * y * y + 1, P - 2, P) % P
    if x2 == 0:
        if sign:
            return None
        return (0, y, 1, 0)
    x = pow(x2, (P + 3) // 8, P)
    if (x * x - x2) % P != 0:
        x = x * SQRT_M1 % P
    if (x * x - x2) % P != 0:
        return None
    if (x & 1) != sign:
        x = P - x
    return (x, y, 1, x * y % P)


_GY = 4 * pow(5, P - 2, P) % P
BASEPOINT = _decode_point(_GY.to_bytes(32, "little"))


def ed25519_verify(public, message, signature):
    if len(signature) != 64:
        return False
    a = _decode_point(public)
    r = _decode_point(signature[:32])
    s = int.from_bytes(signature[32:], "little")
    if a is None or r is None or s >= L:
        return False
    k = int.from_bytes(hashlib.sha512(signature[:32] + public + message).digest(), "little") % L
    return _equal(_mul(s, BASEPOINT), _add(r, _mul(k, a)))


def domain_separated(domain, entry_hash):
    d = domain.encode()
    return hashlib.sha256(len(d).to_bytes(4, "little") + d + entry_hash).digest()


# ---------------------------------------------------------------------------
# Canonical JSON: keys by UTF-16 code units, no whitespace, RFC 8785 string
# escapes, integers only.
# ---------------------------------------------------------------------------


def _string(s):
    out = ['"']
    for ch in s:
        o = ord(ch)
        if ch == '"':
            out.append('\\"')
        elif ch == "\\":
            out.append("\\\\")
        elif ch == "\b":
            out.append("\\b")
        elif ch == "\f":
            out.append("\\f")
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif ch == "\t":
            out.append("\\t")
        elif o < 0x20:
            out.append("\\u%04x" % o)
        else:
            out.append(ch)
    out.append('"')
    return "".join(out)


def canonical(v):
    if v is None:
        return "null"
    if v is True:
        return "true"
    if v is False:
        return "false"
    if isinstance(v, int):
        return str(v)
    if isinstance(v, str):
        return _string(v)
    if isinstance(v, list):
        return "[" + ",".join(canonical(x) for x in v) + "]"
    if isinstance(v, dict):
        keys = sorted(v, key=lambda k: k.encode("utf-16-be"))
        return "{" + ",".join(_string(k) + ":" + canonical(v[k]) for k in keys) + "}"
    raise TypeError("canonical JSON holds no %r" % type(v))


# ---------------------------------------------------------------------------
# The key-set check and the typed read.
# ---------------------------------------------------------------------------

BUCKET = {"start_epoch_s", "size_s"}
OPERATOR = {"requester_name", "reason_code", "case_ref", "requester_key"}
BREAK_GLASS = {"vault_envelope_id", "request_hash", "ruleset_hash", "time_bucket", "trustees_used",
               "approvals_commitment", "policy_commitment", "outcome", "purpose", "context",
               "request_bucket"}
VARIANTS = {"Denied": {"reason"}, "TokenRedeemed": {"nonce", "receipt_entry_hash"},
            "Unsealed": {"redemption_entry_hash", "plaintext_commitment", "recipient_commitment"}}
EXPORT_KEYS = {"time_bucket", "ruleset_hash", "batch_size", "artifact_hash", "auth_mode", "window",
               "token_id", "context", "authorizing_receipt"}
WINDOW = {"start_epoch_s", "end_epoch_s"}
EXPORT_CONTEXT = {"operator", "recipient_commitment"}
POLICY_RECORD = {"prev_policy", "new_policy", "change_hash", "time_bucket", "bootstrap",
                 "approvals_commitment"}
QUORUM = {"n", "m", "trustees", "vault"}
TRUSTEE = {"id", "public_key"}
VAULT = {"crypto_mode"}
CLOCK = {"schema", "time_bucket", "anchor_id", "token_sha256", "observed_offset_s", "poll_gap_s",
         "kernel_version"}
AUTH_MODES = {"self_export": "export-self", "api": "export-api", "paired": "export-paired",
              "break_glass": "export-break-glass"}


class Unrecognized(Exception):
    pass


def keys_within(v, known):
    if isinstance(v, dict) and not set(v) <= known:
        raise Unrecognized()


def need(cond):
    if not cond:
        raise Unrecognized()


def is_int(v):
    return isinstance(v, int) and not isinstance(v, bool)


# The kernel's minimum bucket (MIN_BUCKET_SIZE_S in src/lib.rs, 5 minutes),
# and the last second an RFC 3339 instant can name (9999-12-31T23:59:59Z).
MIN_BUCKET_SIZE_S = 300
LAST_INSTANT_S = 253402300799


def bucket_of(v, timed=True):
    """A bucket's (start, size): a u64 and a u32, as the kernel's type reads
    them. `timed` is the bucket a line's time comes from. It is held to the
    kernel's minimum, so that no line carries a time finer than the kernel
    would sign, and it has to end by the last instant with a four-digit
    year. A bucket that is only read (the break-glass request bucket) is
    held to neither."""
    need(isinstance(v, dict) and set(v) == BUCKET)
    need(is_int(v["start_epoch_s"]) and 0 <= v["start_epoch_s"] < 2**64)
    need(is_int(v["size_s"]) and 0 <= v["size_s"] < 2**32)
    if timed:
        need(v["size_s"] >= MIN_BUCKET_SIZE_S)
        need(v["start_epoch_s"] + v["size_s"] - 1 <= LAST_INSTANT_S)
    return v["start_epoch_s"], v["size_s"]


def hash_of(v):
    need(isinstance(v, list) and len(v) == 32 and all(is_int(b) and 0 <= b < 256 for b in v))
    return bytes(v).hex()


def operator_of(v):
    if v is None:
        return None
    keys_within(v, OPERATOR)
    need(isinstance(v, dict) and isinstance(v.get("requester_name"), str))
    need(v.get("case_ref") is None or isinstance(v.get("case_ref"), str))
    return v


def quorum_of(v):
    keys_within(v, QUORUM)
    need(isinstance(v, dict) and is_int(v.get("n")) and is_int(v.get("m")))
    need(isinstance(v.get("trustees"), list))
    for t in v["trustees"]:
        keys_within(t, TRUSTEE)
    keys_within(v.get("vault"), VAULT)
    return "%d-of-%d" % (v["n"], v["m"])


def denial_code(reason):
    if reason.startswith("approval count "):
        return "approval-count-exceeded"
    if reason.startswith("request time window expired"):
        return "request-window-expired"
    if reason.startswith("unrecognized trustee approvals"):
        return "unrecognized-trustee"
    if reason.startswith("insufficient approvals"):
        return "insufficient-approvals"
    return "other"


def read_record(table, payload):
    """(kind, type, dcm subtype, outcome, bucket, denial, operator, trustees,
    extra details, linked) for a record this build knows; Unrecognized
    otherwise."""
    try:
        v = json.loads(payload)
    except ValueError:
        raise Unrecognized()
    need(isinstance(v, dict))
    if table == "break_glass_receipts":
        keys_within(v, BREAK_GLASS)
        bucket = bucket_of(v.get("time_bucket"))
        if v.get("request_bucket") is not None:
            bucket_of(v["request_bucket"], timed=False)
        ctx = operator_of(v.get("context"))
        need(isinstance(v.get("trustees_used"), list) and all(isinstance(t, str) for t in v["trustees_used"]))
        out = v.get("outcome")
        denial, linked = None, None
        if out == "Granted":
            kind, typ, sub, outcome = "break-glass-granted", SECURITY_ALERT, None, "0"
        else:
            need(isinstance(out, dict) and len(out) == 1)
            (variant, body), = out.items()
            need(variant in VARIANTS)
            keys_within(body, VARIANTS[variant])
            need(isinstance(body, dict))
            if variant == "Denied":
                need(isinstance(body.get("reason"), str))
                kind, typ, sub, outcome = "break-glass-denied", SECURITY_ALERT, None, "4"
                denial = denial_code(body["reason"])
            elif variant == "TokenRedeemed":
                hash_of(body.get("nonce"))
                kind, typ, sub, outcome = "break-glass-token-redeemed", SECURITY_ALERT, OVERRIDE_STARTED, "0"
                linked = ("redeemed grant", hash_of(body.get("receipt_entry_hash")))
            else:
                hash_of(body.get("plaintext_commitment"))
                kind, typ, sub, outcome = "break-glass-unsealed", EXPORT, RESTRICTED_FUNCTION, "0"
                linked = ("redemption", hash_of(body.get("redemption_entry_hash")))
        return kind, typ, sub, outcome, bucket, denial, ctx, list(v["trustees_used"]), [], linked
    if table == "export_receipts":
        keys_within(v, EXPORT_KEYS)
        bucket = bucket_of(v.get("time_bucket"))
        keys_within(v.get("window"), WINDOW)
        ctx = v.get("context")
        keys_within(ctx, EXPORT_CONTEXT)
        operator = operator_of(ctx.get("operator")) if isinstance(ctx, dict) else None
        mode = v.get("auth_mode")
        need(mode is None or mode in AUTH_MODES)
        kind = "export-unlabeled" if mode is None else AUTH_MODES[mode]
        need(is_int(v.get("batch_size")) and v["batch_size"] >= 0)
        linked = None
        if v.get("authorizing_receipt") is not None:
            linked = ("authorizing grant", hash_of(v["authorizing_receipt"]))
        details = [("batch-size", str(v["batch_size"]))]
        return kind, EXPORT, None, "0", bucket, None, operator, [], details, linked
    if table == "policy_change_history":
        keys_within(v, POLICY_RECORD)
        bucket = bucket_of(v.get("time_bucket"))
        need(isinstance(v.get("bootstrap"), bool))
        details = [("quorum", quorum_of(v.get("new_policy")))]
        if v.get("prev_policy") is not None:
            details.append(("prior-quorum", quorum_of(v["prev_policy"])))
        kind = "policy-bootstrap" if v["bootstrap"] else "policy-change"
        return kind, SECURITY_ALERT, SECURITY_CONFIGURATION, "0", bucket, None, None, [], details, None
    if table == "clock_provenance":
        keys_within(v, CLOCK)
        need(v.get("schema") == CLOCK_SCHEMA)
        bucket = bucket_of(v.get("time_bucket"))
        details = []
        if v.get("observed_offset_s") is not None:
            need(is_int(v["observed_offset_s"]))
            details.append(("observed-offset-s", str(v["observed_offset_s"])))
        if v.get("poll_gap_s") is not None:
            need(is_int(v["poll_gap_s"]))
            details.append(("poll-gap-s", str(v["poll_gap_s"])))
        return "clock-provenance", APPLICATION_ACTIVITY, None, "0", bucket, None, None, [], details, None
    raise AssertionError(table)


# ---------------------------------------------------------------------------
# Lines and header.
# ---------------------------------------------------------------------------


def instant(epoch_s):
    t = datetime.datetime.fromtimestamp(epoch_s, tz=datetime.timezone.utc)
    return t.strftime("%Y-%m-%dT%H:%M:%SZ")


def code(system_id, value):
    return {"system": BASE + "/CodeSystem/" + system_id, "code": value}


def dcm(pair):
    return {"system": DCM, "code": pair[0], "display": pair[1]}


def detail(kind, value):
    return {"type": kind, "valueString": value}


def agent(role, requestor, who=None):
    a = {"type": {"coding": [code("securacv-agent-role", role)]}, "requestor": requestor}
    if who is not None:
        a["who"] = {"display": who}
    return a


def what(entry_hash_hex):
    return {"identifier": {"system": BASE + "/NamingSystem/receipt-entry-hash", "value": entry_hash_hex}}


class Names:
    def __init__(self, mode):
        self.mode = mode
        self.numbers = {}

    def trustee(self, ident):
        if self.mode == "include":
            return ident
        if ident not in self.numbers:
            self.numbers[ident] = len(self.numbers) + 1
        return "trustee-%d" % self.numbers[ident]


def project_line(table, short, domain, seq, row, lineage_index, names):
    handles = [
        detail("ledger", table),
        detail("seq", str(seq)),
        detail("signing-domain", domain),
        detail("ed25519-signature", row["signature"]),
        detail("lineage-index", str(lineage_index)),
    ]
    event = {
        "resourceType": "AuditEvent",
        "id": "%s-%d" % (short, seq),
        "meta": {"tag": [code("securacv-projection-tag", "derived-from-signed-receipt")]},
        "source": {"observer": {"display": "SecuraCV device"}},
    }
    try:
        kind, typ, sub, outcome, bucket, denial, operator, trustees, extra, linked = read_record(
            table, row["payload_json"])
    except Unrecognized:
        event["type"] = dcm(APPLICATION_ACTIVITY)
        event["subtype"] = [code("securacv-receipt-kind", "unrecognized-record")]
        event["agent"] = [agent("device", False)]
        event["entity"] = [{"what": what(row["entry_hash"]),
                            "type": code("securacv-receipt-kind", "unrecognized-record"),
                            "detail": handles}]
        return event
    start, size = bucket
    event["type"] = dcm(typ)
    event["subtype"] = ([dcm(sub)] if sub else []) + [code("securacv-receipt-kind", kind)]
    event["recorded"] = instant(start)
    event["_recorded"] = {"extension": [{"url": BASE + "/StructureDefinition/time-rule",
                                         "valueCode": TIME_RULE}]}
    event["period"] = {"start": instant(start), "end": instant(start + size - 1)}
    event["outcome"] = outcome
    if denial:
        event["extension"] = [{"url": BASE + "/StructureDefinition/denial-code",
                               "valueCoding": code("securacv-denial-code", denial)}]
    agents = [agent("device", False)]
    details = handles + [detail(k, x) for k, x in extra]
    # The case reference follows the batch size on an export line and stands
    # alone on a break-glass line: both read it after the record's own details.
    if operator is not None:
        agents.append(agent("requester", True, operator["requester_name"] if names.mode == "include" else None))
        if names.mode == "include" and operator.get("case_ref") is not None:
            details.append(detail("case-ref", operator["case_ref"]))
    for t in trustees:
        agents.append(agent("trustee", False, names.trustee(t)))
    event["agent"] = agents
    entities = [{"what": what(row["entry_hash"]), "type": code("securacv-receipt-kind", kind),
                 "detail": details}]
    if linked:
        entities.append({"what": what(linked[1]), "description": linked[0]})
    event["entity"] = entities
    return event


def heads_obj(heads):
    return {table: heads.get(table) for table, _, _ in LEDGERS}


def header(names, verify, after, heads, lineage, ndjson, lines):
    h = {
        "format": FORMAT,
        "authority": "none: a projection of the device-signed receipt ledgers, which are the record",
        "fhir": "R4-shaped AuditEvent; not a validated FHIR profile",
        "names": names,
        "time_rule": TIME_RULE,
        "verify": verify,
        "after": None if after is None else heads_obj(after),
        "heads": heads_obj(heads),
        "lineage": [{"index": i, "epoch": k["epoch"], "public_key": k["public_key"]}
                    for i, k in enumerate(lineage)],
        "lines": lines,
        "ndjson_sha256": hashlib.sha256(ndjson).hexdigest(),
    }
    return (canonical(h) + "\n").encode()


def lineage_index(lineage, domain, row):
    msg = domain_separated(domain, bytes.fromhex(row["entry_hash"]))
    sig = bytes.fromhex(row["signature"])
    for i, k in enumerate(lineage):
        if ed25519_verify(bytes.fromhex(k["public_key"]), msg, sig):
            return i
    return None


def check_rows(rows):
    """Chain and signature checks over the fixture rows; a list of failures."""
    failures = []
    for table, _, domain in LEDGERS:
        prev = bytes(32)
        for i, row in enumerate(rows["ledgers"][table], 1):
            if bytes.fromhex(row["prev_hash"]) != prev:
                failures.append("%s #%d: prev_hash does not link" % (table, i))
            entry = hashlib.sha256(prev + row["payload_json"].encode()).digest()
            if entry.hex() != row["entry_hash"]:
                failures.append("%s #%d: entry_hash is not sha256(prev || payload)" % (table, i))
            if lineage_index(rows["lineage"], domain, row) is None:
                failures.append("%s #%d: no lineage key verifies the signature" % (table, i))
            prev = bytes.fromhex(row["entry_hash"])
    return failures


def project(rows, names_mode, after=None):
    names = Names(names_mode)
    out = []
    heads = {}
    for table, short, domain in LEDGERS:
        ledger = rows["ledgers"][table]
        start = 0
        head = (after or {}).get(table)
        if head is not None:
            assert ledger[head["seq"] - 1]["entry_hash"] == head["entry_hash"], (table, head)
            start = head["seq"]
        for seq in range(start + 1, len(ledger) + 1):
            row = ledger[seq - 1]
            index = lineage_index(rows["lineage"], domain, row)
            out.append(canonical(project_line(table, short, domain, seq, row, index, names)) + "\n")
        heads[table] = {"seq": len(ledger), "entry_hash": ledger[-1]["entry_hash"]} if ledger else None
    ndjson = "".join(out).encode()
    return ndjson, header(names_mode, rows["verify"], after, heads, rows["lineage"], ndjson, len(out))


def alarm(verify, names_mode, after=None):
    event = {
        "resourceType": "AuditEvent",
        "id": "source-verification-failed",
        "meta": {"tag": [code("securacv-projection-tag", "projection-alarm")]},
        "type": dcm(SECURITY_ALERT),
        "subtype": [code("securacv-receipt-kind", "source-verification-failed")],
        "outcome": "8",
        "extension": [{"url": BASE + "/StructureDefinition/verify-failure",
                       "valueCoding": code("securacv-verify-failure", verify["failure_kind"] or "unclassified")}],
        "agent": [agent("projection-tool", False)],
        "source": {"observer": {"display": "audit_projection"}},
    }
    ndjson = (canonical(event) + "\n").encode()
    heads = dict(after) if after else {}
    return ndjson, header(names_mode, verify, after, heads, [], ndjson, 1)


def code_systems():
    defined = {}
    for name in sorted(os.listdir(FHIR_DIR)):
        if name.startswith("CodeSystem-securacv-") and name.endswith(".json"):
            with open(os.path.join(FHIR_DIR, name), encoding="utf-8") as fh:
                cs = json.load(fh)
            defined[cs["url"]] = {c["code"] for c in cs["concept"]}
    return defined


def check_codes(files, defined):
    failures = []

    def walk(v, where):
        if isinstance(v, dict):
            system, value = v.get("system"), v.get("code")
            if isinstance(system, str) and isinstance(value, str):
                if system in defined and value not in defined[system]:
                    failures.append("%s: %s is not defined in %s" % (where, value, system))
                elif system not in defined and system != DCM:
                    failures.append("%s: no code system file for %s" % (where, system))
            for x in v.values():
                walk(x, where)
        elif isinstance(v, list):
            for x in v:
                walk(x, where)

    for name, data in files.items():
        if name.endswith(".ndjson"):
            for line in data.decode().splitlines():
                walk(json.loads(line), name)
    if len(defined) != 5:
        failures.append("expected five securacv-* code systems, found %d" % len(defined))
    return failures


# ---------------------------------------------------------------------------
# The corner records: one table, answered alike by both implementations.
# ---------------------------------------------------------------------------

def bucket_literal(member, start, size, extra=""):
    return '"%s":{"start_epoch_s":%s,"size_s":%s%s}' % (member, start, size, extra)


def corner_cases(rows):
    """(name, table, payload, recognized) for records at the edge of the time
    rule (spec section 5). Each payload is a fixture row's own with one
    bucket rewritten in place, so it is whole in every other respect.
    `recognized` is whether the record's line carries a time, and is written
    here by hand from the spec: neither implementation computes it."""
    def first(table):
        return rows["ledgers"][table][0]["payload_json"]

    def rewrite(payload, member, start="same", size=600, extra=""):
        v = json.loads(payload)[member]
        old = bucket_literal(member, v["start_epoch_s"], v["size_s"])
        if payload.count(old) != 1:
            raise AssertionError("%s is not written once in the row" % old)
        if start == "same":
            start = v["start_epoch_s"]
        return payload.replace(old, bucket_literal(member, start, size, extra))

    export, grant = "export_receipts", "break_glass_receipts"
    policy, clock = "policy_change_history", "clock_provenance"
    return [
        # The bucket a line's time comes from.
        ("export: as the kernel wrote it", export, first(export), True),
        ("export: the kernel's minimum bucket", export,
         rewrite(first(export), "time_bucket", size=MIN_BUCKET_SIZE_S), True),
        ("export: one second under the minimum", export,
         rewrite(first(export), "time_bucket", size=MIN_BUCKET_SIZE_S - 1), False),
        ("export: a one-minute bucket", export, rewrite(first(export), "time_bucket", size=60), False),
        ("export: a one-second bucket", export, rewrite(first(export), "time_bucket", size=1), False),
        ("export: a bucket of no extent", export, rewrite(first(export), "time_bucket", size=0), False),
        ("export: a bucket that ends on the last instant", export,
         rewrite(first(export), "time_bucket", start=LAST_INSTANT_S - 599), True),
        ("export: a bucket that ends one second after it", export,
         rewrite(first(export), "time_bucket", start=LAST_INSTANT_S - 598), False),
        ("export: a start past what a u64 holds", export,
         rewrite(first(export), "time_bucket", start=2**64), False),
        ("export: a size past what a u32 holds", export,
         rewrite(first(export), "time_bucket", size=2**32), False),
        ("export: a start before the epoch", export, rewrite(first(export), "time_bucket", start=-1), False),
        ("export: a size that is not a whole number", export,
         rewrite(first(export), "time_bucket", size="600.5"), False),
        ("export: a bucket with a third member", export,
         rewrite(first(export), "time_bucket", extra=',"precise_s":1'), False),
        ("break-glass: as the kernel wrote it", grant, first(grant), True),
        ("break-glass: a one-second bucket", grant, rewrite(first(grant), "time_bucket", size=1), False),
        ("policy change: as the kernel wrote it", policy, first(policy), True),
        ("policy change: a one-second bucket", policy, rewrite(first(policy), "time_bucket", size=1), False),
        ("clock provenance: as the kernel wrote it", clock, first(clock), True),
        ("clock provenance: a one-second bucket", clock, rewrite(first(clock), "time_bucket", size=1), False),
        # The break-glass request bucket: read, never written to a line, so
        # its extent decides nothing. Its shape still does.
        ("break-glass: a request bucket of no extent", grant,
         rewrite(first(grant), "request_bucket", size=0), True),
        ("break-glass: a one-second request bucket", grant,
         rewrite(first(grant), "request_bucket", size=1), True),
        ("break-glass: a request bucket with a third member", grant,
         rewrite(first(grant), "request_bucket", extra=',"precise_s":1'), False),
    ]


def corners_file(cases):
    table = {
        "comment": "Written by gen_audit_projection_v1.py from rows.json: records at the edge of the "
                   "time rule (spec/audit_projection_v1.md section 5), each a fixture row's payload with "
                   "one bucket rewritten. `recognized` is whether the record's line carries a time. Read "
                   "by the generator and by a unit test in src/audit_projection.rs; both must agree with "
                   "every answer. Unsigned on purpose: the rule is applied to a payload before a line is "
                   "written.",
        "cases": [{"name": name, "table": table, "payload": payload, "recognized": recognized}
                  for name, table, payload, recognized in cases],
    }
    return (json.dumps(table, indent=1, ensure_ascii=False) + "\n").encode()


def check_corners(cases):
    failures = []
    for name, table, payload, recognized in cases:
        try:
            read_record(table, payload)
            answer = True
        except Unrecognized:
            answer = False
        if answer != recognized:
            failures.append("corner %r: this model says recognized=%s, the table says %s"
                            % (name, answer, recognized))
    return failures


def render():
    with open(os.path.join(DIR, "rows.json"), encoding="utf-8") as fh:
        rows = json.load(fh)
    failures = check_rows(rows)
    files = {}
    for mode in ("include", "omit"):
        files[mode + ".ndjson"], files[mode + ".ndjson.header.json"] = project(rows, mode)
    files["after.ndjson"], files["after.ndjson.header.json"] = project(
        rows, "include", rows["cases"]["after"])
    files["alarm.ndjson"], files["alarm.ndjson.header.json"] = alarm(
        rows["cases"]["alarm"]["verify"], "include")
    failures += check_codes(files, code_systems())
    cases = corner_cases(rows)
    failures += check_corners(cases)
    files["corners.json"] = corners_file(cases)
    return files, failures


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="compare with the committed files; write nothing")
    args = parser.parse_args()
    files, failures = render()
    if failures:
        for f in failures:
            print("fixture check FAILED: %s" % f, file=sys.stderr)
        return 2
    if args.check:
        for name in sorted(files):
            try:
                with open(os.path.join(DIR, name), "rb") as fh:
                    current = fh.read()
            except OSError:
                print("%s is missing; run without --check" % name, file=sys.stderr)
                return 1
            if current != files[name]:
                print("audit_projection_v1/%s differs from what the generator writes" % name, file=sys.stderr)
                return 1
        print("audit_projection_v1 goldens are current (%d files)" % len(files))
        return 0
    for name in sorted(files):
        with open(os.path.join(DIR, name), "wb") as fh:
            fh.write(files[name])
    print("wrote %d files in audit_projection_v1/" % len(files))
    return 0


if __name__ == "__main__":
    sys.exit(main())
