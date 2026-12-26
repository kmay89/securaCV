#!/usr/bin/env python3
"""Dependabot's cargo entries match the lockfiles, and the browse twin moves as one.

Two things a cargo entry can get wrong with nothing failing:

* A committed Cargo.lock in a directory no entry names is never proposed an
  update. audit.yml reads exactly these lockfiles, so an advisory in one
  would have no pull request to fix it.
* The Flasher's and the Lab's mdns-sd. canary-local/tests/desktop_parity.test.js
  holds the two lockfiles to one release (the Lab's browse is a lockstep twin
  of the Flasher's), so a pull request that moves one of them cannot pass.
  With an entry per app Dependabot opened exactly that pull request for every
  mdns-sd release. One entry with both directories and a group for the crate
  is one pull request across them.

Discovered by lint.yml's `unittest discover -s scripts/tests`.
"""
from __future__ import annotations

import fnmatch
import subprocess
import unittest
from pathlib import Path, PurePosixPath

import yaml

REPO = Path(__file__).resolve().parents[2]
TWIN = ("/desktop/src-tauri", "/desktop-lab/src-tauri")
TWIN_CRATE = "mdns-sd"
PARITY_TEST = REPO / "canary-local" / "tests" / "desktop_parity.test.js"


def lockfile_dirs() -> set[str]:
    out = subprocess.run(["git", "ls-files"], cwd=REPO, check=True, capture_output=True, text=True).stdout
    dirs = set()
    for line in out.splitlines():
        path = PurePosixPath(line)
        if path.name == "Cargo.lock":
            parent = path.parent.as_posix()
            dirs.add("/" if parent == "." else "/" + parent)
    return dirs


def entry_dirs(entry: dict) -> list[str]:
    """The directories one entry names, under either key."""
    dirs = list(entry.get("directories", []))
    if "directory" in entry:
        dirs.append(entry["directory"])
    return dirs


def cargo_entries(doc: dict) -> list[dict]:
    return [u for u in doc["updates"] if u["package-ecosystem"] == "cargo"]


def group_of(entry: dict, crate: str) -> tuple[str, dict] | None:
    """The group an update of `crate` joins: the first whose patterns match it."""
    for name, group in entry.get("groups", {}).items():
        hit = any(fnmatch.fnmatchcase(crate, p) for p in group.get("patterns", []))
        out = any(fnmatch.fnmatchcase(crate, p) for p in group.get("exclude-patterns", []))
        if hit and not out:
            return name, group
    return None


def twin_problems(doc: dict) -> list[str]:
    """Why an mdns-sd release would not reach both lockfiles in one pull request."""
    holders = [u for u in cargo_entries(doc) if set(TWIN) <= set(entry_dirs(u))]
    if len(holders) != 1:
        return [f"{len(holders)} cargo entries name both {TWIN[0]} and {TWIN[1]}; one must"]
    entry = holders[0]
    problems = []
    found = group_of(entry, TWIN_CRATE)
    if found is None:
        problems.append(f"no group takes {TWIN_CRATE}: each directory gets a pull request of its own")
    else:
        name, group = found
        if "update-types" in group:
            problems.append(
                f"group {name!r} is the first that matches {TWIN_CRATE} and takes only "
                f"{group['update-types']} releases: the twin's group must come first and take every release"
            )
        if group.get("applies-to", "version-updates") != "version-updates":
            problems.append(f"group {name!r} does not apply to version updates")
    for rule in entry.get("ignore", []):
        if fnmatch.fnmatchcase(TWIN_CRATE, rule.get("dependency-name", "")):
            problems.append(f"{TWIN_CRATE} is ignored, so no pull request moves it at all")
    return problems


class CommittedConfig(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.doc = yaml.safe_load((REPO / ".github" / "dependabot.yml").read_text(encoding="utf-8"))

    def test_each_lockfile_directory_is_watched_once(self):
        watched = [d for u in cargo_entries(self.doc) for d in entry_dirs(u)]
        have = lockfile_dirs()
        self.assertGreaterEqual(len(have), 7, "the lockfile listing came back short")
        self.assertEqual(have - set(watched), set(), "Cargo.lock directories with no Dependabot cargo entry")
        self.assertEqual(set(watched) - have, set(), "Dependabot cargo entries for directories with no Cargo.lock")
        self.assertEqual(sorted(watched), sorted(set(watched)), "a directory is listed twice")

    def test_no_entry_names_its_directories_both_ways(self):
        # Dependabot takes `directory` or `directories`, never both.
        for u in cargo_entries(self.doc):
            with self.subTest(entry=entry_dirs(u)):
                self.assertEqual(("directory" in u) + ("directories" in u), 1)
                self.assertEqual(u["schedule"], {"interval": "weekly"})
                self.assertEqual(u["commit-message"], {"prefix": "deps(cargo)"})

    def test_the_browse_twin_moves_in_one_pull_request(self):
        self.assertEqual(twin_problems(self.doc), [])

    def test_the_page_test_still_holds_these_two_lockfiles(self):
        # The group exists because of that test. If the twin goes (one shared
        # crate, say), this fails and the group can go with it.
        text = PARITY_TEST.read_text(encoding="utf-8")
        for directory in TWIN:
            with self.subTest(directory=directory):
                self.assertIn(f'mdnsVer("{directory.lstrip("/")}/Cargo.lock")', text)
        self.assertIn(f'name = "{TWIN_CRATE}"', text)


class TwinRule(unittest.TestCase):
    """twin_problems() on configs shaped like the ones that went wrong."""

    @staticmethod
    def doc(*entries: dict) -> dict:
        return {"updates": [{"package-ecosystem": "cargo", **e} for e in entries]}

    CATCH_ALL = {"patterns": ["*"], "update-types": ["minor", "patch"]}

    def test_one_entry_with_the_group_first_is_clean(self):
        doc = self.doc({"directories": list(TWIN),
                        "groups": {"fleet-browse": {"patterns": [TWIN_CRATE]}, "cargo-minor-patch": self.CATCH_ALL}})
        self.assertEqual(twin_problems(doc), [])

    def test_an_entry_per_app_is_caught(self):
        # What the file held until 2026-12: #2063/#2064 and #2090 came from it.
        doc = self.doc({"directory": TWIN[0], "groups": {"cargo-minor-patch": self.CATCH_ALL}},
                       {"directory": TWIN[1], "groups": {"cargo-minor-patch": self.CATCH_ALL}})
        self.assertEqual(len(twin_problems(doc)), 1)
        self.assertIn("0 cargo entries name both", twin_problems(doc)[0])

    def test_the_catch_all_listed_first_is_caught(self):
        # An update joins the FIRST group it matches, and the catch-all's
        # update-types leave a 0.x minor release out of every group.
        doc = self.doc({"directories": list(TWIN),
                        "groups": {"cargo-minor-patch": self.CATCH_ALL, "fleet-browse": {"patterns": [TWIN_CRATE]}}})
        self.assertEqual(len(twin_problems(doc)), 1)
        self.assertIn("'cargo-minor-patch'", twin_problems(doc)[0])

    def test_no_group_for_the_crate_is_caught(self):
        doc = self.doc({"directories": list(TWIN), "groups": {"tauri": {"patterns": ["tauri", "tauri-*"]}}})
        self.assertIn("no group takes", twin_problems(doc)[0])

    def test_a_filter_on_the_twin_group_is_caught(self):
        doc = self.doc({"directories": list(TWIN),
                        "groups": {"fleet-browse": {"patterns": [TWIN_CRATE], "update-types": ["patch"]}}})
        self.assertIn("'fleet-browse' is the first that matches mdns-sd and takes only ['patch']", twin_problems(doc)[0])

    def test_an_excluded_crate_falls_to_the_next_group(self):
        doc = self.doc({"directories": list(TWIN),
                        "groups": {"fleet-browse": {"patterns": ["mdns-*"], "exclude-patterns": [TWIN_CRATE]},
                                   "cargo-minor-patch": self.CATCH_ALL}})
        self.assertIn("'cargo-minor-patch'", twin_problems(doc)[0])

    def test_a_security_only_group_is_caught(self):
        doc = self.doc({"directories": list(TWIN),
                        "groups": {"fleet-browse": {"patterns": [TWIN_CRATE], "applies-to": "security-updates"}}})
        self.assertIn("does not apply to version updates", twin_problems(doc)[0])

    def test_an_ignored_crate_is_caught(self):
        doc = self.doc({"directories": list(TWIN), "groups": {"fleet-browse": {"patterns": [TWIN_CRATE]}},
                        "ignore": [{"dependency-name": TWIN_CRATE}]})
        self.assertIn("is ignored", twin_problems(doc)[0])

    def test_another_ecosystems_entry_does_not_count(self):
        doc = {"updates": [{"package-ecosystem": "npm", "directories": list(TWIN),
                            "groups": {"fleet-browse": {"patterns": [TWIN_CRATE]}}}]}
        self.assertIn("0 cargo entries", twin_problems(doc)[0])


if __name__ == "__main__":
    unittest.main()
