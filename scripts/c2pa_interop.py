#!/usr/bin/env python3
"""Record what a stock C2PA validator displays for the profile fixture, and
fail when the display moves (item 6 CC2; docs/design/c2pa_export.md §2.7).

The stock validator is the C2PA project's own command-line tool, c2patool,
built from source by .github/workflows/c2pa-interop.yml at the version the
record pins. It reads the committed fixture of the witness-manifest profile
v1 (spec/fixtures/c2pa_witness_profile_v1/: bundle.json and its sidecar
manifest.c2pa) three ways:

  anchored     bundle.json --external-manifest manifest.c2pa trust
               --trust_anchors <device CA>     (the default JSON display)
  detailed     the same with -d                 (the claim as stored)
  unanchored   bundle.json --external-manifest manifest.c2pa
               (no trust material: what anyone sees without the pin)

and this script reduces each display to the facts worth comparing — the
validation state, the validation status codes, the claim generator, the
title, the instance id, the assertion labels, the signer, and the names of
the fields each object it reads from carries — and compares them with the
committed record, interop_c2patool.json in the fixture directory.
It also holds the anchored display against our own checker's reading of the
same manifest (view.json): the failure codes the stock tool reports that our
checker does not, and the other way round, and whether the stock tool
decodes org.securacv.witness_v2 and c2pa.actions.v2 to the same values.

The device CA anchor is not committed. It is the second certificate of the
chain in view.json, which `c2pa_profile fixture --check` (rust.yml) holds to
what the fixture's published test seed derives; this script also checks its
SHA-256 against the device_ca_sha256 the signed witness assertion carries.

    python3 -I scripts/c2pa_interop.py --c2patool c2patool [--save DIR]
    python3 -I scripts/c2pa_interop.py --from DIR            # captured displays
    python3 -I scripts/c2pa_interop.py --from DIR --write    # rewrite the record
    python3 -I scripts/c2pa_interop.py --check               # record == committed captures

--from DIR reads what a run saved (anchored.json, detailed.json,
unanchored.json: c2patool's stdout; version.txt: `c2patool --version`), so
the comparison is testable without the tool. The committed captures sit in
the fixture's interop_c2patool/ directory; the record is their reduction.
"confirmed" says one thing: version.txt names the pinned tool. This script
cannot tell where a capture came from. What stands behind the committed
ones is the job, which runs the tool and fails on any difference from them.
A record whose captures name anything else says so ("confirmed": false),
and a run against it warns until the captures of a run at the pin replace
them.

A display this script cannot reduce (not JSON, or JSON of another shape) is
recorded as unreadable, which differs from the record; --save writes the raw
captures before anything reads them, so that run can still be looked at.

Exit 0 when the display matches the record, 1 when it diverges or the tool
is not the pinned version, 2 on a usage or file error. Stdlib only.
The tests: scripts/tests/test_c2pa_interop.py.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import textwrap
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
FIXTURE = REPO / "spec" / "fixtures" / "c2pa_witness_profile_v1"
RECORD = FIXTURE / "interop_c2patool.json"
CAPTURES = FIXTURE / "interop_c2patool"
SCHEMA = "securacv-c2pa-interop-record:v1"
WITNESS_LABEL = "org.securacv.witness_v2"
ACTIONS_LABEL = "c2pa.actions.v2"
# The library version a signer stamps into claim_generator_info; it names
# the c2pa crate that wrote the fixture, not anything c2patool decided.
SIGNER_LIB_KEY = "org.contentauth.c2pa_rs"
TRUST_LIST_URI = "urn:securacv:c2pa-witness-profile-v1:fixture-device-ca"
RUNS = ("anchored", "detailed", "unanchored")
PREFIX = "c2pa_interop: "


class Refusal(Exception):
    """A usage or file error (exit 2)."""


# ── The anchor ───────────────────────────────────────────────────────────────


def anchor_pem(view: dict) -> str:
    """The device CA of the fixture as PEM, from view.json's chain, held to the
    device_ca_sha256 the signed witness assertion carries."""
    chain = view.get("cert_chain") or []
    if len(chain) != 2:
        raise Refusal("view.json: expected a two-certificate chain (leaf, device CA)")
    der = bytes.fromhex(chain[1])
    pinned = view["assertion_store"][WITNESS_LABEL]["device_ca_sha256"]
    if hashlib.sha256(der).hexdigest() != pinned:
        raise Refusal("view.json: the chain's CA does not hash to the witness assertion's device_ca_sha256")
    body = "\n".join(textwrap.wrap(base64.b64encode(der).decode("ascii"), 64))
    return f"-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n"


# ── Running the tool ─────────────────────────────────────────────────────────


def argv_for(tool: str, run: str, work: Path) -> list[str]:
    """The c2patool command line of one run. --settings names a file that does
    not exist in an empty directory, so no user settings and no cached trust
    lists (c2patool reads those from beside the settings file) take part."""
    base = [
        tool,
        str(FIXTURE / "bundle.json"),
        "--external-manifest", str(FIXTURE / "manifest.c2pa"),
        "--settings", str(work / "settings.toml"),
    ]
    if run == "detailed":
        base.append("-d")
    if run in ("anchored", "detailed"):
        base += [
            "trust",
            "--trust_anchors", str(work / "device_ca.pem"),
            "--trust_list_uri", TRUST_LIST_URI,
        ]
    return base


def tool_env() -> dict:
    # No inherited trust material: c2patool reads C2PATOOL_* as option values.
    return {k: v for k, v in os.environ.items() if not k.startswith("C2PATOOL_")}


def run_tool(tool: str, view: dict) -> dict:
    """Run c2patool; return {run: {"stdout", "stderr", "exit"}} plus "version"."""
    out: dict = {}
    with tempfile.TemporaryDirectory(prefix="c2pa-interop-") as tmp:
        work = Path(tmp)
        (work / "device_ca.pem").write_text(anchor_pem(view), encoding="ascii")
        env = tool_env()
        try:
            ver = subprocess.run([tool, "--version"], capture_output=True, text=True, env=env, timeout=60)
        except OSError as e:
            raise Refusal(f"cannot run {tool}: {e}") from e
        out["version"] = ver.stdout.strip()
        for run in RUNS:
            p = subprocess.run(argv_for(tool, run, work), capture_output=True, text=True, env=env,
                               timeout=300, cwd=work)
            out[run] = {"stdout": p.stdout, "stderr": scrub(p.stderr, work), "exit": p.returncode}
    return out


def scrub(text: str, work: Path | None = None) -> str:
    """Paths that differ between machines, out of a message."""
    if work is not None:
        text = text.replace(str(work), "<tmp>")
    return text.replace(str(REPO), "<repo>")


def load_captures(d: Path) -> dict:
    out: dict = {}
    try:
        out["version"] = (d / "version.txt").read_text(encoding="utf-8").strip()
        for run in RUNS:
            out[run] = {"stdout": (d / f"{run}.json").read_text(encoding="utf-8"), "stderr": "", "exit": 0}
            err = d / f"{run}.stderr.txt"
            if err.exists():
                out[run]["stderr"] = err.read_text(encoding="utf-8")
            code = d / f"{run}.exit.txt"
            if code.exists():
                out[run]["exit"] = int(code.read_text(encoding="utf-8").strip())
    except (OSError, ValueError) as e:
        raise Refusal(f"--from {d}: {e}") from e
    return out


def save_captures(captures: dict, d: Path) -> None:
    d.mkdir(parents=True, exist_ok=True)
    (d / "version.txt").write_text(captures["version"] + "\n", encoding="utf-8")
    for run in RUNS:
        c = captures[run]
        (d / f"{run}.json").write_text(c["stdout"], encoding="utf-8")
        for name, value, default in (("stderr", c["stderr"], ""), ("exit", str(c["exit"]), "0")):
            path = d / f"{run}.{name}.txt"
            if value.strip() and value.strip() != default:
                path.write_text(value if value.endswith("\n") else value + "\n", encoding="utf-8")
            elif path.exists():
                path.unlink()


# ── Reducing a display ───────────────────────────────────────────────────────


def codes(items) -> list[str]:
    """The codes of a list of status objects. Anything else is kept as its own
    text: where the record expects no failure code, an entry this function
    skipped would read as a match."""
    if items is None:
        return []
    if not isinstance(items, list):
        return [f"not a list of status objects: {brief(items)}"]
    return sorted(
        i["code"] if isinstance(i, dict) and isinstance(i.get("code"), str)
        else f"not a status object: {brief(i)}"
        for i in items)


def brief(value) -> str:
    text = json.dumps(value, sort_keys=True)
    return text if len(text) <= 80 else text[:77] + "..."


def fields(value) -> list[str]:
    """The field names of an object the reduction reads from. They are
    recorded so that a field this script does not read (a signing time, an
    ingredient delta) is at least a difference the day a display carries it."""
    return sorted(value) if isinstance(value, dict) else []


def generator_info(info) -> list:
    """The claim generator entries without the signer library's version. An
    entry that is not an object is kept as its own text, as in codes()."""
    if info is None:
        return []
    items = info if isinstance(info, list) else [info]
    return [{k: v for k, v in i.items() if k != SIGNER_LIB_KEY} if isinstance(i, dict)
            else f"not a generator object: {brief(i)}" for i in items]


def label_of(url: str) -> str:
    return url.rsplit("c2pa.assertions/", 1)[-1]


def parsed(capture: dict) -> tuple[dict | None, dict]:
    """The display as JSON, or None with the reason, which is itself recorded."""
    head = {"exit": capture["exit"]}
    try:
        doc = json.loads(capture["stdout"])
    except ValueError:
        first = next((ln.strip() for ln in capture["stderr"].splitlines() if ln.strip()), "")
        head["unreadable"] = first or "no JSON on stdout and nothing on stderr"
        return None, head
    if not isinstance(doc, dict):
        head["unreadable"] = "stdout is JSON but not an object"
        return None, head
    return doc, head


def reduced(reduce, capture: dict) -> dict:
    """One display through its reducer. JSON of a shape the reducer does not
    read (a list where it expects an object, say) is recorded as unreadable,
    like a display that is not JSON, so the run ends with a difference from
    the record and not with a traceback."""
    try:
        return reduce(capture)
    except (AttributeError, KeyError, TypeError) as e:
        return {"exit": capture["exit"],
                "unreadable": f"JSON of a shape this script does not read ({type(e).__name__}: {e})"}


def reduce_default(capture: dict) -> dict:
    doc, out = parsed(capture)
    if doc is None:
        return out
    results = doc.get("validation_results") or {}
    active_results = results.get("activeManifest") or {}
    manifests = doc.get("manifests") or {}
    active = doc.get("active_manifest")
    m = manifests.get(active) or {}
    sig = m.get("signature_info") or {}
    out.update({
        "validation_state": doc.get("validation_state"),
        "validation_status": codes(doc.get("validation_status")),
        "success": codes(active_results.get("success")),
        "informational": codes(active_results.get("informational")),
        "failure": codes(active_results.get("failure")),
        "spec_version": results.get("specVersion"),
        "trust_list_uri_shown": "trustListUri" in results,
        "manifest_count": len(manifests),
        "active_manifest": active,
        "claim_version": m.get("claim_version"),
        "instance_id": m.get("instance_id"),
        "title": m.get("title"),
        "claim_generator_info": generator_info(m.get("claim_generator_info")),
        "assertion_labels": [a.get("label") if isinstance(a, dict) else f"not an assertion object: {brief(a)}"
                             for a in m.get("assertions") or []],
        "ingredient_count": len(m.get("ingredients") or []),
        "signature_info": {k: sig.get(k) for k in ("alg", "issuer", "common_name", "cert_serial_number")},
        "fields": {
            "display": fields(doc),
            "validation_results": fields(results),
            "manifest": fields(m),
            "signature_info": fields(sig),
        },
    })
    return out


def reduce_detailed(capture: dict) -> dict:
    doc, out = parsed(capture)
    if doc is None:
        return out
    results = doc.get("validation_results") or {}
    active_results = results.get("activeManifest") or {}
    manifests = doc.get("manifests") or {}
    m = manifests.get(doc.get("active_manifest")) or {}
    claim = m.get("claim") or {}
    sig = m.get("signature") or {}
    out.update({
        "validation_state": doc.get("validation_state"),
        "validation_status": codes(doc.get("validation_status")),
        "success": codes(active_results.get("success")),
        "informational": codes(active_results.get("informational")),
        "failure": codes(active_results.get("failure")),
        "claim_version": claim.get("claim_version"),
        "title": claim.get("dc:title"),
        "instance_id": claim.get("instanceID"),
        "claim_generator_info": generator_info(claim.get("claim_generator_info")),
        "created_assertions": [label_of(r.get("url", "")) for r in claim.get("created_assertions") or []],
        "gathered_assertions": [label_of(r.get("url", "")) for r in claim.get("gathered_assertions") or []],
        "assertion_store": sorted((m.get("assertion_store") or {}).keys()),
        "signature": {k: sig.get(k) for k in ("alg", "issuer", "common_name")},
        "fields": {
            "display": fields(doc),
            "validation_results": fields(results),
            "manifest": fields(m),
            "claim": fields(claim),
            "signature": fields(sig),
        },
    })
    return out


def assertion_data(capture: dict, label: str):
    """The decoded data of one assertion in a default display, or None: for a
    display that is unreadable, of another shape, or without that label."""
    doc, _ = parsed(capture)
    if doc is None:
        return None
    try:
        m = (doc.get("manifests") or {}).get(doc.get("active_manifest")) or {}
        for a in m.get("assertions") or []:
            if isinstance(a, dict) and a.get("label") == label:
                return a.get("data")
    except (AttributeError, TypeError):
        pass
    return None


def against_checker(captures: dict, displays: dict, view: dict) -> dict:
    """The stock display next to our checker's reading (view.json)."""
    anchored = displays["anchored"]
    ours = sorted(view.get("failure_codes") or [])
    theirs = anchored.get("failure", [])
    store = view.get("assertion_store") or {}
    detailed = displays["detailed"]
    seen = set(detailed.get("created_assertions", [])) | set(detailed.get("gathered_assertions", []))
    return {
        "profile_checker_validation_state": view.get("validation_state"),
        "stock_validation_state": anchored.get("validation_state"),
        "stock_failure_codes_not_reported_by_profile_checker": sorted(set(theirs) - set(ours)),
        "profile_checker_failure_codes_not_reported_by_stock": sorted(set(ours) - set(theirs)),
        "witness_v2_data_matches_view": assertion_data(captures["anchored"], WITNESS_LABEL) == store.get(WITNESS_LABEL),
        "actions_data_matches_view": assertion_data(captures["anchored"], ACTIONS_LABEL) == store.get(ACTIONS_LABEL),
        "claim_generator_matches_view": anchored.get("claim_generator_info") == generator_info(view.get("claim_generator_info")),
        "title_matches_view": anchored.get("title") == view.get("title"),
        "instance_id_matches_view": anchored.get("instance_id") == view.get("instance_id"),
        "view_assertions_missing_from_claim_display": [a for a in view.get("assertion_refs", []) if a not in seen],
        "view_assertions_not_in_default_display": [
            a for a in view.get("assertion_refs", []) if a not in anchored.get("assertion_labels", [])
        ],
    }


def build_record(captures: dict, view: dict, pinned: str) -> dict:
    displays = {
        "anchored": reduced(reduce_default, captures["anchored"]),
        "detailed": reduced(reduce_detailed, captures["detailed"]),
        "unanchored": reduced(reduce_default, captures["unanchored"]),
    }
    observed = captures["version"]
    confirmed = observed.split() == ["c2patool", pinned]
    return {
        "schema": SCHEMA,
        "tool": "c2patool",
        "pinned_version": pinned,
        "observed_with": observed,
        "confirmed": confirmed,
        "note": (
            "Reduced from c2patool's own displays of the committed fixture by scripts/c2pa_interop.py."
            if confirmed else
            f"UNCONFIRMED: version.txt names {observed!r}, not c2patool {pinned}, so these captures "
            "are not a display of the pinned tool. Replace interop_c2patool/ with the captures of a "
            "run of .github/workflows/c2pa-interop.yml at the pin and rewrite this record."
        ),
        "trust_list_uri": TRUST_LIST_URI,
        "displays": displays,
        "against_profile_checker": against_checker(captures, displays, view),
    }


# ── Comparing ────────────────────────────────────────────────────────────────

COMPARED = ("displays", "against_profile_checker")


def differences(expected, actual, path="") -> list[str]:
    if isinstance(expected, dict) and isinstance(actual, dict):
        out = []
        for k in sorted(set(expected) | set(actual)):
            p = f"{path}.{k}" if path else k
            if k not in actual:
                out.append(f"{p}: recorded {json.dumps(expected[k])}, now absent")
            elif k not in expected:
                out.append(f"{p}: not recorded, now {json.dumps(actual[k])}")
            else:
                out += differences(expected[k], actual[k], p)
        return out
    if expected != actual:
        return [f"{path}: recorded {json.dumps(expected)}, now {json.dumps(actual)}"]
    return []


def compare(record: dict, observed: dict) -> list[str]:
    out = []
    for key in COMPARED:
        out += differences(record.get(key), observed.get(key), key)
    return out


def pretty(doc) -> str:
    return json.dumps(doc, indent=2, sort_keys=True) + "\n"


def read_json(path: Path) -> dict:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as e:
        raise Refusal(f"{path}: {e}") from e


def summary(record: dict, diffs: list[str]) -> str:
    a = record["displays"]["anchored"]
    u = record["displays"]["unanchored"]
    c = record["against_profile_checker"]
    lines = [
        f"### c2patool {record['pinned_version']} on the C2PA witness-profile fixture",
        "",
        f"- observed with: `{record['observed_with']}` (confirmed: {str(record['confirmed']).lower()})",
        f"- anchored: **{a.get('validation_state', a.get('unreadable'))}**, failure codes {a.get('failure')}",
        f"- unanchored: **{u.get('validation_state', u.get('unreadable'))}**, failure codes {u.get('failure')}",
        f"- assertions shown: {a.get('assertion_labels')}",
        f"- stock failure codes our checker does not report: {c['stock_failure_codes_not_reported_by_profile_checker']}",
        f"- differences from the committed record: {len(diffs)}",
    ]
    lines += [f"  - `{d}`" for d in diffs]
    return "\n".join(lines) + "\n"


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--c2patool", help="the c2patool executable to run")
    src.add_argument("--from", dest="from_dir", type=Path, help="a directory of captured displays")
    src.add_argument("--check", action="store_true", help="the record against the committed captures")
    ap.add_argument("--save", type=Path, help="write this run's captures and observed record here")
    ap.add_argument("--write", action="store_true", help="rewrite the committed record (with --from)")
    ap.add_argument("--pin", help="the c2patool version the record pins (default: the record's own)")
    ap.add_argument("--record", type=Path, default=RECORD, help=argparse.SUPPRESS)
    args = ap.parse_args(argv)
    try:
        if args.write and not args.from_dir:
            raise Refusal("--write needs --from (the record is a reduction of captures you can commit)")
        view = read_json(FIXTURE / "view.json")
        record = read_json(args.record) if args.record.exists() else None
        if record is None and not args.write:
            raise Refusal(f"{args.record}: missing (write it with --from DIR --write)")
        pinned = args.pin or (record["pinned_version"] if record else None)
        if pinned is None:
            raise Refusal("no record to take the pinned version from: pass --pin")
        if args.c2patool:
            captures = run_tool(args.c2patool, view)
        else:
            captures = load_captures(args.from_dir or CAPTURES)
        if args.save and not (args.write or args.check):
            try:
                save_captures(captures, args.save)
            except OSError as e:
                raise Refusal(f"--save {args.save}: {e}") from e
        if args.write:
            new = build_record(captures, view, pinned)
            args.record.write_text(pretty(new), encoding="utf-8")
            print(f"{PREFIX}wrote {args.record.relative_to(REPO) if args.record.is_relative_to(REPO) else args.record}"
                  f" (confirmed: {str(new['confirmed']).lower()})")
            return 0
        observed = build_record(captures, view, pinned)
        if args.check:
            if pretty(observed) != args.record.read_text(encoding="utf-8"):
                print(f"{PREFIX}{RECORD.relative_to(REPO)} is not the reduction of {CAPTURES.relative_to(REPO)}/; "
                      f"run: python3 -I scripts/c2pa_interop.py --from {CAPTURES.relative_to(REPO)} --write",
                      file=sys.stderr)
                return 1
            print(f"{PREFIX}the record is the reduction of the committed captures")
            return 0
    except Refusal as e:
        print(f"{PREFIX}{e}", file=sys.stderr)
        return 2

    if args.save:
        (args.save / RECORD.name).write_text(pretty(observed), encoding="utf-8")
    diffs = compare(record, observed)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as fh:
            fh.write(summary(observed, diffs))
    rc = 0
    if args.c2patool and captures["version"].split() != ["c2patool", pinned]:
        print(f"{PREFIX}the tool reports {captures['version']!r}, the record pins c2patool {pinned}: "
              "bump the pin and the record together", file=sys.stderr)
        rc = 1
    if diffs:
        print(f"{PREFIX}the stock display diverges from {RECORD.relative_to(REPO)}:", file=sys.stderr)
        for d in diffs:
            print(f"  {d}", file=sys.stderr)
        print(f"{PREFIX}if the new display is right, commit this run's captures to "
              f"{CAPTURES.relative_to(REPO)}/ and run: python3 -I scripts/c2pa_interop.py "
              f"--from {CAPTURES.relative_to(REPO)} --write", file=sys.stderr)
        rc = 1
    if not record.get("confirmed"):
        print(f"{PREFIX}warning: the record is unconfirmed ({record.get('observed_with')!r}); "
              "a real c2patool run's captures must replace it", file=sys.stderr)
        if os.environ.get("GITHUB_ACTIONS"):
            print("::warning::the c2patool interop record is unconfirmed: commit a real run's captures")
    if rc == 0:
        print(f"{PREFIX}the display matches the record "
              f"(anchored: {observed['displays']['anchored'].get('validation_state')}, "
              f"unanchored: {observed['displays']['unanchored'].get('validation_state')})")
    return rc


if __name__ == "__main__":
    sys.exit(main())
