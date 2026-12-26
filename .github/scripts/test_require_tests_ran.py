#!/usr/bin/env python3
"""Tests for require_tests_ran.py, and the rule it exists for: every
`cargo test` step in the workflows that selects tests by name runs through
it, under `set -o pipefail`.

Run: python3 -m unittest discover -s .github/scripts -p 'test_*.py'
"""
from __future__ import annotations

import re
import subprocess
import sys
import unittest
from pathlib import Path

import yaml

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "require_tests_ran.py"
GITHUB = HERE.parent

OK = "test result: ok. {} passed; 0 failed; 0 ignored; 0 measured; {} filtered out; finished in 0.01s\n"
FAILED = "test result: FAILED. {} passed; {} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"


def helper(text: str | bytes, *args: str) -> subprocess.CompletedProcess:
    data = text if isinstance(text, bytes) else text.encode()
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args], input=data, capture_output=True, check=False
    )


class RequireTestsRan(unittest.TestCase):
    def test_a_run_with_passes_is_let_through_unchanged(self):
        text = (
            "running 0 tests\n\n" + OK.format(0, 880)
            + "running 7 tests\ntest relay::a ... ok\n\n" + OK.format(7, 12)
            + "running 0 tests\n\n" + OK.format(0, 3)
        )
        run = helper(text)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout.decode(), text)
        self.assertEqual(run.stderr, b"")

    def test_a_filter_that_matched_nothing_fails_the_step(self):
        text = OK.format(0, 880) + OK.format(0, 12) + OK.format(0, 3)
        run = helper(text)
        self.assertEqual(run.returncode, 1)
        self.assertEqual(run.stdout.decode(), text, "the log is still passed on")
        self.assertIn("::error::", run.stderr.decode())
        self.assertIn("the filter matched no test in 3 test binaries", run.stderr.decode())

    def test_one_binary_is_named_in_the_singular(self):
        run = helper(OK.format(0, 880))
        self.assertEqual(run.returncode, 1)
        self.assertIn("matched no test in 1 test binary\n", run.stderr.decode())

    def test_a_run_that_never_reached_a_test_fails(self):
        for text in ("", "error: could not compile `witness-kernel` (lib test)\n"):
            run = helper(text)
            self.assertEqual(run.returncode, 1, text)
            self.assertIn("printed no test summary", run.stderr.decode())

    def test_at_least_asks_for_more_than_one(self):
        text = OK.format(1, 919)
        self.assertEqual(helper(text, "--at-least", "1").returncode, 0)
        run = helper(text, "--at-least", "2")
        self.assertEqual(run.returncode, 1)
        self.assertIn("1 passed, and this step expects at least 2", run.stderr.decode())
        # Counted across binaries.
        self.assertEqual(helper(text + text, "--at-least", "2").returncode, 0)

    def test_at_least_takes_no_zero(self):
        self.assertEqual(helper(OK.format(1, 0), "--at-least", "0").returncode, 2)

    def test_a_summary_that_counts_a_failure_fails_whatever_passed(self):
        for text in (
            OK.format(5, 0) + FAILED.format(2, 1),
            FAILED.format(3, 0),  # a panic outside any test
        ):
            run = helper(text)
            self.assertEqual(run.returncode, 1, text)
            self.assertIn("the run reports failed tests", run.stderr.decode())

    def test_only_a_summary_that_starts_its_line_counts(self):
        # A test's own captured output, replayed indented or quoted, is not
        # libtest's summary.
        text = "    " + OK.format(5, 0) + "said: " + OK.format(5, 0)
        self.assertEqual(helper(text).returncode, 1)

    def test_bytes_that_are_not_utf8_are_passed_on_as_they_came(self):
        data = b"\xff\xfe not text\n" + OK.format(1, 0).encode()
        run = helper(data)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout, data)


# ── The rule, read from the workflows ──────────────────────────────────────

# Options that take the next token as their value: cargo's, then libtest's
# (after the `--`). A token that is neither an option nor an option's value
# is a test-name filter.
CARGO_VALUE_OPTIONS = frozenset({
    "--features", "-F", "--test", "--bin", "--example", "--bench", "--package", "-p",
    "--exclude", "--manifest-path", "--target", "--target-dir", "--profile", "--jobs",
    "-j", "--color", "--config", "-Z", "--message-format", "--lockfile-path",
})
LIBTEST_VALUE_OPTIONS = frozenset({
    "--skip", "--test-threads", "--format", "--color", "--logfile", "-Z", "--shuffle-seed",
})
# `cargo test`, with a toolchain (`+1.90`, `"+$PINNED"`) allowed between the
# two words; the arguments run to the end of the command.
CARGO_TEST = re.compile(r"""\bcargo(?:\s+"?\+[^\s"]+"?)?\s+test\b(?P<args>[^\n|;&)]*)(?P<tail>[^\n]*)""")


def selects_by_name(args: str) -> bool:
    """Whether a `cargo test` argument string holds a test-name filter."""
    takes_value = CARGO_VALUE_OPTIONS
    skip = False
    for token in args.split():
        if skip:
            skip = False
        elif token == "--":
            takes_value = LIBTEST_VALUE_OPTIONS
        elif token.startswith("-"):
            skip = token in takes_value
        else:
            return True
    return False


def cargo_test_commands(run: str) -> list[tuple[str, str]]:
    """(arguments, rest of the line) of each `cargo test` in a `run:` text,
    with backslash-continued lines joined and comment lines dropped."""
    joined = re.sub(r"\\\n\s*", " ", run)
    lines = [line for line in joined.splitlines() if not line.lstrip().startswith("#")]
    return [
        (found.group("args").strip(), found.group("tail"))
        for found in CARGO_TEST.finditer("\n".join(lines))
    ]


def run_blocks():
    """(file, step name, run text) of every step in every workflow and
    composite action."""
    files = sorted((GITHUB / "workflows").glob("*.yml")) + sorted(
        (GITHUB / "actions").glob("*/action.yml")
    )
    for path in files:
        doc = yaml.safe_load(path.read_text(encoding="utf-8"))
        jobs = list((doc.get("jobs") or {}).values()) + [doc.get("runs") or {}]
        for job in jobs:
            for step in job.get("steps") or []:
                if isinstance(step.get("run"), str):
                    yield path.name, step.get("name", "(unnamed)"), step["run"]


class TheScanReadsCargoTestCommands(unittest.TestCase):
    def test_what_selects_by_name(self):
        for args in (
            "--lib eval::",
            "--verbose --features bridge-homekit bridge::",
            "--features alert-relay --lib -- --exact transport::tls::tests::one",
            "--lib sandbox",
            "-- --nocapture some_test",
            "-p hub-core fat",
        ):
            self.assertTrue(selects_by_name(args), args)
        for args in (
            "",
            "--verbose",
            "--locked",
            "--all-targets",
            "--features pqc-signatures,pqc-vault",
            "--features tsa,ots --test log_anchor_cli",
            "--release --test bench_harness -- --ignored --nocapture --test-threads=1",
            "--test fat_against_dosfstools -- --nocapture",
            "--features ingest-file-ffmpeg --bin ingest_run",
            "--test rtsp_e2e -- --nocapture --test-threads 1 --skip slow",
            "--manifest-path household/Cargo.toml --locked",
        ):
            self.assertFalse(selects_by_name(args), args)

    def test_commands_are_found_however_they_are_written(self):
        run = (
            "set -o pipefail\n"
            "# cargo test relay:: (a comment is not a command)\n"
            'cargo "+$PINNED" test --test compile_fail\n'
            "SECURACV_RTSP_E2E=1 cargo test --features rtsp-ffmpeg --test rtsp_e2e -- --nocapture\n"
            'out="$(cargo test --test fat -- --nocapture)"\n'
            "cargo test --features alert-relay relay:: \\\n"
            "  | python3 .github/scripts/require_tests_ran.py\n"
            "cargo test --release --test bench -- --ignored | tee bench.md\n"
        )
        found = cargo_test_commands(run)
        self.assertEqual(
            [args for args, _ in found],
            [
                "--test compile_fail",
                "--features rtsp-ffmpeg --test rtsp_e2e -- --nocapture",
                "--test fat -- --nocapture",
                "--features alert-relay relay::",
                "--release --test bench -- --ignored",
            ],
        )
        self.assertIn("require_tests_ran.py", found[3][1])
        self.assertEqual([selects_by_name(args) for args, _ in found], [False, False, False, True, False])


class EveryFilteredStepRunsThroughTheHelper(unittest.TestCase):
    def test_every_step_that_selects_tests_by_name(self):
        filtered = []
        for file, name, run in run_blocks():
            for args, tail in cargo_test_commands(run):
                if not selects_by_name(args):
                    continue
                filtered.append(f"{file}: {name}")
                with self.subTest(file=file, step=name, command=f"cargo test {args}"):
                    self.assertIn(
                        "| python3 .github/scripts/require_tests_ran.py",
                        tail,
                        "a filter that matches nothing exits 0: pipe the run through the helper",
                    )
                    self.assertIn(
                        "set -o pipefail",
                        run.split("cargo", 1)[0],
                        "without pipefail the pipe hides cargo's own exit status",
                    )
        # The scan itself did not go blind.
        self.assertTrue(
            any("TLS broker connection" in step for step in filtered),
            f"the scan no longer finds the steps it is for: {filtered}",
        )
        self.assertGreaterEqual(len(filtered), 2, filtered)


if __name__ == "__main__":
    unittest.main()
