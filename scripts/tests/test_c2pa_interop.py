#!/usr/bin/env python3
"""Tests for scripts/c2pa_interop.py — the stock-validator interop record
(item 6 CC2).

The tool itself (c2patool) runs only in .github/workflows/c2pa-interop.yml,
so these tests pin the half that can be wrong without it: the committed
record is the reduction of the committed captures; the workflow's pin is the
record's pin; the anchor is the device CA the signed witness assertion names;
the command lines are the ones the record describes (a stand-in tool
answers them); and a moved display fails, in each of the three displays and
through main()'s exit status, while the parts that change run to run
(explanation prose, the signer library's version, a generated trust list
URI) do not.

main() appends a run summary to $GITHUB_STEP_SUMMARY. The variable is out of
the environment while this module runs (setUpModule), so a test that drives
main() with a stand-in tool cannot write one into the summary of the job
that runs these tests; the one test of the summary points it at its own file.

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


def heard(fn, *a):
    """(return value, stdout, stderr) of fn(*a)."""
    out, err = io.StringIO(), io.StringIO()
    with redirect_stdout(out), redirect_stderr(err):
        rc = fn(*a)
    return rc, out.getvalue(), err.getvalue()


def stand_in(tmp: Path, captures_dir: Path | None = None, version: str | None = None) -> tuple[str, Path]:
    """A c2patool stand-in: it answers --version, and each of the three reads
    with the display of that name in captures_dir. It logs each argv to the
    returned path, and beside that log what it found when it ran: the trust
    anchor it was handed (<log>.anchor), and per read whether the --settings
    file existed and what stood in its directory (<log>.settings). It refuses
    to run with a C2PATOOL_* variable set."""
    log = tmp / "argv.jsonl"
    fake = tmp / "c2patool"
    fake.write_text(
        "#!" + sys.executable + " -I\n"
        "import json, os, sys\n"
        "if any(k.startswith('C2PATOOL_') for k in os.environ): sys.exit(3)\n"
        f"CAP = {str(captures_dir or interop.CAPTURES)!r}\n"
        f"LOG = {str(log)!r}\n"
        "a = sys.argv[1:]\n"
        "open(LOG, 'a').write(json.dumps(a) + '\\n')\n"
        "if a == ['--version']:\n"
        f"    print({version or 'c2patool ' + record()['pinned_version']!r}); sys.exit(0)\n"
        "if '--trust_anchors' in a:\n"
        "    open(LOG + '.anchor', 'w').write(open(a[a.index('--trust_anchors') + 1]).read())\n"
        "if '--settings' in a:\n"
        "    p = a[a.index('--settings') + 1]\n"
        "    seen = [os.path.exists(p), sorted(os.listdir(os.path.dirname(p)))]\n"
        "    open(LOG + '.settings', 'a').write(json.dumps(seen) + '\\n')\n"
        "run = 'detailed' if '-d' in a else 'anchored' if 'trust' in a else 'unanchored'\n"
        "sys.stdout.write(open(CAP + '/' + run + '.json').read())\n",
        encoding="utf-8")
    fake.chmod(fake.stat().st_mode | stat.S_IEXEC)
    return str(fake), log


def displays_dir(tmp: Path, caps: dict) -> Path:
    """caps written out as the three display files a stand-in answers from."""
    d = tmp / "displays"
    d.mkdir()
    for run in interop.RUNS:
        (d / f"{run}.json").write_text(caps[run]["stdout"], encoding="utf-8")
    return d


_RUNNER_SUMMARY = None


def setUpModule():
    global _RUNNER_SUMMARY
    _RUNNER_SUMMARY = os.environ.pop("GITHUB_STEP_SUMMARY", None)


def tearDownModule():
    if _RUNNER_SUMMARY is not None:
        os.environ["GITHUB_STEP_SUMMARY"] = _RUNNER_SUMMARY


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

    def test_no_other_workflow_waits_on_the_interop_job(self):
        # "Never required" is a repository setting (branch protection), which
        # the tree cannot show. What the tree can show: the job cannot be
        # called by another workflow, and none names it.
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertNotIn("workflow_call", text)
        name = re.search(r"^name:\s*(.+)$", text, re.MULTILINE).group(1).strip()
        for other in sorted(WORKFLOW.parent.glob("*.yml")):
            if other == WORKFLOW:
                continue
            body = other.read_text(encoding="utf-8")
            self.assertNotIn(WORKFLOW.name, body, other.name)
            self.assertNotIn(name, body, other.name)

    def test_the_committed_record_is_confirmed_exactly_when_version_txt_names_the_pin(self):
        rec = record()
        self.assertEqual(rec["confirmed"], rec["observed_with"].split() == ["c2patool", rec["pinned_version"]])
        if not rec["confirmed"]:
            self.assertTrue(rec["note"].startswith("UNCONFIRMED"))

    def test_confirmed_says_version_txt_names_the_pinned_tool_and_no_more(self):
        pin = record()["pinned_version"]
        caps = captures()
        for version, want in ((f"c2patool {pin}", True), ("c2patool 0.0.1", False),
                              (f"c2patool {pin} patched", False), ("c2pa 0.92.10 Reader", False), ("", False)):
            caps["version"] = version
            rec = interop.build_record(caps, view(), pin)
            self.assertIs(rec["confirmed"], want, version)
            self.assertEqual(rec["observed_with"], version)
            if not want:
                # The note says what the script knows (what version.txt names),
                # not a story about where the captures came from.
                self.assertTrue(rec["note"].startswith("UNCONFIRMED"), version)
                self.assertIn(repr(version), rec["note"])
                self.assertIn(f"c2patool {pin}", rec["note"])
                self.assertNotIn("Reader output", rec["note"])


class TheAnchor(unittest.TestCase):
    def test_anchor_is_the_device_ca_the_witness_assertion_names(self):
        v = view()
        pem = interop.anchor_pem(v)
        body = "".join(pem.strip().splitlines()[1:-1])
        der = __import__("base64").b64decode(body)
        self.assertEqual(hashlib.sha256(der).hexdigest(),
                         v["assertion_store"][interop.WITNESS_LABEL]["device_ca_sha256"])
        self.assertEqual(der.hex(), v["cert_chain"][1])
        self.assertNotEqual(der.hex(), v["cert_chain"][0])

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

    def test_the_unanchored_display_is_compared(self):
        found = diffs(edit(captures(), "unanchored", lambda d: d.update(validation_state="Trusted")))
        self.assertTrue(any(x.startswith("displays.unanchored.validation_state") for x in found), found)

        def trusted_after_all(d):
            d["validation_results"]["activeManifest"]["failure"] = []
            d["validation_status"] = []
        found = diffs(edit(captures(), "unanchored", trusted_after_all))
        self.assertTrue(any(x.startswith("displays.unanchored.failure") for x in found), found)
        self.assertTrue(any(x.startswith("displays.unanchored.validation_status") for x in found), found)

    def test_the_detailed_display_is_compared(self):
        def fail(d):
            d["validation_results"]["activeManifest"]["failure"].append({"code": "claimSignature.mismatch"})
        for change, field in (
                (fail, "failure"),
                (lambda d: d["validation_results"]["activeManifest"]["success"].pop(), "success"),
                (lambda d: d.update(validation_state="Valid"), "validation_state"),
                (lambda d: active(d)["signature"].update(issuer="Someone Else"), "signature.issuer"),
                (lambda d: active(d)["signature"].update(alg="es256"), "signature.alg"),
                (lambda d: active(d)["claim"].update({"dc:title": "other"}), "title"),
                (lambda d: active(d)["claim"]["created_assertions"].pop(), "created_assertions"),
                (lambda d: active(d)["assertion_store"].pop(interop.WITNESS_LABEL), "assertion_store")):
            found = diffs(edit(captures(), "detailed", change))
            self.assertTrue(any(x.startswith(f"displays.detailed.{field}:") for x in found), (field, found))

    def test_a_status_entry_that_is_not_an_object_is_a_difference(self):
        # Where the record expects no failure code, a code written as a bare
        # string must not read as "none".
        def bare(d):
            d["validation_results"]["activeManifest"]["failure"] = ["assertion.dataHash.mismatch"]
        found = diffs(edit(captures(), "anchored", bare))
        self.assertTrue(any(x.startswith("displays.anchored.failure") for x in found), found)
        found = diffs(edit(captures(), "anchored", lambda d: d.update(validation_status=["general.error"])))
        self.assertTrue(any(x.startswith("displays.anchored.validation_status") for x in found), found)

        def not_a_list(d):
            d["validation_results"]["activeManifest"]["failure"] = {"code": "assertion.dataHash.mismatch"}
        found = diffs(edit(captures(), "anchored", not_a_list))
        self.assertTrue(any(x.startswith("displays.anchored.failure") for x in found), found)
        found = diffs(edit(captures(), "detailed", bare))
        self.assertTrue(any(x.startswith("displays.detailed.failure") for x in found), found)
        self.assertEqual(interop.codes(None), [])
        self.assertEqual(interop.codes([{"code": "b"}, {"code": "a"}]), ["a", "b"])
        self.assertEqual(interop.codes([{"explanation": "no code"}]), ['not a status object: {"explanation": "no code"}'])

    def test_an_extra_entry_that_is_not_an_object_is_a_difference(self):
        # The same rule for the two other lists the reduction walks: an entry
        # it cannot read is shown, not dropped.
        found = diffs(edit(captures(), "anchored", lambda d: active(d)["assertions"].append("c2pa.thumbnail.claim")))
        self.assertTrue(any(x.startswith("displays.anchored.assertion_labels") for x in found), found)
        found = diffs(edit(captures(), "anchored",
                           lambda d: active(d)["claim_generator_info"].append("another generator")))
        self.assertTrue(any(x.startswith("displays.anchored.claim_generator_info") for x in found), found)
        # (The detailed display shows the claim's one generator as an object.)
        def two(d):
            claim = active(d)["claim"]
            claim["claim_generator_info"] = [claim["claim_generator_info"], "another generator"]
        found = diffs(edit(captures(), "detailed", two))
        self.assertTrue(any(x.startswith("displays.detailed.claim_generator_info") for x in found), found)
        found = diffs(edit(captures(), "detailed", lambda d: active(d)["claim"].update(claim_generator_info="a string")))
        self.assertTrue(any(x.startswith("displays.detailed.claim_generator_info") for x in found), found)
        self.assertEqual(interop.generator_info(None), [])
        self.assertEqual(interop.generator_info({"name": "n", interop.SIGNER_LIB_KEY: "1"}), [{"name": "n"}])

    def test_a_field_the_reduction_does_not_read_is_still_a_difference(self):
        # The profile signs no time and carries no ingredient today, and the
        # reduction reads neither: the day a display shows one, the record
        # must not go on matching.
        for run, change, where in (
                ("anchored", lambda d: active(d)["signature_info"].update(time="2026-12-28T16:00:00+00:00"),
                 "fields.signature_info"),
                ("unanchored", lambda d: active(d).update(ingredients=[]), "fields.manifest"),
                ("anchored", lambda d: d.update(ingredientDeltas=[]), "fields.display"),
                ("anchored", lambda d: d["validation_results"].pop("trustListUri"), "fields.validation_results"),
                ("detailed", lambda d: active(d)["claim"].update(redacted_assertions=[]), "fields.claim"),
                ("detailed", lambda d: active(d)["signature"].update(time="2026-12-28T16:00:00+00:00"),
                 "fields.signature"),
                ("detailed", lambda d: active(d).update(ingredients=[]), "fields.manifest")):
            found = diffs(edit(captures(), run, change))
            self.assertTrue(any(x.startswith(f"displays.{run}.{where}:") for x in found), (run, where, found))

    def test_a_display_of_another_shape_is_recorded_not_crashed_on(self):
        for run, change in (
                ("anchored", lambda d: d.update(manifests=["a list"])),
                ("anchored", lambda d: d.update(validation_results=["a list"])),
                ("anchored", lambda d: d["validation_results"].update(activeManifest=["a list"])),
                ("anchored", lambda d: d["manifests"].update({d["active_manifest"]: "a string"})),
                ("anchored", lambda d: active(d).update(assertions={"a": "mapping"})),
                ("anchored", lambda d: active(d).update(signature_info=["a list"])),
                ("unanchored", lambda d: d.update(active_manifest=["a list"])),
                ("detailed", lambda d: active(d).update(claim=["a list"])),
                ("detailed", lambda d: active(d)["claim"].update(created_assertions=[None])),
                ("detailed", lambda d: active(d).update(signature="a string")),
                ("detailed", lambda d: active(d).update(assertion_store=["a list"]))):
            caps = edit(captures(), run, change)
            rec = interop.build_record(caps, view(), record()["pinned_version"])    # does not raise
            self.assertTrue(interop.compare(record(), rec), (run, rec["displays"][run]))
        caps = edit(captures(), "anchored", lambda d: d.update(manifests=["a list"]))
        shown = interop.build_record(caps, view(), record()["pinned_version"])["displays"]["anchored"]
        self.assertEqual(sorted(shown), ["exit", "unreadable"])
        self.assertIn("a shape this script does not read", shown["unreadable"])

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
        self.dir = Path(self.tmp.name)
        self.fake, self.argv_log = stand_in(self.dir)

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
        # What the tool found when it ran (the checks above read the paths
        # after the work directory is gone): no settings file, and nothing
        # beside where one would be but the anchor this script wrote.
        seen = [json.loads(ln) for ln in Path(str(self.argv_log) + ".settings").read_text().splitlines()]
        self.assertEqual(seen, [[False, ["device_ca.pem"]]] * 3)
        # The trust anchor the tool was handed is the device CA, whole.
        handed = Path(str(self.argv_log) + ".anchor").read_text()
        self.assertEqual(handed, interop.anchor_pem(view()))
        der = __import__("base64").b64decode("".join(handed.strip().splitlines()[1:-1]))
        self.assertEqual(der.hex(), view()["cert_chain"][1])

    def test_a_tool_off_the_pin_fails(self):
        self.assertNotIn("GITHUB_STEP_SUMMARY", os.environ)    # setUpModule; see the module docstring
        fake, _ = stand_in(self.dir, version="c2patool 0.0.1")
        rc, out, err = heard(interop.main, ["--c2patool", fake])
        self.assertEqual(rc, 1)
        self.assertIn("the record pins c2patool", err)
        self.assertNotIn("matches the record", out)

    def test_a_display_that_moved_fails_the_run(self):
        # Through main(), which is what the job runs: compare() finding the
        # difference is not enough if the exit status does not carry it.
        for run, field in (("anchored", "displays.anchored.validation_state"),
                           ("unanchored", "displays.unanchored.validation_state"),
                           ("detailed", "displays.detailed.validation_state")):
            with tempfile.TemporaryDirectory() as t:
                moved = displays_dir(Path(t), edit(captures(), run, lambda d: d.update(validation_state="Invalid")))
                fake, _ = stand_in(Path(t), captures_dir=moved)
                rc, out, err = heard(interop.main, ["--c2patool", fake])
            self.assertEqual(rc, 1, run)
            self.assertIn("the stock display diverges", err)
            self.assertIn(field, err)
            self.assertNotIn("matches the record", out)
        rc, out, err = heard(interop.main, ["--c2patool", self.fake])
        self.assertEqual((rc, err), (0, ""))
        self.assertIn("the display matches the record (anchored: Trusted, unanchored: Valid)", out)

    def test_a_display_of_another_shape_fails_the_run_and_is_kept(self):
        caps = edit(captures(), "anchored", lambda d: d.update(manifests=["a list"]))
        fake, _ = stand_in(self.dir, captures_dir=displays_dir(self.dir, caps))
        save = self.dir / "saved"
        rc, out, err = heard(interop.main, ["--c2patool", fake, "--save", str(save)])
        self.assertEqual(rc, 1)
        self.assertIn("displays.anchored.unreadable", err)
        self.assertEqual((save / "anchored.json").read_text(), caps["anchored"]["stdout"])
        self.assertIn("unreadable", json.loads((save / interop.RECORD.name).read_text())["displays"]["anchored"])

    def test_the_captures_are_saved_before_anything_reads_them(self):
        save = self.dir / "saved"
        real = interop.build_record

        def breaks(*a, **k):
            raise RuntimeError("a reduction this script did not foresee")
        interop.build_record = breaks
        try:
            with self.assertRaises(RuntimeError):
                quiet(interop.main, ["--c2patool", self.fake, "--save", str(save)])
        finally:
            interop.build_record = real
        for run in interop.RUNS:
            self.assertEqual((save / f"{run}.json").read_text(),
                             (interop.CAPTURES / f"{run}.json").read_text())
        self.assertEqual((save / "version.txt").read_text().split(), ["c2patool", record()["pinned_version"]])

    def test_the_run_summary_says_what_ran_and_goes_only_where_it_is_sent(self):
        pin = record()["pinned_version"]
        page = self.dir / "summary.md"
        os.environ["GITHUB_STEP_SUMMARY"] = str(page)
        try:
            self.assertEqual(quiet(interop.main, ["--c2patool", self.fake]), 0)
            text = page.read_text(encoding="utf-8")
            page.write_text("", encoding="utf-8")
            moved = displays_dir(self.dir, edit(captures(), "anchored", lambda d: d.update(validation_state="Valid")))
            fake, _ = stand_in(self.dir, captures_dir=moved)
            self.assertEqual(quiet(interop.main, ["--c2patool", fake]), 1)
            after = page.read_text(encoding="utf-8")
        finally:
            del os.environ["GITHUB_STEP_SUMMARY"]
        self.assertIn(f"### c2patool {pin} on the C2PA witness-profile fixture", text)
        self.assertIn(f"- observed with: `c2patool {pin}` (confirmed: true)", text)
        self.assertIn("- anchored: **Trusted**, failure codes []", text)
        self.assertIn("- unanchored: **Valid**, failure codes ['signingCredential.untrusted']", text)
        self.assertIn("- differences from the committed record: 0", text)
        self.assertIn("- anchored: **Valid**", after)
        self.assertIn("  - `displays.anchored.validation_state: recorded \"Trusted\", now \"Valid\"`", after)

    def test_an_unconfirmed_record_passes_with_a_warning(self):
        rec = record()
        rec.update(confirmed=False, observed_with="a stand-in")
        path = self.dir / "record.json"
        path.write_text(interop.pretty(rec), encoding="utf-8")
        rc, out, err = heard(interop.main, ["--c2patool", self.fake, "--record", str(path)])
        self.assertEqual(rc, 0)
        self.assertIn("warning: the record is unconfirmed ('a stand-in')", err)
        rc, out, err = heard(interop.main, ["--c2patool", self.fake])
        self.assertNotIn("unconfirmed", err)


if __name__ == "__main__":
    unittest.main()
