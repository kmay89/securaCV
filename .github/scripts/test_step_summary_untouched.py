"""step_summary_untouched.py fails a step whose own summary was written to.

Held here: its quiet cases and its one loud one, run as the workflows run
it; that the two steps which run the Python suites end with it; and that it
does what it is for, on a stand-in of the leak it was written after (a
main() that appends its report, run with the variable still set). That the
guard line leaves those two steps runnable by scripts/gates.py is held with
that script's tests (scripts/tests/test_gates.py).
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import yaml

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
GUARD = HERE / "step_summary_untouched.py"
LINE = "python3 .github/scripts/step_summary_untouched.py"

sys.path.insert(0, str(HERE))
import step_summary_untouched as guard  # noqa: E402


def run(summary: str | None, *, program: str | None = None) -> subprocess.CompletedProcess:
    """The guard (or `program`, a script) with GITHUB_STEP_SUMMARY set to
    `summary`, or absent for None. Never the variable these tests inherit."""
    env = {k: v for k, v in os.environ.items() if k != "GITHUB_STEP_SUMMARY"}
    if summary is not None:
        env["GITHUB_STEP_SUMMARY"] = summary
    return subprocess.run([sys.executable, "-B", program or str(GUARD)], env=env, cwd=REPO,
                          capture_output=True, text=True, timeout=60)


class TheGuard(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)

    def test_quiet_off_a_runner_and_on_an_untouched_summary(self):
        empty = self.dir / "empty.md"
        empty.write_text("", encoding="utf-8")
        for summary in (None, "", str(empty), str(self.dir / "never-created.md")):
            r = run(summary)
            self.assertEqual((r.returncode, r.stdout, r.stderr), (0, "", ""), summary)

    def test_a_written_summary_fails_and_is_shown(self):
        page = self.dir / "summary.md"
        page.write_text("### Dev channel (fw-dev-latest)\n\n- ota: copy\n", encoding="utf-8")
        r = run(str(page))
        self.assertEqual(r.returncode, 1)
        self.assertTrue(r.stdout.startswith("::error::this step's summary is not empty"), r.stdout)
        self.assertIn("setUpModule", r.stdout)
        self.assertIn("  ### Dev channel (fw-dev-latest)", r.stdout)
        self.assertIn("  - ota: copy", r.stdout)
        # One byte is a leak too, and a long one is cut, with the cut stated.
        page.write_text("x", encoding="utf-8")
        self.assertEqual(run(str(page)).returncode, 1)
        page.write_text("".join(f"line {i}\n" for i in range(guard.SHOWN + 5)), encoding="utf-8")
        r = run(str(page))
        self.assertEqual(r.returncode, 1)
        self.assertIn(f"  line {guard.SHOWN - 1}\n", r.stdout)
        self.assertNotIn(f"  line {guard.SHOWN}\n", r.stdout)
        self.assertIn("... and 5 more line(s)", r.stdout)

    def test_it_catches_the_leak_it_was_written_after(self):
        # A script whose main() appends a report, and a test of it that calls
        # main() with whatever environment it was given: the two suites this
        # guard follows did exactly that until 2026-12-28.
        script = self.dir / "reporter.py"
        script.write_text(
            "import os\n"
            "def main():\n"
            "    path = os.environ.get('GITHUB_STEP_SUMMARY')\n"
            "    if path:\n"
            "        open(path, 'a', encoding='utf-8').write('### a report of something that never ran\\n')\n"
            "    return 0\n"
            "if __name__ == '__main__':\n"
            "    main()\n", encoding="utf-8")
        page = self.dir / "summary.md"
        page.write_text("", encoding="utf-8")
        self.assertEqual(run(str(page), program=str(script)).returncode, 0)
        r = run(str(page))
        self.assertEqual(r.returncode, 1)
        self.assertIn("a report of something that never ran", r.stdout)

    def test_written_reads_the_environment_it_is_given(self):
        page = self.dir / "summary.md"
        page.write_text("text", encoding="utf-8")
        self.assertEqual(guard.written({"GITHUB_STEP_SUMMARY": str(page)}), "text")
        self.assertEqual(guard.written({}), "")
        self.assertEqual(guard.written({"GITHUB_STEP_SUMMARY": str(self.dir)}), "")    # a directory: unreadable


class Wiring(unittest.TestCase):
    """The two steps that run the Python suites end with the guard."""

    def step(self, workflow: str, suite: str) -> list[str]:
        wf = yaml.safe_load((REPO / ".github/workflows" / workflow).read_text(encoding="utf-8"))
        found = [s["run"] for job in wf["jobs"].values() for s in job.get("steps", [])
                 if f"unittest discover -s {suite} " in str(s.get("run", ""))]
        self.assertEqual(len(found), 1, f"{workflow}: one step runs the {suite} suite")
        return [ln.strip() for ln in found[0].strip().splitlines() if ln.strip()]

    def test_both_suite_steps_end_with_the_guard(self):
        for workflow, suite in (("lint.yml", "scripts/tests"), ("workflows-lint.yml", ".github/scripts")):
            lines = self.step(workflow, suite)
            self.assertEqual(lines[-1], LINE, workflow)
            self.assertTrue(lines[-2].startswith("python3 -m unittest discover"), workflow)



if __name__ == "__main__":
    unittest.main()
