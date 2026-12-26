#!/usr/bin/env python3
"""Write the input of the C2PA witness-manifest profile v1 fixture, and
re-check the committed manifest on its own (spec/c2pa_witness_profile_v1.md
section 10).

Python 3 standard library only, and an implementation of its own: the
JUMBF box walk, the CBOR decoder and the instance-id derivation below are
written from the spec, not ported from src/c2pa_profile.rs. It does not
verify the COSE signature or the certificate chain (the Rust checker and the
c2pa crate do); it checks the structure a reader can see without
cryptography, so a checker bug and a writer bug have to agree to slip by.

    python3 -I spec/fixtures/gen_c2pa_witness_profile_v1.py           # write bundle.json
    python3 -I spec/fixtures/gen_c2pa_witness_profile_v1.py --check   # compare and re-check

The Rust side writes the rest of the fixture from bundle.json:

    cargo run --features c2pa-export --bin c2pa_profile -- fixture
    cargo run --features c2pa-export --bin c2pa_profile -- fixture --check

--check compares bundle.json byte for byte, then walks manifest.c2pa and
compares what it finds with view.json. Exit 1 on any difference.
"""

import argparse
import hashlib
import json
import os
import struct
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
DIR = os.path.join(HERE, "c2pa_witness_profile_v1")

RULESET_ID = "ruleset:fixture-v1"
PROFILE_ID = "securacv-c2pa-witness-profile:v1"
WITNESS_LABEL = "org.securacv.witness_v2"
LABELS = ["c2pa.hash.data", "c2pa.actions.v2", WITNESS_LABEL]
INSTANCE_ID_DOMAIN = b"securacv:c2pa:instance-id:v1"


def sha256(data):
    return hashlib.sha256(data).digest()


def bundle_bytes():
    """A bundle-shaped JSON document. Its times are 10-minute bucket starts;
    /operator_note is the field the fixture's declared redaction names."""
    doc = {
        "fixture": "c2pa_witness_profile_v1",
        "artifact": {
            "batches": [
                {
                    "bucket_start_epoch_s": 1798200000,
                    "events": [{"event_type": "boundary_crossing_object_large", "zone_id": "zone:front"}],
                }
            ]
        },
        "operator_note": "[redacted]",
        "receipt_entry_hash": sha256(b"c2pa_witness_profile_v1 fixture receipt entry").hex(),
    }
    return (json.dumps(doc, indent=2, sort_keys=True) + "\n").encode()


# ── JUMBF ──────────────────────────────────────────────────────────────────


def boxes(data, start, end):
    """Yield (type, payload_start, payload_end) for each box in data[start:end]."""
    pos = start
    while pos + 8 <= end:
        lbox, tbox = struct.unpack(">I4s", data[pos:pos + 8])
        head = 8
        if lbox == 1:
            lbox = struct.unpack(">Q", data[pos + 8:pos + 16])[0]
            head = 16
        elif lbox == 0:
            lbox = end - pos
        if lbox < head or pos + lbox > end:
            raise ValueError("malformed box at %d" % pos)
        yield tbox.decode("latin-1"), pos + head, pos + lbox
        pos += lbox


def superbox(data, start, end):
    """A 'jumb' superbox -> (label, [children]); children are (kind, value):
    ('jumb', (label, children)) or (box type, bytes)."""
    items = list(boxes(data, start, end))
    if not items or items[0][0] != "jumd":
        raise ValueError("superbox without a description box")
    _, ds, de = items[0]
    toggles = data[ds + 16]
    label = ""
    if toggles & 0x02:
        nul = data.index(b"\x00", ds + 17, de)
        label = data[ds + 17:nul].decode()
    children = []
    for kind, s, e in items[1:]:
        if kind == "jumb":
            children.append(("jumb", superbox(data, s, e)))
        else:
            children.append((kind, data[s:e]))
    return label, children


def child(children, label):
    for kind, value in children:
        if kind == "jumb" and value[0] == label:
            return value
    return None


def content(children, kind):
    for k, value in children:
        if k == kind:
            return value
    return None


# ── CBOR (RFC 8949, the subset a C2PA claim uses) ──────────────────────────


def cbor(data):
    value, pos = _cbor(data, 0)
    if pos != len(data):
        raise ValueError("trailing CBOR bytes")
    return value


def _arg(data, pos, info):
    if info < 24:
        return info, pos
    width = {24: 1, 25: 2, 26: 4, 27: 8}.get(info)
    if width is None:
        raise ValueError("indefinite or reserved CBOR length")
    return int.from_bytes(data[pos:pos + width], "big"), pos + width


def _cbor(data, pos):
    ib = data[pos]
    major, info = ib >> 5, ib & 31
    pos += 1
    if major == 7:
        if info == 20:
            return False, pos
        if info == 21:
            return True, pos
        if info == 22:
            return None, pos
        if info == 25:
            return struct.unpack(">e", data[pos:pos + 2])[0], pos + 2
        if info == 26:
            return struct.unpack(">f", data[pos:pos + 4])[0], pos + 4
        if info == 27:
            return struct.unpack(">d", data[pos:pos + 8])[0], pos + 8
        raise ValueError("unsupported CBOR simple value")
    n, pos = _arg(data, pos, info)
    if major == 0:
        return n, pos
    if major == 1:
        return -1 - n, pos
    if major == 2:
        return bytes(data[pos:pos + n]), pos + n
    if major == 3:
        return data[pos:pos + n].decode(), pos + n
    if major == 4:
        out = []
        for _ in range(n):
            v, pos = _cbor(data, pos)
            out.append(v)
        return out, pos
    if major == 5:
        out = {}
        for _ in range(n):
            k, pos = _cbor(data, pos)
            v, pos = _cbor(data, pos)
            out[k] = v
        return out, pos
    if major == 6:
        return _cbor(data, pos)  # a tag: the tagged value is what is checked
    raise ValueError("unknown CBOR major type")


# ── The independent checks ─────────────────────────────────────────────────


def derive_uuid(receipt_hex, bundle_sha):
    b = bytearray(sha256(INSTANCE_ID_DOMAIN + b"\x00" + bytes.fromhex(receipt_hex) + bundle_sha)[:16])
    b[6] = (b[6] & 0x0F) | 0x40
    b[8] = (b[8] & 0x3F) | 0x80
    x = b.hex()
    return "%s-%s-%s-%s-%s" % (x[0:8], x[8:12], x[12:16], x[16:20], x[20:32])


def recheck(bundle, manifest, view):
    """Every structural difference between manifest.c2pa and view.json, and
    every profile rule the walk can judge without cryptography."""
    problems = []
    top = list(boxes(manifest, 0, len(manifest)))
    if len(top) != 1 or top[0][0] != "jumb":
        return ["manifest.c2pa is not one JUMBF superbox"]
    store_label, store = superbox(manifest, top[0][1], top[0][2])
    if store_label != "c2pa":
        problems.append("store label %r" % store_label)
    manifests = [v for k, v in store if k == "jumb"]
    if len(manifests) != 1:
        return problems + ["%d manifests in the store (rule 1)" % len(manifests)]
    label, parts = manifests[0]
    assertions = child(parts, "c2pa.assertions")
    claim_box = child(parts, "c2pa.claim.v2")
    if assertions is None or claim_box is None or child(parts, "c2pa.signature") is None:
        return problems + ["manifest lacks an assertion store, a v2 claim or a signature"]
    claim = cbor(content(claim_box[1], "cbor"))
    found = [a[0] for k, a in assertions[1] if k == "jumb"]
    if sorted(found) != sorted(LABELS):
        problems.append("assertion labels %r, not exactly %r (rules 10-16)" % (found, LABELS))
    decoded = {}
    for k, (alabel, achildren) in assertions[1]:
        body = content(achildren, "cbor")
        if body is not None:
            decoded[alabel] = cbor(body)
    refs = [r["url"].split("c2pa.assertions/")[-1]
            for key in ("created_assertions", "gathered_assertions")
            for r in claim.get(key, [])]
    if refs != view["assertion_refs"]:
        problems.append("claim references %r, view.json %r" % (refs, view["assertion_refs"]))

    witness = decoded.get(WITNESS_LABEL, {})
    if witness != view["assertion_store"].get(WITNESS_LABEL):
        problems.append("witness assertion differs from view.json")
    if witness.get("profile") != PROFILE_ID or witness.get("binding_version") != 2:
        problems.append("witness assertion is not profile v1 binding v2 (rule 22)")
    if witness.get("ruleset_hash") != sha256(RULESET_ID.encode()).hex():
        problems.append("ruleset_hash is not SHA-256 of the fixture ruleset id")
    hd = decoded.get("c2pa.hash.data", {})
    bundle_sha = sha256(bundle)
    if hd.get("hash") != bundle_sha or hd.get("alg") != "sha256" or hd.get("exclusions"):
        problems.append("c2pa.hash.data is not SHA-256 of bundle.json, no exclusions (rule 11)")
    actions = decoded.get("c2pa.actions.v2", {})
    if actions != view["assertion_store"].get("c2pa.actions.v2"):
        problems.append("actions differ from view.json")
    first = (actions.get("actions") or [{}])[0]
    if first.get("parameters", {}).get("org.securacv.ruleset_hash") != witness.get("ruleset_hash"):
        problems.append("c2pa.created does not carry the bound ruleset_hash (rule 17)")

    uuid = derive_uuid(witness.get("receipt_entry_hash", "00" * 32), bundle_sha)
    if claim.get("instanceID") != "xmp.iid:" + uuid or label != "urn:c2pa:" + uuid:
        problems.append("instance id is not the derivation (rule 9)")
    if witness.get("instance_id") != uuid:
        problems.append("binding instance_id is not the derivation (rule 9)")
    if claim.get("instanceID") != view["instance_id"] or label != view["manifest_label"]:
        problems.append("instance id differs from view.json")
    if claim.get("dc:title") != view["title"]:
        problems.append("title differs from view.json")
    return problems


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--check", action="store_true", help="compare and re-check; exit 1 on a difference")
    args = ap.parse_args()
    path = os.path.join(DIR, "bundle.json")
    want = bundle_bytes()
    if not args.check:
        os.makedirs(DIR, exist_ok=True)
        with open(path, "wb") as f:
            f.write(want)
        print("wrote", os.path.relpath(path))
        return 0
    with open(path, "rb") as f:
        have = f.read()
    if have != want:
        print("gen_c2pa_witness_profile_v1: bundle.json differs; rerun without --check", file=sys.stderr)
        return 1
    with open(os.path.join(DIR, "manifest.c2pa"), "rb") as f:
        manifest = f.read()
    with open(os.path.join(DIR, "view.json"), encoding="utf-8") as f:
        view = json.load(f)
    problems = recheck(have, manifest, view)
    for p in problems:
        print("gen_c2pa_witness_profile_v1:", p, file=sys.stderr)
    if problems:
        return 1
    print("gen_c2pa_witness_profile_v1: bundle.json current; manifest.c2pa re-checked")
    return 0


if __name__ == "__main__":
    sys.exit(main())
