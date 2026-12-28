#!/usr/bin/env python3
"""Tests for scripts/c2pa_interop.py — the stock-validator interop record
(item 6 CC2).

The tool itself (c2patool) runs only in .github/workflows/c2pa-interop.yml,
so these tests pin the half that can be wrong without it: the committed
record is the reduction of the committed captures; the workflow's pin is the
record's pin; the anchor is the device CA the signed witness assertion names;
the command lines are the ones the record describes (a stand-in tool
answers them); and a moved display fails while the parts that change run to
run (explanation prose, the signer library's version, a generated trust
list URI) do not.

Run:  python3 -m unittest discover -s scripts/tests -p 'test_*.py'
"""

from __future__ import annotations

import copy
import hashlib
import importlib.util
import io
import json
import os
import re
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("c2pa_interop", REPO / "scripts" / "c2pa_interop.py")
interop = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(interop)

WORKFLOW = REPO / ".github" / "workflows" / "c2pa-interop.yml"


def view():
    return json.loads((interop.FIXTURE / "view.json").read_text(encoding="utf-8"))


def captures():
    return interop.load_captures(interop.CAPTURES)


def record():
    return json.loads(interop.RECORD.read_text(encoding="utf-8"))


def edit(caps, run, fn):
    """A copy of caps whose `run` display has been changed by fn(doc)."""
    caps = copy.deepcopy(caps)
    doc = json.loads(caps[run]["stdout"])
    fn(doc)
    caps[run]["stdout"] = json.dumps(doc, indent=2)
    return caps


def diffs(caps):
    rec = record()
    return interop.compare(rec, interop.build_record(caps, view(), rec["pinned_version"]))


def active(doc):
    return doc["manifests"][doc["active_manifest"]]


def quiet(fn, *a):
    with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
        return fn(*a)


class TheCommittedRecord(unittest.TestCase):
    def test_record_is_the_reduction_of_the_captures(self):
        rec = record()
        built = interop.build_record(captures(), view(), rec["pinned_version"])
        self.assertEqual(interop.pretty(built), interop.RECORD.read_text(encoding="utf-8"))
        self.assertEqual(quiet(interop.main, ["--check"]), 0)

    def test_record_matches_its_own_captures(self):
        self.assertEqual(diffs(captures()), [])

    def test_workflow_pins_the_recorded_version(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        pins = re.findall(r'^\s*C2PATOOL_VERSION:\s*"([^"]+)"', text, re.MULTILINE)
        self.assertEqual(pins, [record()["pinned_version"]])
        self.assertIn('cargo install c2patool --locked --version "$C2PATOOL_VERSION"', text)

    def test_workflow_is_never_required_and_runs_its_own_inputs(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("never a required check", text.lower())
        for path in ("scripts/c2pa_interop.py", "spec/fixtures/c2pa_witness_profile_v1/**",
                     ".github/workflows/c2pa-interop.yml", "scripts/tests/test_c2pa_interop.py"):
            self.assertIn(f"'{path}'", text)

    def test_confirmed_only_when_the_captures_came_from_the_pinned_tool(self):
        rec = record()
        self.assertEqual(rec["confirmed"], rec["observed_with"].split() == ["c2patool", rec["pinned_version"]])
        if not rec["confirmed"]:
            self.assertTrue(rec["note"].startswith("UNCONFIRMED"))


class TheAnchor(unittest.TestCase):
    def test_anchor_is_the_device_ca_the_witness_assertion_names(self):
        v = view()
        pem = interop.anchor_pem(v)
        body = "".join(pem.strip().splitlines()[1:-1])
        der = __import__("base64").b64decode(body)
        self.assertEqual(hashlib.sha256(der).hexdigest(),
                         v["assertion_store"][interop.WITNESS_LABEL]["device_ca_sha256"])

    def test_a_ca_the_assertion_does_not_name_is_refused(self):
        v = view()
        v["cert_chain"][1] = v["cert_chain"][0]
        with self.assertRaises(interop.Refusal):
            interop.anchor_pem(v)


class WhatFailsAndWhatDoesNot(unittest.TestCase):
    def test_a_different_validation_state_fails(self):
        caps = edit(captures(), "anchored", lambda d: d.update(validation_state="Valid"))
        self.assertTrue(any(x.startswith("displays.anchored.validation_state") for x in diffs(caps)))

    def test_a_failure_code_our_checker_does_not_report_is_named(self):
        def add(d):
            d["validation_results"]["activeManifest"]["failure"].append(
                {"code": "assertion.dataHash.mismatch", "explanation": "x", "url": "y"})
        caps = edit(captures(), "anchored", add)
        rec = interop.build_record(caps, view(), record()["pinned_version"])
        self.assertEqual(rec["against_profile_checker"]["stock_failure_codes_not_reported_by_profile_checker"],
                         ["assertion.dataHash.mismatch"])
        self.assertTrue(diffs(caps))

    def test_a_missing_witness_assertion_fails(self):
        def drop(d):
            m = active(d)
            m["assertions"] = [a for a in m["assertions"] if a["label"] != interop.WITNESS_LABEL]
        found = diffs(edit(captures(), "anchored", drop))
        self.assertTrue(any("assertion_labels" in x for x in found))
        self.assertTrue(any("witness_v2_data_matches_view" in x for x in found))

    def test_a_changed_title_or_generator_fails(self):
        found = diffs(edit(captures(), "anchored", lambda d: active(d).update(title="other")))
        self.assertTrue(any("title" in x for x in found))
        found = diffs(edit(captures(), "anchored",
                           lambda d: active(d)["claim_generator_info"][0].update(name="other")))
        self.assertTrue(any("claim_generator_info" in x for x in found))

    def test_an_unreadable_display_is_recorded_not_crashed_on(self):
        caps = copy.deepcopy(captures())
        caps["detailed"] = {"stdout": "", "stderr": "Error: Format for <repo>/x is unrecognized\n", "exit": 1}
        rec = interop.build_record(caps, view(), record()["pinned_version"])
        self.assertEqual(rec["displays"]["detailed"],
                         {"exit": 1, "unreadable": "Error: Format for <repo>/x is unrecognized"})
        self.assertTrue(diffs(caps))

    def test_what_changes_run_to_run_is_not_compared(self):
        def churn(d):
            for items in d["validation_results"]["activeManifest"].values():
                for i in items:
                    i["explanation"] = "reworded"
            d["validation_results"]["trustListUri"] = "https://c2pa-rs/unknown_trust_list_0"
            active(d)["claim_generator_info"][0][interop.SIGNER_LIB_KEY] = "9.9.9"
        self.assertEqual(diffs(edit(captures(), "anchored", churn)), [])


class TheCommandLines(unittest.TestCase):
    """A stand-in c2patool answers each command line from the committed
    captures, so the live path is exercised end to end without the tool."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.argv_log = Path(self.tmp.name) / "argv.jsonl"
        fake = Path(self.tmp.name) / "c2patool"
        fake.write_text(
            "#!" + sys.executable + " -I\n"
            "import json, os, sys\n"
            "if any(k.startswith('C2PATOOL_') for k in os.environ): sys.exit(3)\n"
            f"CAP = {str(interop.CAPTURES)!r}\n"
            f"LOG = {str(self.argv_log)!r}\n"
            "a = sys.argv[1:]\n"
            "open(LOG, 'a').write(json.dumps(a) + '\\n')\n"
            "if a == ['--version']:\n"
            f"    print('c2patool {record()['pinned_version']}'); sys.exit(0)\n"
            "run = 'detailed' if '-d' in a else 'anchored' if 'trust' in a else 'unanchored'\n"
            "sys.stdout.write(open(CAP + '/' + run + '.json').read())\n",
            encoding="utf-8")
        fake.chmod(fake.stat().st_mode | stat.S_IEXEC)
        self.fake = str(fake)

    def test_live_run_matches_and_saves_what_it_saw(self):
        save = Path(self.tmp.name) / "saved"
        env = {k: v for k, v in os.environ.items() if k != "GITHUB_STEP_SUMMARY"}
        old = os.environ.copy()
        os.environ.clear()
        os.environ.update(env)
        os.environ["C2PATOOL_TRUST_ANCHORS"] = "/must/not/reach/the/tool.pem"
        try:
            rc = quiet(interop.main, ["--c2patool", self.fake, "--save", str(save)])
        finally:
            os.environ.clear()
            os.environ.update(old)
        self.assertEqual(rc, 0)
        argvs = [json.loads(ln) for ln in self.argv_log.read_text().splitlines()]
        self.assertEqual(argvs[0], ["--version"])
        bundle = str(interop.FIXTURE / "bundle.json")
        manifest = str(interop.FIXTURE / "manifest.c2pa")
        for a in argvs[1:]:
            self.assertEqual(a[:3], [bundle, "--external-manifest", manifest])
            self.assertEqual(a[3], "--settings")
            self.assertFalse(Path(a[4]).exists())
        anchored = argvs[1]
        self.assertEqual(anchored[5:7], ["trust", "--trust_anchors"])
        self.assertEqual(anchored[8:], ["--trust_list_uri", interop.TRUST_LIST_URI])
        self.assertEqual(argvs[2][5], "-d")
        self.assertNotIn("trust", argvs[3])
        saved = json.loads((save / interop.RECORD.name).read_text())
        self.assertTrue(saved["confirmed"])
        self.assertEqual(interop.compare(record(), saved), [])
        for run in interop.RUNS:
            self.assertEqual((save / f"{run}.json").read_text(),
                             (interop.CAPTURES / f"{run}.json").read_text())

    def test_a_tool_off_the_pin_fails(self):
        text = Path(self.fake).read_text().replace(f"c2patool {record()['pinned_version']}", "c2patool 0.0.1")
        Path(self.fake).write_text(text)
        self.assertEqual(quiet(interop.main, ["--c2patool", self.fake]), 1)


if __name__ == "__main__":
    unittest.main()
