#!/usr/bin/env python3
"""Fail a filtered `cargo test` step whose filter matched no test.

`cargo test <filter>` exits 0 when no test's name contains the filter: every
test binary prints "test result: ok. 0 passed" and the step is green. Rename
the module the filter names, or mistype one test's name, and the step goes
on passing while it runs nothing. Pipe the run through this script:

    set -o pipefail
    cargo test --features alert-relay relay:: \\
      | python3 .github/scripts/require_tests_ran.py

It copies its input to its output line for line, adds up the tests the
run's "test result:" lines count, and exits 1 when fewer passed than the
minimum (one, unless --at-least says more) or when any line counts a
failure.

`set -o pipefail` is still required, and the test beside this file holds
every step to it: a test binary that dies of a signal prints no summary
line, so only cargo's own exit status reports it.

Every filtered step in the workflows is held to this script by
test_require_tests_ran.py, which reads the workflow files.
"""
from __future__ import annotations

import argparse
import re
import sys

# libtest's summary line: one per test binary, and one per doc-test run.
RESULT = re.compile(rb"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; ")


def count(stream, sink) -> tuple[int, int, int]:
    """Copy `stream` to `sink`; return (summary lines, passed, failed)."""
    summaries = passed = failed = 0
    for line in stream:
        sink.write(line)
        sink.flush()
        found = RESULT.match(line)
        if found:
            summaries += 1
            passed += int(found.group(2))
            failed += int(found.group(3))
            if found.group(1) == b"FAILED" and int(found.group(3)) == 0:
                failed += 1  # a FAILED run that counts none (a panic outside a test)
    return summaries, passed, failed


def verdict(summaries: int, passed: int, failed: int, at_least: int) -> str | None:
    """Why the step must fail, or None when it may pass."""
    if failed:
        return "the run reports failed tests"
    if passed >= at_least:
        return None
    if summaries == 0:
        return "the run printed no test summary (it ended before any test binary did)"
    if passed == 0:
        binaries = "1 test binary" if summaries == 1 else f"{summaries} test binaries"
        return f"the filter matched no test in {binaries}"
    return f"{passed} passed, and this step expects at least {at_least}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--at-least",
        type=int,
        default=1,
        metavar="N",
        help="the fewest passed tests the run must report (default 1)",
    )
    args = parser.parse_args(argv)
    if args.at_least < 1:
        parser.error("--at-least takes a count of 1 or more")

    why = verdict(*count(sys.stdin.buffer, sys.stdout.buffer), args.at_least)
    if why is None:
        return 0
    print(f"::error::this step did not run its tests: {why}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
