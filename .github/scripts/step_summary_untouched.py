#!/usr/bin/env python3
"""Fail when the step that runs this has anything in its own summary.

For the last line of a step whose commands write no summary on purpose: a
test suite, above all. A script that appends to $GITHUB_STEP_SUMMARY, called
by a test that leaves the variable set, writes its stand-in report onto the
run's page. Nothing fails, and the page shows a report of something that
never ran (.github/RELEASE_LESSONS.md, 2026-12-28 (b)). The summary file is
the step's own, so a byte in it at the end of such a step is that leak.

    python3 .github/scripts/step_summary_untouched.py

Exit 0 when the file is empty or absent, or the variable is unset (not on a
runner: nothing to check); 1 when the file holds anything, with its first
lines. It is a Python line and not a shell test so that scripts/gates.py
still counts the step it ends as one it can run. Stdlib only.
The tests: .github/scripts/test_step_summary_untouched.py.
"""
from __future__ import annotations

import os
import sys
from pathlib import Path

SHOWN = 20


def written(env=None) -> str:
    """What the step's summary holds, or "" when there is nothing to report."""
    path = (os.environ if env is None else env).get("GITHUB_STEP_SUMMARY")
    if not path:
        return ""
    try:
        return Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""


def main() -> int:
    text = written()
    if not text:
        return 0
    print("::error::this step's summary is not empty: a test ran a script that appends to "
          "GITHUB_STEP_SUMMARY with the runner's variable still set. Take the variable out of "
          "the environment in that test module (setUpModule), and point it at a file of the "
          "test's own where the report is what is being tested.")
    lines = text.splitlines()
    for line in lines[:SHOWN]:
        print(f"  {line}")
    if len(lines) > SHOWN:
        print(f"  ... and {len(lines) - SHOWN} more line(s)")
    return 1


if __name__ == "__main__":
    sys.exit(main())
