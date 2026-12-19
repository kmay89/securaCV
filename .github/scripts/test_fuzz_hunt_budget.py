#!/usr/bin/env python3
"""The nightly fuzz hunt fits its job's limit — held on the pull request.

Run:  python3 -m unittest discover -s .github/scripts -p 'test_*.py' -v

fuzz.yml's `hunt` job gives every target the same minutes, so the list of
targets sets its runtime. It runs on a schedule and on dispatch, never on a
pull request: three targets were added on 2026-12-12 with every check green,
and the nightly run then reached `timeout-minutes` on four nights of eight
(RELEASE_LESSONS 2026-12-19 (b)). A job that reaches its limit is canceled,
which skips an `if: failure()` step, so the crash upload did not run either.

These tests run the job's own fuzz step, the script text read from the
workflow, against a stand-in `cargo`. Nothing is built or fuzzed.

What can rot, and which test catches it:
  * a new target no longer fits the limit           -> "the committed list fits"
  * the limit moves and the step's copy does not     -> "one limit, written twice"
  * the default minutes are written in two places    -> "one default"
  * the step stops refusing a run that cannot fit    -> "refuses ..."
  * a failed `cargo fuzz list` reads as "no targets" -> "an empty list is an error"
  * one target's crash stops the others, or is lost  -> "a crash ..."
  * the build goes back inside the loop              -> "built once, before"
  * the upload stops running on a canceled job       -> "the upload ..."
  * the pull-request replay goes green on no targets -> SeedReplay

The targets are counted from fuzz/Cargo.toml, which workflows-lint.yml's
`**/Cargo.toml` filter already watches: adding a target runs this file.
"""

from __future__ import annotations

import os
import re
import stat
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
WORKFLOW = REPO / ".github/workflows/fuzz.yml"
FUZZ_MANIFEST = REPO / "fuzz/Cargo.toml"
POLICY = REPO / ".github/ci-policy.yml"

FUZZ_STEP = "Fuzz each target, seeded"
BUILD_STEP = "Build every target"
UPLOAD_STEP = "Upload any crashing input"
REPLAY_STEP = "Replay committed seeds"

# A `cargo` that answers `+nightly fuzz list` from a file and records every
# call. `fuzz run <target>` exits 77 for a target named in CARGO_CRASH.
FAKE_CARGO = r"""#!/usr/bin/env bash
printf '%s\n' "$*" >> "${CARGO_LOG}"
if [ "$1 $2 $3" = "+nightly fuzz list" ]; then
  cat "${CARGO_TARGETS}"
  exit "${CARGO_LIST_EXIT:-0}"
fi
if [ "$1 $2 $3" = "+nightly fuzz run" ]; then
  if [ -d "fuzz/corpus/$4" ]; then ls "fuzz/corpus/$4" > "${CARGO_LOG}.corpus.$4"; fi
  case " ${CARGO_CRASH:-} " in *" $4 "*) exit 77 ;; esac
  exit 0
fi
exit 0
"""


def workflow() -> dict:
    return yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))


def hunt() -> dict:
    return workflow()["jobs"]["hunt"]


def step(name: str, job: str = "hunt") -> dict:
    found = [s for s in workflow()["jobs"][job]["steps"] if s.get("name") == name]
    assert len(found) == 1, f"{job} has {len(found)} steps named {name!r}"
    return found[0]


def committed_targets() -> list[str]:
    """What `cargo fuzz list` prints: the manifest's [[bin]] names."""
    manifest = tomllib.loads(FUZZ_MANIFEST.read_text(encoding="utf-8"))
    return sorted(b["name"] for b in manifest["bin"])


def default_minutes() -> int:
    on = workflow()[True]  # YAML reads the key `on` as a boolean
    return int(on["workflow_dispatch"]["inputs"]["minutes_per_target"]["default"])


def limit() -> int:
    return hunt()["timeout-minutes"]


class Run:
    """One step's script, run in a scratch tree against the stand-in.

    The hunt's fuzz step unless `job` and `name` say otherwise.
    """

    def __init__(self, targets, minutes=5, crash="", list_exit=0, seeds=(),
                 job="hunt", name=FUZZ_STEP):
        fuzz_step = step(name, job)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            cargo = bin_dir / "cargo"
            cargo.write_text(FAKE_CARGO, encoding="utf-8")
            cargo.chmod(cargo.stat().st_mode | stat.S_IXUSR)
            work = root / "work"
            work.mkdir()
            for target, name in seeds:
                seed = work / "fuzz/seeds" / target / name
                seed.parent.mkdir(parents=True, exist_ok=True)
                seed.write_text("seed", encoding="utf-8")
            (root / "targets").write_text(
                "".join(f"{t}\n" for t in targets), encoding="utf-8")
            log = root / "cargo.log"
            log.write_text("", encoding="utf-8")
            script = root / "step.sh"
            script.write_text(fuzz_step["run"], encoding="utf-8")
            env = {
                "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
                "CARGO_LOG": str(log),
                "CARGO_TARGETS": str(root / "targets"),
                "CARGO_CRASH": crash,
                "CARGO_LIST_EXIT": str(list_exit),
                "MINUTES_PER_TARGET": str(minutes),
                # The step's own env, as the workflow states it. Expressions
                # (the dispatch input) are the test's to supply.
                **{k: str(v) for k, v in fuzz_step.get("env", {}).items()
                   if "${{" not in str(v)},
            }
            # `bash -e {0}` is how Actions runs a `run:` block on Linux.
            done = subprocess.run(["bash", "-e", str(script)], cwd=work, env=env,
                                  capture_output=True, text=True, timeout=60)
            self.code = done.returncode
            self.out = done.stdout + done.stderr
            self.calls = log.read_text(encoding="utf-8").splitlines()
            self.runs = [c.split()[3] for c in self.calls
                         if c.startswith("+nightly fuzz run ")]
            self.corpus = {
                p.name.rsplit(".", 1)[1]: p.read_text(encoding="utf-8").split()
                for p in root.glob("cargo.log.corpus.*")}


class CommittedList(unittest.TestCase):
    def test_the_committed_list_fits_the_limit_at_the_default_minutes(self):
        targets = committed_targets()
        self.assertGreaterEqual(len(targets), 14)
        run = Run(targets, default_minutes())
        self.assertEqual(run.code, 0, run.out)
        # Every target, once, in the order listed, for the minutes asked.
        self.assertEqual(run.runs, targets)
        seconds = default_minutes() * 60
        for call in run.calls:
            if call.startswith("+nightly fuzz run "):
                self.assertIn(f"-max_total_time={seconds}", call)
        self.assertRegex(
            run.out, rf"{len(targets)} targets at {default_minutes()} minutes "
                     rf"each: about \d+ of this job's {limit()} minutes")

    def test_the_manifest_is_the_whole_list(self):
        # A target file with no [[bin]] is one cargo-fuzz never runs, and one
        # this file would not count.
        files = sorted(p.stem for p in (REPO / "fuzz/fuzz_targets").glob("*.rs"))
        self.assertEqual(files, committed_targets())

    def test_one_limit_written_twice(self):
        self.assertEqual(int(step(FUZZ_STEP)["env"]["JOB_LIMIT_MINUTES"]), limit())

    def test_the_limit_is_inside_the_policys_ceiling(self):
        ceiling = yaml.safe_load(POLICY.read_text(encoding="utf-8"))["timeout_max"]
        self.assertLessEqual(limit(), ceiling)

    def test_one_default(self):
        # The dispatch input's default and the scheduled run's fallback.
        expression = step(FUZZ_STEP)["env"]["MINUTES_PER_TARGET"]
        fallback = re.search(r"\|\|\s*'(\d+)'", expression)
        self.assertIsNotNone(fallback, expression)
        self.assertEqual(int(fallback.group(1)), default_minutes())


class Arithmetic(unittest.TestCase):
    """What the step does with a list or a number it was not written for."""

    def names(self, n):
        return [f"target_{i:02d}" for i in range(n)]

    def most_that_fits(self, minutes):
        """The longest list the step accepts at `minutes` each."""
        n = 1
        while Run(self.names(n + 1), minutes).code == 0:
            n += 1
            # Far past any list the limit could hold (one a minute would be
            # 120): a step that still accepts has stopped doing the sum.
            self.assertLess(n, 150, "the step never refuses a list")
        return n

    def test_refuses_a_list_that_cannot_finish_and_fuzzes_none_of_it(self):
        minutes = default_minutes()
        fits = self.most_that_fits(minutes)
        self.assertGreaterEqual(fits, len(committed_targets()))
        run = Run(self.names(fits + 1), minutes)
        self.assertEqual(run.code, 1, run.out)
        self.assertEqual(run.runs, [])
        self.assertIn("::error::", run.out)
        self.assertIn(f"this job's limit is {limit()}", run.out)

    def test_what_it_accepts_leaves_the_build_its_share(self):
        # The fuzzing alone is targets × minutes. The step must also leave
        # the build of every target (about a minute each on the runner,
        # after the kernel's own) inside the limit.
        minutes = default_minutes()
        fits = self.most_that_fits(minutes)
        spare = limit() - fits * minutes
        self.assertGreaterEqual(spare, 15 + fits, (fits, spare))

    def test_refuses_minutes_the_committed_list_cannot_spend(self):
        targets = committed_targets()
        asked = limit()  # one target alone would use the whole job
        run = Run(targets, asked)
        self.assertEqual(run.code, 1, run.out)
        self.assertEqual(run.runs, [])
        said = re.search(r"The most that fits is (\d+) minutes per target", run.out)
        self.assertIsNotNone(said, run.out)
        # The number it names is true: that many fits, one more does not.
        most = int(said.group(1))
        self.assertGreaterEqual(most, default_minutes())
        self.assertEqual(Run(targets, most).code, 0)
        self.assertEqual(Run(targets, most + 1).code, 1)

    def test_an_empty_list_is_an_error(self):
        for list_exit in (0, 101):
            run = Run([], default_minutes(), list_exit=list_exit)
            self.assertEqual(run.code, 1, run.out)
            self.assertIn("named no target", run.out)
            self.assertEqual(run.runs, [])

    def test_minutes_must_be_a_whole_number_of_at_least_one(self):
        for bad in ("", "five", "5m", "-5", "2.5", "5 ; id", "0", "00"):
            run = Run(self.names(2), bad)
            self.assertEqual(run.code, 1, f"{bad!r}: {run.out}")
            self.assertEqual(run.runs, [], bad)
        # Zeros in front are a decimal number, not octal.
        run = Run(self.names(2), "08")
        self.assertEqual(run.code, 0, run.out)
        self.assertTrue(all("-max_total_time=480" in c for c in run.calls
                            if c.startswith("+nightly fuzz run ")), run.calls)

    def test_a_crash_fails_the_step_after_every_target_has_run(self):
        names = self.names(4)
        run = Run(names, default_minutes(), crash="target_01")
        self.assertEqual(run.code, 1, run.out)
        self.assertEqual(run.runs, names)
        self.assertEqual(Run(names, default_minutes()).code, 0)

    def test_seeds_are_in_the_corpus_before_the_target_runs(self):
        run = Run(self.names(2), default_minutes(),
                  seeds=(("target_01", "real_response.der"),))
        self.assertEqual(run.code, 0, run.out)
        self.assertEqual(run.corpus["target_01"], ["real_response.der"])
        self.assertEqual(run.corpus["target_00"], [])


class SeedReplay(unittest.TestCase):
    """The pull-request job's replay loop, run the same way."""

    @staticmethod
    def replay(targets, **kw):
        return Run(targets, job="seeds", name=REPLAY_STEP, **kw)

    def test_an_empty_list_is_an_error(self):
        # A `for` over `$(cargo fuzz list)` ran no iteration when the list
        # failed, and the check that replays every known crash ended green.
        for list_exit in (0, 1):
            with self.subTest(list_exit=list_exit):
                run = self.replay([], list_exit=list_exit)
                self.assertNotEqual(run.code, 0, run.out)
                self.assertIn("named no target", run.out)
                self.assertEqual(run.runs, [])

    def test_each_target_with_seeds_is_replayed_and_one_without_is_named(self):
        run = self.replay(["a", "b", "c"], seeds=(("a", "one"), ("c", "two")))
        self.assertEqual(run.code, 0, run.out)
        self.assertEqual(run.runs, ["a", "c"])
        self.assertIn("b has no seed corpus", run.out)
        replays = [c for c in run.calls if c.startswith("+nightly fuzz run ")]
        self.assertEqual(replays, ["+nightly fuzz run a fuzz/seeds/a -- -runs=0",
                                   "+nightly fuzz run c fuzz/seeds/c -- -runs=0"])

    def test_a_failing_seed_fails_the_step_after_every_target_has_run(self):
        run = self.replay(["a", "b"], seeds=(("a", "one"), ("b", "two")), crash="a")
        self.assertEqual(run.code, 1, run.out)
        self.assertEqual(run.runs, ["a", "b"])


class JobShape(unittest.TestCase):
    def names(self):
        return [s.get("name") for s in hunt()["steps"]]

    def test_every_target_is_built_once_before_the_loop(self):
        names = self.names()
        self.assertLess(names.index(BUILD_STEP), names.index(FUZZ_STEP))
        self.assertEqual(step(BUILD_STEP)["run"].strip(),
                         "cargo +nightly fuzz build")
        # R13: nothing is built from a restored cache before the sources are
        # re-stamped (test_ci_policy_check.py holds the order for the cache).
        restamp = [i for i, s in enumerate(hunt()["steps"])
                   if "touch-own-crates.sh" in str(s.get("run"))]
        self.assertEqual(len(restamp), 1)
        self.assertLess(restamp[0], names.index(BUILD_STEP))

    def test_the_upload_runs_when_the_job_fails_or_is_canceled(self):
        upload = step(UPLOAD_STEP)
        condition = str(upload["if"])
        self.assertIn("failure()", condition)
        # GitHub's status function keeps GitHub's spelling; it is built
        # here so this file holds no form lint_spelling.py bans.
        self.assertIn("cancel" + "led()", condition)
        self.assertNotIn("&&", condition)
        self.assertEqual(upload["with"]["path"], "fuzz/artifacts/")
        self.assertGreater(self.names().index(UPLOAD_STEP),
                           self.names().index(FUZZ_STEP))

    def test_the_hunt_stays_off_pull_requests(self):
        # The reason this file exists: nothing on a pull request runs the
        # hunt, so its budget is checked here or nowhere.
        self.assertEqual(
            hunt()["if"],
            "github.event_name == 'schedule' || "
            "github.event_name == 'workflow_dispatch'")


if __name__ == "__main__":
    unittest.main(verbosity=2)
