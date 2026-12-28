"""scripts/check_advisory_ignores.py — a scoped ignore entry stays as narrow
as it says.

An ignore entry in .cargo/audit.toml silences its advisory for every version
of the crate in every lockfile. RUSTSEC-2026-0724 (`zbus`) is ignored for one
copy, 4.4.0 in the Flasher's lockfile, which nothing compiles. These tests
hold the script to refusing everything else that entry would hide: an
unpatched `zbus` in any lockfile (the Flasher's own included), the same 4.4.0
in another lockfile, the named copy gone, a scoped advisory that is no longer
ignored, and a build that does compile the copy. They also hold the tree to
the script, and every scoped copy to a workflow step that asks cargo about it.

Discovered by lint.yml's `unittest discover -s scripts/tests`.
"""
from __future__ import annotations

import importlib.util
import subprocess
import sys
import types
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "scripts" / "check_advisory_ignores.py"
spec = importlib.util.spec_from_file_location("check_advisory_ignores", SCRIPT)
cai = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cai)  # type: ignore[union-attr]

ADVISORY = "RUSTSEC-2026-0724"
FLASHER, LAB = "desktop/src-tauri", "desktop-lab/src-tauri"


def lock(*packages: tuple[str, str]) -> str:
    """A lockfile holding the given (name, version) packages."""
    return "version = 4\n" + "".join(
        f'\n[[package]]\nname = "{name}"\nversion = "{version}"\n' for name, version in packages)


def today() -> dict[str, str]:
    """The shape the entry was written for."""
    return {
        ".": lock(("serde", "1.0.229")),
        FLASHER: lock(("zbus", "4.4.0"), ("zbus", "5.19.1"), ("keyring", "3.6.3")),
        LAB: lock(("zbus", "5.19.1")),
    }


class Patched(unittest.TestCase):
    def test_the_range_is_the_advisorys(self):
        patched = cai.SCOPED[ADVISORY]["patched"]
        for version, want in [("4.4.0", False), ("5.18.0", False), ("5.19.0", False),
                              ("5.19.1", True), ("5.19.2", True), ("5.40.0", True),
                              ("6.0.0", False), ("6.8.9", False), ("6.9.0", True),
                              ("6.10.0", True), ("7.0.0", True)]:
            with self.subTest(version=version):
                self.assertEqual(patched(cai.version_tuple(version)), want)
                self.assertEqual(cai.is_patched(cai.SCOPED[ADVISORY], version), want)

    def test_build_metadata_does_not_change_the_version(self):
        self.assertEqual(cai.version_tuple("5.19.1+meta"), (5, 19, 1))
        self.assertTrue(cai.is_patched(cai.SCOPED[ADVISORY], "5.19.1+meta"))

    def test_a_pre_release_is_never_the_patched_release(self):
        # 5.19.1-rc.1 comes before the fix, and RustSec's ranges carry no
        # pre-release tag, so they match no pre-release at all.
        for version in ("5.19.1-rc.1", "5.19.2-alpha.1", "6.9.0-rc.1", "6.10.0-rc.1",
                        "7.0.0-beta.2", "5.19.1-rc.1+meta"):
            with self.subTest(version=version):
                self.assertIsNone(cai.version_tuple(version))
                self.assertFalse(cai.is_patched(cai.SCOPED[ADVISORY], version))


class Scope(unittest.TestCase):
    def problems(self, locks, ignored=frozenset({ADVISORY})):
        return cai.scope_problems(set(ignored), locks)

    def test_todays_shape_passes(self):
        self.assertEqual(self.problems(today()), [])

    def test_an_unpatched_copy_in_another_lockfile_is_named(self):
        locks = today()
        locks[LAB] = lock(("zbus", "5.18.0"))
        (problem,) = self.problems(locks)
        self.assertIn(f"{LAB}/Cargo.lock holds zbus 5.18.0", problem)
        self.assertIn("take the bump", problem)

    def test_an_unpatched_copy_beside_the_named_one_is_named(self):
        locks = today()
        locks[FLASHER] = lock(("zbus", "4.4.0"), ("zbus", "5.18.0"))
        (problem,) = self.problems(locks)
        self.assertIn(f"{FLASHER}/Cargo.lock holds zbus 5.18.0", problem)

    def test_the_same_version_in_another_lockfile_is_not_the_named_copy(self):
        locks = today()
        locks[LAB] = lock(("zbus", "4.4.0"), ("zbus", "5.19.1"))
        (problem,) = self.problems(locks)
        self.assertIn(f"{LAB}/Cargo.lock holds zbus 4.4.0", problem)

    def test_an_unreleased_line_between_the_two_fixes_is_unpatched(self):
        locks = today()
        locks["."] = lock(("zbus", "6.8.0"))
        (problem,) = self.problems(locks)
        self.assertIn("./Cargo.lock holds zbus 6.8.0", problem)

    def test_a_pre_release_of_the_fix_is_an_unpatched_copy(self):
        locks = today()
        locks[LAB] = lock(("zbus", "5.19.1-rc.1"))
        (problem,) = self.problems(locks)
        self.assertIn(f"{LAB}/Cargo.lock holds zbus 5.19.1-rc.1", problem)

    def test_the_entry_cannot_outlive_its_copy(self):
        locks = today()
        locks[FLASHER] = lock(("zbus", "5.19.1"), ("keyring", "4.2.0"))
        (problem,) = self.problems(locks)
        self.assertIn(f"{FLASHER}/Cargo.lock no longer holds zbus 4.4.0", problem)
        self.assertIn("drop it", problem)

    def test_another_old_version_is_not_the_named_copy(self):
        locks = today()
        locks[FLASHER] = lock(("zbus", "4.3.1"), ("zbus", "5.19.1"))
        problems = self.problems(locks)
        self.assertEqual(len(problems), 2)
        self.assertIn("holds zbus 4.3.1", problems[0])
        self.assertIn("no longer holds zbus 4.4.0", problems[1])

    def test_a_missing_lockfile_is_not_a_pass(self):
        locks = today()
        del locks[FLASHER]
        (problem,) = self.problems(locks)
        self.assertIn(f"no tracked {FLASHER}/Cargo.lock", problem)

    def test_a_scoped_advisory_that_is_no_longer_ignored_is_stale(self):
        (problem,) = self.problems(today(), ignored={"RUSTSEC-2023-0071"})
        self.assertIn("no longer ignored", problem)

    def test_an_entry_with_no_scope_is_left_alone(self):
        # RUSTSEC-2023-0071 (`rsa`) is ignored for what the code does with the
        # crate, not for a copy that is not built: nothing here judges it.
        self.assertEqual(self.problems(today(), ignored={ADVISORY, "RUSTSEC-2023-0071"}), [])


class Built(unittest.TestCase):
    def ask(self, stdout="", returncode=0, stderr="", directory=FLASHER):
        calls = []

        def run(cmd, **kwargs):
            calls.append((cmd, kwargs))
            return types.SimpleNamespace(stdout=stdout, stderr=stderr, returncode=returncode)

        return cai.built_problems(directory, run=run), calls

    def test_the_question_is_every_target_edge_and_feature(self):
        problems, calls = self.ask()
        self.assertEqual(problems, [])
        ((cmd, kwargs),) = calls
        self.assertEqual(cmd, ["cargo", "tree", "--locked", "--all-features",
                               "--target", "all", "-i", "zbus@4.4.0"])
        self.assertNotIn("-e", cmd)  # no edge filter: normal, build and dev
        self.assertEqual(Path(kwargs["cwd"]), REPO / FLASHER)

    def test_a_tree_means_the_copy_is_compiled(self):
        tree = "zbus v4.4.0\n└── secret-service v4.0.0\n    └── keyring v3.6.3\n"
        (problem,) = self.ask(stdout=tree)[0]
        self.assertIn("cargo compiles zbus@4.4.0", problem)
        self.assertIn("secret-service v4.0.0", problem)

    def test_a_failed_question_is_not_an_answer(self):
        (problem,) = self.ask(returncode=101, stderr="error: package ID specification "
                              "`zbus@4.4.0` did not match any packages")[0]
        self.assertIn("failed", problem)
        self.assertIn("did not match any packages", problem)

    def test_a_directory_with_no_scoped_copy_asks_nothing(self):
        problems, calls = self.ask(directory=LAB)
        self.assertEqual((problems, calls), ([], []))


class TheTree(unittest.TestCase):
    def test_the_committed_tree_passes(self):
        done = subprocess.run([sys.executable, str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("advisory ignore lists agree", done.stdout)
        for advisory in cai.SCOPED:
            self.assertIn(f"{advisory} is ignored for", done.stdout)

    def test_every_scoped_advisory_is_ignored(self):
        self.assertLessEqual(set(cai.SCOPED), cai.ignores(".cargo/audit.toml"))

    def test_every_tracked_lockfile_is_read(self):
        locks = cai.tracked_lockfiles()
        self.assertIn(".", locks)
        self.assertIn(FLASHER, locks)
        self.assertIn(LAB, locks)
        self.assertGreaterEqual(len(locks), 7)

    def test_a_workflow_asks_cargo_about_every_scoped_copy(self):
        workflows = "\n".join(p.read_text(encoding="utf-8")
                              for p in sorted((REPO / ".github" / "workflows").glob("*.yml")))
        for advisory, scope in cai.SCOPED.items():
            for directory in scope["unbuilt"]:
                with self.subTest(advisory=advisory, directory=directory):
                    self.assertIn(f"python3 scripts/check_advisory_ignores.py --built {directory}\n",
                                  workflows)

    def test_an_unknown_argument_is_a_usage_error(self):
        done = subprocess.run([sys.executable, str(SCRIPT), "--bulit", FLASHER],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 2)

    def test_built_refuses_a_directory_no_entry_names(self):
        done = subprocess.run([sys.executable, str(SCRIPT), "--built", LAB],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 2)
        self.assertIn("no scoped ignore entry names a copy", done.stderr)


if __name__ == "__main__":
    unittest.main()
