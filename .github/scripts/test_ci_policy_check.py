#!/usr/bin/env python3
"""Unit tests for the CI policy checker's newer rules (.github/CI.md).

Run:  python3 -m unittest discover -s .github/scripts -p 'test_*.py' -v

R9 rides on a tiny shell tokenizer (which words sit in COMMAND position), and
a tokenizer without tests is a rule that drifts the first time someone adds a
`sudo -E` or an `echo "python3 ..."`. R3's eviction half is a single string
test on the group name; the cases below pin what counts as a per-commit group
and what an exemption looks like, so the rule cannot silently widen or narrow.
R10 reuses the same tokenizer for "is this job installing a toolchain inline";
its cases pin that the composite actions' callers (which `source` the emsdk
env, or pass pins as inputs) are NOT flagged, and that the inline copies the
rule exists to retire ARE.
R9's reason half (an explicit `python-version` says why) reads raw text, so
its cases pin which comment counts as the pin's reason and which line counts
as a pin at all.
R11 (no floating `ubuntu-latest` runner) runs from main() on the repo's own
workflow files, not inside check_workflow, so the synthetic workflows above
and below may keep saying `runs-on: ubuntu-latest`; its cases pin every place
a runner can be named, what does not count (comments, step scripts, pinned
labels), the exemption, that an exemption whose file no longer names the
label is refused (by the same reading), and that main() really runs it.
R13 (our own crates are rebuilt after a cargo cache restore) reads two things
outside the workflow: the manifests, for which cached crate takes a path crate
from outside its own directory, and the job's matrix, for a templated
directory. Its cases build a small tree of crates, pin both readings, pin
"the very next step", and hold the rule to the job that raced on 2026-11-25.
Last, CI.md's rule table is held to the rules this checker's docstring names:
one row each, in numeric order, so a new rule cannot live only in the checker.
"""

from __future__ import annotations

import os
import sys
import tempfile
import textwrap
import unittest

import yaml

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import ci_policy_check as cpc  # noqa: E402


class PythonCommandDetection(unittest.TestCase):
    def test_command_position_is_detected(self):
        for run in (
            "python3 scripts/lint_spelling.py",
            "python3 -m pip install --quiet pyyaml",
            "pip install -r requirements_test.txt",
            "ruff check custom_components",
            "  mypy",
            "pytest tests/ -q",
            "cargo test && python3 tools/gen.py",
            "if ! python3 x.py; then exit 1; fi",
            'ver=$(python3 -c "print(1)")',
            "FOO=1 BAR=2 python3 x.py",
            "time python3 x.py",
            "sudo python3 x.py",
            "/usr/bin/python3 x.py",
            "python3 - <<'PY'\nimport sys\nPY",
        ):
            self.assertIsNotNone(cpc.python_command_in(run), run)

    def test_mentions_are_not_invocations(self):
        for run in (
            "# python3 would be nice here",
            'echo "run python3 scripts/x.py to fix"',
            "cat <<EOF\nnothing\nEOF",
            "node --test canary-local/tests/x.test.js",
            "bash scripts/lint_thing.sh",
            "print(\"python3\")",
            "pip_extras=none",
            "./pipeline.sh",
            "",
        ):
            self.assertIsNone(cpc.python_command_in(run), run)


def _write_workflow(tmpdir: str, body: str) -> str:
    path = os.path.join(tmpdir, "wf.yml")
    with open(path, "w", encoding="utf-8") as f:
        f.write(textwrap.dedent(body))
    return path


BASE_POLICY = {"timeout_max": 120, "unfiltered_ok": ["wf.yml"]}


def _problems(body: str, policy: dict | None = None) -> list[str]:
    with tempfile.TemporaryDirectory() as d:
        return cpc.check_workflow(_write_workflow(d, body), policy or BASE_POLICY)


class R9SetupPython(unittest.TestCase):
    def test_python_without_setup_python_is_flagged(self):
        probs = _problems("""
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              lint:
                runs-on: ubuntu-latest
                timeout-minutes: 5
                steps:
                  - uses: actions/checkout@v7
                  - run: python3 scripts/lint_spelling.py
        """)
        self.assertTrue(any("R9" in p and "`lint`" in p for p in probs), probs)

    def test_setup_python_satisfies_the_rule(self):
        probs = _problems("""
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              lint:
                runs-on: ubuntu-latest
                timeout-minutes: 5
                steps:
                  - uses: actions/checkout@v7
                  - uses: actions/setup-python@v7
                    with: {python-version-file: pyproject.toml}
                  - run: python3 scripts/lint_spelling.py
        """)
        self.assertFalse(any("R9" in p for p in probs), probs)

    def test_shell_python_counts(self):
        probs = _problems("""
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              j:
                runs-on: ubuntu-latest
                timeout-minutes: 5
                steps:
                  - shell: python
                    run: print("hi")
        """)
        self.assertTrue(any("R9" in p and "shell: python" in p for p in probs), probs)

    def test_exemption_is_per_job(self):
        wf = """
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              j:
                runs-on: ubuntu-latest
                timeout-minutes: 5
                steps:
                  - run: pip install x
        """
        self.assertTrue(any("R9" in p for p in _problems(wf)))
        policy = dict(BASE_POLICY, system_python_ok=["wf.yml:j"])
        self.assertFalse(any("R9" in p for p in _problems(wf, policy)))


class R9LocalCompositeAction(unittest.TestCase):
    """A local composite action that carries actions/setup-python inside it
    satisfies R9 for the job using it — the shape .github/actions/setup-
    platformio has, and the reason a PlatformIO job needs no setup-python
    step of its own."""

    WF = """
        on: {workflow_dispatch: {}}
        permissions: {contents: read}
        jobs:
          build:
            runs-on: ubuntu-latest
            timeout-minutes: 5
            steps:
              - uses: actions/checkout@v7
              - uses: ./.github/actions/%s
              - run: python3 firmware/scripts/x.py
    """

    def _with_action(self, name: str, action_yaml: str, wf_body: str):
        with tempfile.TemporaryDirectory() as d:
            adir = os.path.join(d, ".github", "actions", name)
            os.makedirs(adir)
            with open(os.path.join(adir, "action.yml"), "w", encoding="utf-8") as f:
                f.write(textwrap.dedent(action_yaml))
            saved = cpc.REPO_ROOT
            cpc.REPO_ROOT = d
            try:
                return cpc.check_workflow(_write_workflow(d, wf_body), BASE_POLICY)
            finally:
                cpc.REPO_ROOT = saved

    def test_composite_with_setup_python_inside_satisfies_r9(self):
        probs = self._with_action("setup-toolchain", """
            name: t
            runs:
              using: composite
              steps:
                - uses: actions/setup-python@v7
                  with: {python-version: '3.11'}
                - shell: bash
                  run: pip install --upgrade platformio
        """, self.WF % "setup-toolchain")
        self.assertFalse(any("R9" in p for p in probs), probs)

    def test_composite_without_setup_python_does_not(self):
        probs = self._with_action("setup-other", """
            name: t
            runs:
              using: composite
              steps:
                - shell: bash
                  run: echo hi
        """, self.WF % "setup-other")
        self.assertTrue(any("R9" in p and "`build`" in p for p in probs), probs)


class R9PythonVersionReason(unittest.TestCase):
    """R9's reason half: a literal `python-version:` says why, on its line or
    in a comment above it inside the same step. It reads the raw text, since
    yaml.safe_load drops comments, so the cases pin what counts as "the same
    step" and what counts as a pin at all."""

    HEAD = """
        on: {workflow_dispatch: {}}
        permissions: {contents: read}
        jobs:
          j:
            runs-on: ubuntu-latest
            timeout-minutes: 5
            steps:
              - uses: actions/checkout@v7
    """

    def _reasons(self, steps: str) -> list[str]:
        with tempfile.TemporaryDirectory() as d:
            path = _write_workflow(d, self.HEAD + textwrap.indent(textwrap.dedent(steps), " " * 10))
            return cpc.check_python_version_reasons(path, "wf.yml")

    def test_a_bare_pin_is_flagged_with_its_line(self):
        probs = self._reasons("""
            - uses: actions/setup-python@v7
              with:
                python-version: '3.11'
        """)
        self.assertEqual(len(probs), 1, probs)
        self.assertIn("wf.yml:13: R9", probs[0])
        self.assertIn("python-version-file: pyproject.toml", probs[0])
        # the message names where a reason counts, so a comment above the
        # step's own `- ` line (refused below) is not a mystery
        self.assertIn("inside the same step", probs[0])

    def test_a_comment_above_the_step_itself_is_not_a_reason(self):
        # This repo often comments above a step's `- name:` line; for a pin,
        # that comment sits outside the step and does not count.
        probs = self._reasons("""
            # the add-on image's interpreter
            - name: Set up Python
              uses: actions/setup-python@v7
              with:
                python-version: '3.11'
        """)
        self.assertEqual(len(probs), 1, probs)
        self.assertIn("inside the same step", probs[0])

    def test_a_trailing_comment_is_a_reason(self):
        self.assertEqual(self._reasons("""
            - uses: actions/setup-python@v7
              with:
                python-version: '3.11'  # the add-on image's interpreter
        """), [])

    def test_a_comment_above_inside_the_step_is_a_reason(self):
        for steps in ("""
            - uses: actions/setup-python@v7
              with:
                # the add-on image's interpreter
                python-version: '3.11'
        """, """
            - name: Set up Python
              # the add-on image's interpreter
              uses: actions/setup-python@v7
              with:
                python-version: "3.11"
        """):
            with self.subTest(steps=steps):
                self.assertEqual(self._reasons(steps), [])

    def test_a_comment_in_another_step_is_not(self):
        probs = self._reasons("""
            - run: echo hi
              # this comment explains the step above, not the pin
            - uses: actions/setup-python@v7
              with:
                python-version: '3.11'
        """)
        self.assertEqual(len(probs), 1, probs)

    def test_a_trailing_comment_on_another_line_is_not(self):
        # An R8 `# v2` on a SHA-pinned uses line names a tag, not a reason.
        probs = self._reasons("""
            - uses: actions/setup-python@0123456789abcdef0123456789abcdef01234567 # v5
              with:
                python-version: '3.11'
        """)
        self.assertEqual(len(probs), 1, probs)

    def test_flow_style_is_a_pin_too(self):
        self.assertEqual(len(self._reasons("""
            - uses: actions/setup-python@v7
              with: {python-version: '3.12'}
        """)), 1)

    def test_an_expression_and_the_file_form_are_not_pins(self):
        for steps in ("""
            - uses: actions/setup-python@v7
              with:
                python-version: ${{ inputs.python-version }}
        """, """
            - uses: actions/setup-python@v7
              with:
                python-version-file: pyproject.toml
        """, """
            - uses: actions/setup-python@v7
              with: {python-version-file: pyproject.toml}
        """):
            with self.subTest(steps=steps):
                self.assertEqual(self._reasons(steps), [])

    def test_a_composite_actions_input_declaration_is_not_a_pin(self):
        # .github/actions/setup-platformio declares `python-version:` as an
        # input (a mapping, no value on the line) and passes it on as an
        # expression; its default carries the reason in its description.
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "action.yml")
            with open(path, "w", encoding="utf-8") as f:
                f.write(textwrap.dedent("""
                    name: t
                    inputs:
                      python-version:
                        description: why 3.11
                        default: "3.11"
                    runs:
                      using: composite
                      steps:
                        - uses: actions/setup-python@v7
                          with:
                            python-version: ${{ inputs.python-version }}
                """))
            self.assertEqual(cpc.check_python_version_reasons(path, "action.yml"), [])

    def test_the_composite_actions_are_checked_too(self):
        with tempfile.TemporaryDirectory() as d:
            adir = os.path.join(d, ".github", "actions", "setup-x")
            os.makedirs(adir)
            with open(os.path.join(adir, "action.yml"), "w", encoding="utf-8") as f:
                f.write(textwrap.dedent("""
                    name: t
                    runs:
                      using: composite
                      steps:
                        - uses: actions/setup-python@v7
                          with:
                            python-version: '3.11'
                """))
            saved = cpc.REPO_ROOT
            cpc.REPO_ROOT = d
            try:
                probs = cpc.check_composite_actions(BASE_POLICY)
            finally:
                cpc.REPO_ROOT = saved
        self.assertTrue(any("R9" in p and "setup-x" in p for p in probs), probs)


class R10InlineToolchains(unittest.TestCase):
    def test_inline_installs_are_detected(self):
        for run in (
            "pip install --upgrade platformio intelhex",
            'pip install "platformio==6.1.19" "cryptography==50.0.1"',
            "python -m pip install platformio",
            "python3 -m pip install --upgrade pip && pip3 install platformio",
            "git clone --depth 1 https://github.com/emscripten-core/emsdk.git /tmp/emsdk",
            "curl -sSL https://example.invalid/emsdk.tar.gz | tar xz",
            "/tmp/emsdk/emsdk install 6.0.3",
            "sudo /opt/emsdk/emsdk install latest",
        ):
            self.assertIsNotNone(cpc.inline_toolchain_in(run), run)

    def test_callers_and_mentions_are_not_flagged(self):
        for run in (
            "source /tmp/emsdk/emsdk_env.sh\ncd canary-local/emulator\n./build.sh all",
            "/tmp/emsdk/emsdk activate 6.0.3",
            "# pip install platformio used to live here",
            'echo "pip install platformio"',
            "pip install pyyaml",
            "python -m pip install --upgrade pip",
            "pio run -e canary-display-watch",
            "",
        ):
            self.assertIsNone(cpc.inline_toolchain_in(run), run)

    def _wf(self, step: str) -> str:
        return """
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              j:
                runs-on: ubuntu-latest
                timeout-minutes: 5
                steps:
                  - uses: actions/checkout@v7
                  - uses: actions/setup-python@v7
                    with: {python-version-file: pyproject.toml}
                  - %s
        """ % step

    def test_inline_platformio_install_is_a_violation(self):
        probs = _problems(self._wf("run: pip install --upgrade platformio"))
        self.assertTrue(any("R10" in p and "`j`" in p for p in probs), probs)

    def test_inline_emsdk_clone_is_a_violation(self):
        probs = _problems(self._wf(
            "run: git clone --depth 1 https://github.com/emscripten-core/emsdk.git /tmp/emsdk"))
        self.assertTrue(any("R10" in p for p in probs), probs)

    def test_composite_action_callers_pass(self):
        probs = _problems(self._wf("uses: ./.github/actions/setup-platformio"))
        self.assertFalse(any("R10" in p for p in probs), probs)
        probs = _problems(self._wf("run: source /tmp/emsdk/emsdk_env.sh && emcc --version"))
        self.assertFalse(any("R10" in p for p in probs), probs)

    def test_exemption_is_per_job(self):
        wf = self._wf("run: pip install platformio")
        self.assertTrue(any("R10" in p for p in _problems(wf)))
        policy = dict(BASE_POLICY, inline_toolchain_ok=["wf.yml:j"])
        self.assertFalse(any("R10" in p for p in _problems(wf, policy)))


class R3Eviction(unittest.TestCase):
    TEST_WF = """
        on:
          push: {branches: [main], paths: ['x/**', '.github/workflows/wf.yml']}
          pull_request: {paths: ['x/**', '.github/workflows/wf.yml']}
        permissions: {contents: read}
        concurrency:
          group: %s
          cancel-in-progress: ${{ github.event_name == 'pull_request' }}
        jobs:
          t:
            runs-on: ubuntu-latest
            timeout-minutes: 5
            steps:
              - uses: actions/checkout@v7
    """

    def test_shared_per_ref_group_on_branch_pushes_is_flagged(self):
        probs = _problems(self.TEST_WF % "wf-${{ github.ref }}")
        self.assertTrue(any("R3" in p and "evicts" in p for p in probs), probs)

    def test_per_commit_group_passes(self):
        group = "wf-${{ github.ref }}-${{ github.event_name == 'pull_request' && 'pr' || github.sha }}"
        probs = _problems(self.TEST_WF % group)
        self.assertFalse(any("R3" in p for p in probs), probs)

    def test_publisher_exemption(self):
        policy = dict(BASE_POLICY, main_queue_ok=["wf.yml"])
        probs = _problems(self.TEST_WF % "wf-${{ github.ref }}", policy)
        self.assertFalse(any("R3" in p for p in probs), probs)

    def test_pull_request_only_workflow_is_not_a_branch_push(self):
        probs = _problems("""
            on:
              pull_request: {paths: ['x/**', '.github/workflows/wf.yml']}
            permissions: {contents: read}
            concurrency:
              group: wf-${{ github.ref }}
              cancel-in-progress: ${{ github.event_name == 'pull_request' }}
            jobs:
              t:
                runs-on: ubuntu-latest
                timeout-minutes: 5
                steps:
                  - uses: actions/checkout@v7
        """)
        self.assertFalse(any("R3" in p for p in probs), probs)


class R11FloatingRunner(unittest.TestCase):
    PINNED = "ubuntu-24.04  # pinned ahead of the 26.04 image move"

    def _check(self, body: str, policy: dict | None = None) -> list[str]:
        with tempfile.TemporaryDirectory() as d:
            return cpc.check_floating_runners(
                _write_workflow(d, body), policy or BASE_POLICY)

    def _job(self, runs_on: str, extra: str = "") -> str:
        return """
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              build:
                runs-on: %s
                timeout-minutes: 5%s
                steps:
                  - uses: actions/checkout@v7
        """ % (runs_on, extra)

    def test_a_bare_runs_on_is_refused_with_its_place(self):
        probs = self._check(self._job("ubuntu-latest"))
        self.assertEqual(len(probs), 1, probs)
        self.assertIn("R11", probs[0])
        self.assertIn("jobs.build.runs-on: ubuntu-latest", probs[0])
        self.assertTrue(probs[0].startswith("wf.yml: "), probs)

    def test_every_way_of_naming_a_runner_is_seen(self):
        for runs_on, extra, where in (
            ("[self-hosted, ubuntu-latest]", "", "jobs.build.runs-on[1]"),
            ("{group: big, labels: ubuntu-latest}", "", "jobs.build.runs-on.labels"),
            ("ubuntu-latest-8-cores", "", "jobs.build.runs-on"),
            # Runner labels match case-insensitively, so these float too.
            ("Ubuntu-Latest", "", "jobs.build.runs-on: Ubuntu-Latest"),
            ("UBUNTU-LATEST", "", "jobs.build.runs-on: UBUNTU-LATEST"),
            ("\"${{ (matrix.lang == 'swift' && 'macos-latest') || 'ubuntu-latest' }}\"",
             "", "jobs.build.runs-on"),
            ("${{ matrix.os }}",
             "\n                strategy: {matrix: {os: [ubuntu-latest, macos-latest]}}",
             "jobs.build.strategy.matrix.os[0]"),
            ("${{ matrix.runner }}",
             "\n                strategy:\n                  matrix:\n"
             "                    include:\n"
             "                      - {arch: amd64, runner: ubuntu-latest}\n"
             "                      - {arch: aarch64, runner: ubuntu-24.04-arm}",
             "jobs.build.strategy.matrix.include[0].runner"),
        ):
            probs = self._check(self._job(runs_on, extra))
            self.assertEqual(len(probs), 1, (runs_on, probs))
            self.assertIn(where, probs[0], probs)

    def test_an_input_default_is_a_runner_choice(self):
        probs = self._check("""
            on:
              workflow_dispatch:
                inputs:
                  runner: {type: string, default: ubuntu-latest}
            permissions: {contents: read}
            jobs:
              build:
                runs-on: ${{ inputs.runner }}
                timeout-minutes: 5
                steps:
                  - run: echo hi
        """)
        self.assertEqual(len(probs), 1, probs)
        self.assertIn("on.workflow_dispatch.inputs.runner.default", probs[0])

    def test_pinned_labels_comments_and_step_scripts_pass(self):
        for runs_on in (self.PINNED, "ubuntu-22.04", "ubuntu-24.04-arm",
                        "macos-latest", "windows-latest", "macos-26",
                        "ubuntu-latestish", "my-ubuntu-latest"):
            self.assertEqual(self._check(self._job(runs_on)), [], runs_on)
        probs = self._check("""
            # Pinned, not ubuntu-latest: ubuntu-latest moves to 26.04.
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              build:
                # was ubuntu-latest
                runs-on: ubuntu-24.04  # not ubuntu-latest
                timeout-minutes: 5
                steps:
                  - name: Say ubuntu-latest
                    run: echo "this used to run on ubuntu-latest"
                    env: {NOTE: ubuntu-latest}
        """)
        self.assertEqual(probs, [])

    def test_exemption_is_per_workflow_file(self):
        wf = self._job("ubuntu-latest")
        self.assertTrue(self._check(wf))
        policy = dict(BASE_POLICY, ubuntu_latest_ok=["wf.yml"])
        self.assertEqual(self._check(wf, policy), [])
        policy = dict(BASE_POLICY, ubuntu_latest_ok=["other.yml"])
        self.assertTrue(self._check(wf, policy))

    # The exemption holds only while the file still names the label. These
    # bodies name it once each, in a place floating_runners_in() reads...
    def _still_floating(self) -> dict[str, str]:
        return {
            "a bare runs-on": self._job("ubuntu-latest"),
            "only a matrix include": self._job(
                "${{ matrix.runner }}",
                "\n                strategy:\n                  matrix:\n"
                "                    include:\n"
                "                      - {arch: amd64, runner: ubuntu-latest}\n"
                "                      - {arch: aarch64, runner: ubuntu-24.04-arm}"),
            "only a runs-on expression": self._job(
                "\"${{ github.event_name == 'push' && 'ubuntu-latest' || 'ubuntu-24.04' }}\""),
            "only a reusable workflow's caller": """
                on: {workflow_dispatch: {}}
                permissions: {contents: read}
                jobs:
                  call:
                    uses: ./.github/workflows/build.yml
                    with: {runner: ubuntu-latest}
            """,
        }

    # ...and these name it nowhere it reads: pinned, only in a comment, only
    # in a job's steps (a script, a step's inputs or env), or a reusable
    # workflow whose runner its caller passes in.
    def _no_longer_floating(self) -> dict[str, str]:
        return {
            "pinned": self._job(self.PINNED),
            "only a comment": """
                # Was ubuntu-latest until the 26.04 move.
                on: {workflow_dispatch: {}}
                permissions: {contents: read}
                jobs:
                  build:
                    runs-on: ubuntu-24.04  # not ubuntu-latest
                    timeout-minutes: 5
                    steps:
                      - uses: actions/checkout@v7
            """,
            "only a step script": self._job(
                "ubuntu-24.04").replace(
                "- uses: actions/checkout@v7",
                "- run: echo \"this used to run on ubuntu-latest\""),
            "only a step's inputs and env": self._job(
                "ubuntu-24.04").replace(
                "- uses: actions/checkout@v7",
                "- uses: some/setup@v1\n"
                "                    with: {image: ubuntu-latest}\n"
                "                    env: {IMG: ubuntu-latest}"),
            "the reusable workflow its caller names it to": """
                on:
                  workflow_call:
                    inputs:
                      runner: {type: string, required: true}
                permissions: {contents: read}
                jobs:
                  build:
                    runs-on: ${{ inputs.runner }}
                    timeout-minutes: 5
                    steps:
                      - run: echo hi
            """,
        }

    LISTED = dict(BASE_POLICY, ubuntu_latest_ok=["wf.yml"])

    def test_a_listed_file_that_still_floats_passes(self):
        for case, body in self._still_floating().items():
            self.assertTrue(self._check(body), case)  # it does float...
            self.assertEqual(self._check(body, self.LISTED), [], case)

    def test_a_listed_file_that_no_longer_floats_is_a_stale_entry(self):
        for case, body in self._no_longer_floating().items():
            self.assertEqual(self._check(body), [], case)  # ...it does not
            probs = self._check(body, self.LISTED)
            self.assertEqual(len(probs), 1, (case, probs))
            self.assertTrue(probs[0].startswith(
                "wf.yml: R11 — listed in ci-policy.yml ubuntu_latest_ok but "
                "names no ubuntu-latest"), (case, probs))
            self.assertIn("comments and a job's steps do not count", probs[0])
            self.assertIn("delete the entry", probs[0])

    def test_the_stale_entry_rule_agrees_with_floating_runners_in(self):
        # One reading decides both halves: a listed file passes exactly when
        # the reading that refuses an unlisted one finds the label in it.
        bodies = {**self._still_floating(), **self._no_longer_floating()}
        for case, body in bodies.items():
            floats = bool(cpc.floating_runners_in(
                cpc.yaml.safe_load(textwrap.dedent(body))))
            self.assertEqual(self._check(body, self.LISTED) == [], floats, case)
            self.assertEqual(bool(self._check(body)), floats, case)

    def test_check_workflow_leaves_r11_to_main(self):
        # The synthetic workflows in this file say ubuntu-latest; the rule is
        # scoped to the repo's own files, so check_workflow never reports it.
        probs = _problems(self._job("ubuntu-latest"))
        self.assertFalse(any("R11" in p for p in probs), probs)

    def _main_on(self, body: str, policy_yaml: str = "") -> tuple[int, str]:
        import contextlib
        import io
        with tempfile.TemporaryDirectory() as d:
            wfdir = os.path.join(d, ".github", "workflows")
            os.makedirs(wfdir)
            with open(os.path.join(wfdir, "wf.yml"), "w", encoding="utf-8") as f:
                f.write(textwrap.dedent(body))
            policy_path = os.path.join(d, ".github", "ci-policy.yml")
            with open(policy_path, "w", encoding="utf-8") as f:
                f.write("unfiltered_ok: [wf.yml]\n" + policy_yaml)
            saved = (cpc.REPO_ROOT, cpc.WORKFLOWS_DIR, cpc.POLICY_PATH)
            cpc.REPO_ROOT, cpc.WORKFLOWS_DIR, cpc.POLICY_PATH = d, wfdir, policy_path
            out = io.StringIO()
            try:
                with contextlib.redirect_stdout(out):
                    rc = cpc.main()
            finally:
                cpc.REPO_ROOT, cpc.WORKFLOWS_DIR, cpc.POLICY_PATH = saved
            return rc, out.getvalue()

    def test_main_refuses_a_planted_bare_runner(self):
        rc, out = self._main_on(self._job("ubuntu-latest"))
        self.assertEqual(rc, 1, out)
        self.assertIn("wf.yml: R11", out)
        rc, out = self._main_on(self._job(self.PINNED))
        self.assertEqual(rc, 0, out)
        rc, out = self._main_on(self._job("ubuntu-latest"),
                                "ubuntu_latest_ok: [wf.yml]\n")
        self.assertEqual(rc, 0, out)

    def test_main_refuses_a_stale_exemption(self):
        rc, out = self._main_on(self._job(self.PINNED),
                                "ubuntu_latest_ok: [wf.yml]\n")
        self.assertEqual(rc, 1, out)
        self.assertIn("wf.yml: R11 — listed in ci-policy.yml ubuntu_latest_ok", out)

    def test_the_repo_policy_lists_only_real_workflows(self):
        # A misspelled entry exempts nothing and hides that it was meant to.
        policy = cpc.load_policy()
        for name in policy.get("ubuntu_latest_ok") or []:
            self.assertTrue(
                os.path.exists(os.path.join(cpc.WORKFLOWS_DIR, name)), name)


class R13OwnCratesAfterACacheRestore(unittest.TestCase):
    """A cargo build cache that holds this repository's own crates is followed,
    as the very next step, by .github/scripts/touch-own-crates.sh.

    The tree: `apps/app` takes `lib` by path from outside its own directory,
    and `lib` takes `core` the same way; `solo` takes nothing; `nest` keeps
    its path crate inside itself, where rust-cache drops the build."""

    CACHE = "Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0"
    TOUCH = "bash .github/scripts/touch-own-crates.sh"

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = tmp.name
        self._crate("apps/app", '[dependencies]\nlib = { path = "../../lib" }\nserde = "1"\n')
        self._crate("lib", '[dependencies.core]\npath = "../core"\n')
        self._crate("core")
        self._crate("solo", '[dependencies]\nserde = { version = "1", features = ["derive"] }\n')
        self._crate("nest", '[dependencies]\ninner = { path = "inner" }\n')
        self._crate("nest/inner")

    def _crate(self, rel: str, body: str = "") -> None:
        os.makedirs(os.path.join(self.root, rel), exist_ok=True)
        with open(os.path.join(self.root, rel, "Cargo.toml"), "w", encoding="utf-8") as f:
            f.write(f'[package]\nname = "{os.path.basename(rel)}"\nversion = "0.1.0"\n{body}')

    def _problems(self, job: str) -> list[str]:
        jobs = yaml.safe_load(textwrap.dedent(job))
        return cpc.check_own_crate_caches("wf.yml", jobs, self.root)

    def _job(self, workspaces: str, after: str = "", matrix: str = "") -> str:
        return f"""
            j:
              runs-on: ubuntu-24.04
              timeout-minutes: 5
              {matrix}
              steps:
                - uses: actions/checkout@v7
                - uses: {self.CACHE}
                  with:
                    workspaces: {workspaces}
                {after}
                - run: cargo test
        """

    # -- the manifests ------------------------------------------------------

    def test_a_path_crate_outside_the_directory_is_found_through_another(self):
        self.assertEqual(cpc.path_crates_outside("apps/app", self.root), ["core", "lib"])
        self.assertEqual(cpc.path_crates_outside("lib", self.root), ["core"])

    def test_a_crate_with_no_path_crate_outside_it_has_none(self):
        for crate in ("core", "solo", "nest", ".", "no/such/crate"):
            self.assertEqual(cpc.path_crates_outside(crate, self.root), [], crate)

    def test_every_table_that_can_name_a_path_is_read(self):
        for n, body in enumerate((
            '[dev-dependencies]\ncore = { path = "../core" }\n',
            '[build-dependencies]\ncore = { path = "../core" }\n',
            "[target.'cfg(unix)'.dependencies]\ncore = { path = \"../core\" }\n",
            "[target.'cfg(windows)'.dev-dependencies.core]\npath = \"../core\"\n",
            '[workspace.dependencies]\ncore = { path = "../core" }\n',
            '[workspace]\nmembers = ["../core"]\n',
        )):
            self._crate(f"t{n}", body)
            self.assertEqual(cpc.path_crates_outside(f"t{n}", self.root), ["core"], body)

    def test_a_lib_or_bin_path_is_not_a_crate(self):
        self._crate("tool", '[lib]\npath = "src/lib.rs"\n[[bin]]\nname = "t"\npath = "../core/main.rs"\n')
        self.assertEqual(cpc.path_crates_outside("tool", self.root), [])

    def test_a_manifest_that_does_not_parse_binds_the_rule(self):
        self._crate("broken", "[dependencies\n")
        self.assertEqual(cpc.path_crates_outside("broken", self.root),
                         ["broken/Cargo.toml (does not parse)"])

    # -- the rule -----------------------------------------------------------

    def test_a_cache_that_keeps_our_own_crates_needs_the_touch(self):
        probs = self._problems(self._job("apps/app -> target"))
        self.assertEqual(len(probs), 1, probs)
        for needle in ("R13", "`j`", "`apps/app` takes `core`, `lib` by path",
                       ".github/scripts/touch-own-crates.sh"):
            self.assertIn(needle, probs[0])

    def test_the_touch_as_the_next_step_satisfies_it(self):
        self.assertEqual(self._problems(self._job(
            "apps/app -> target", after=f"- run: {self.TOUCH}")), [])

    def test_the_touch_must_be_the_very_next_step(self):
        # A release builds through an action, so "before the first cargo
        # command" cannot be read from the run blocks; "nothing in between"
        # can. Here a build sits between the restore and the touch.
        probs = self._problems(f"""
            j:
              steps:
                - uses: {self.CACHE}
                  with: {{workspaces: "apps/app -> target"}}
                - run: cargo check
                - run: {self.TOUCH}
        """)
        self.assertEqual(len(probs), 1, probs)

    def test_a_cache_restored_by_the_last_step_has_no_next_step(self):
        probs = self._problems(f"""
            j:
              steps:
                - uses: {self.CACHE}
                  with: {{workspaces: "apps/app -> target"}}
        """)
        self.assertEqual(len(probs), 1, probs)

    def test_a_cache_that_keeps_none_of_ours_is_left_alone(self):
        for workspaces in ("solo -> target", "core -> target", "nest -> target", ". -> target"):
            self.assertEqual(self._problems(self._job(workspaces)), [], workspaces)
        # no `workspaces:` at all is the repository root: nothing is outside it
        self.assertEqual(self._problems(f"""
            j:
              steps:
                - uses: {self.CACHE}
                - run: cargo test
        """), [])

    def test_every_workspace_line_is_read(self):
        probs = self._problems(f"""
            j:
              steps:
                - uses: {self.CACHE}
                  with:
                    workspaces: |
                      solo -> target
                      lib -> target
                - run: cargo test
        """)
        self.assertEqual(len(probs), 1, probs)
        self.assertIn("`lib` takes `core` by path", probs[0])

    def test_a_matrix_directory_is_expanded(self):
        template = "${{ matrix.crate }} -> target"
        probs = self._problems(self._job(
            template, matrix="strategy: {matrix: {crate: [core, lib, solo]}}"))
        self.assertEqual(len(probs), 1, probs)
        self.assertIn("`lib` takes `core` by path", probs[0])
        self.assertNotIn("`solo`", probs[0])
        self.assertEqual(self._problems(self._job(
            template, matrix="strategy: {matrix: {crate: [core, solo]}}")), [])
        # a value an `include` entry gives counts as well
        probs = self._problems(self._job(
            "apps/${{ matrix.name }} -> target",
            matrix="strategy: {matrix: {os: [linux], include: [{os: linux, name: app}]}}"))
        self.assertEqual(len(probs), 1, probs)

    def test_a_directory_it_cannot_resolve_binds_the_rule(self):
        for workspaces in ("${{ inputs.dir }} -> target", "${{ matrix.crate }} -> target"):
            probs = self._problems(self._job(workspaces))
            self.assertEqual(len(probs), 1, workspaces)
            self.assertIn("cannot resolve", probs[0])

    def test_a_cached_target_directory_holds_everything(self):
        def job(paths: str, action: str = "actions/cache@v6", after: str = "") -> str:
            return f"""
                j:
                  steps:
                    - uses: {action}
                      with:
                        path: |
                          {paths}
                        key: k
                    {after}
                    - run: cargo +nightly fuzz build
            """
        for paths in ("fuzz/target", "target", "~/.cargo/registry\n                          fuzz/target/",
                      "desktop/src-tauri/target/debug/deps", "target/**"):
            probs = self._problems(job(paths))
            self.assertEqual(len(probs), 1, paths)
            self.assertIn("a cargo target directory", probs[0])
        self.assertEqual(len(self._problems(job("fuzz/target", "actions/cache/restore@v6"))), 1)
        self.assertEqual(self._problems(job("fuzz/target", after=f"- run: {self.TOUCH}")), [])
        # a registry, a tool's binary, a name that only starts with the word,
        # a line that takes a directory OUT of the cache, and a save alone
        for paths in ("~/.cargo/registry", "~/.cargo/bin/cargo-fuzz", "desktop/target-notes",
                      "~/.cargo/registry\n                          !fuzz/target"):
            self.assertEqual(self._problems(job(paths)), [], paths)
        self.assertEqual(self._problems(job("fuzz/target", "actions/cache/save@v6")), [])

    def test_a_cache_told_to_keep_the_workspace_crates_holds_them(self):
        for value in ("true", "'true'", "True"):
            probs = self._problems(f"""
                j:
                  steps:
                    - uses: {self.CACHE}
                      with:
                        workspaces: solo -> target
                        cache-workspace-crates: {value}
                    - run: cargo test
            """)
            self.assertEqual(len(probs), 1, value)
            self.assertIn("cache-workspace-crates", probs[0])
        self.assertEqual(self._problems(f"""
            j:
              steps:
                - uses: {self.CACHE}
                  with: {{workspaces: "solo -> target", cache-workspace-crates: "false"}}
                - run: cargo test
        """), [])

    # -- the repository -----------------------------------------------------

    def _real_jobs(self, name: str) -> dict:
        with open(os.path.join(cpc.WORKFLOWS_DIR, name), encoding="utf-8") as f:
            return yaml.safe_load(f)["jobs"]

    def test_the_rule_binds_the_job_that_raced(self):
        # desktop-hub-core.yml's src-tauri job, 2026-11-25: its `cargo test`
        # linked the hub-io main's run had compiled 13 seconds after this
        # job's checkout. If the rule stops seeing that job (a renamed input,
        # a moved crate), it has stopped guarding anything.
        spec = self._real_jobs("desktop-hub-core.yml")["tauri-crate-check"]
        whys = [cpc.own_crates_in_cache(step, spec) for step in spec["steps"]]
        bound = [w for w in whys if w]
        self.assertEqual(len(bound), 1, whys)
        for crate in ("`desktop/hub-core`", "`desktop/hub-io`", "`desktop/flash-engine`"):
            self.assertIn(crate, bound[0])
        after = spec["steps"][whys.index(bound[0]) + 1]
        self.assertIn(cpc.TOUCH_OWN_CRATES, after["run"])

    def test_the_rule_binds_both_releases_and_the_fuzz_build(self):
        for name, job in (("desktop-flasher-release.yml", "build"),
                          ("desktop-release.yml", "build"),
                          ("desktop-lab-check.yml", "lab-crate-check"),
                          ("fuzz.yml", "seeds"), ("fuzz.yml", "hunt")):
            spec = self._real_jobs(name)[job]
            self.assertTrue(any(cpc.own_crates_in_cache(s, spec) for s in spec["steps"]),
                            f"{name}:{job}")

    def test_the_script_the_rule_names_exists(self):
        self.assertTrue(os.path.isfile(os.path.join(cpc.REPO_ROOT, cpc.TOUCH_OWN_CRATES)))

    def test_a_manifest_edit_runs_the_workflow_that_runs_this_rule(self):
        # The rule reads manifests. A path dependency added from outside a
        # cached crate's directory binds that crate's job, and has to fail on
        # the pull request that adds it (CI.md: a filtered test lists every
        # file it reads outside its own trees).
        with open(os.path.join(cpc.WORKFLOWS_DIR, "workflows-lint.yml"), encoding="utf-8") as f:
            wf = yaml.safe_load(f)
        triggers = wf.get("on", wf.get(True, {}))  # PyYAML reads a bare `on` as True
        for event in ("push", "pull_request"):
            self.assertIn("**/Cargo.toml", triggers[event]["paths"], event)

    def test_check_workflow_runs_the_rule(self):
        probs = _problems("""
            on: {workflow_dispatch: {}}
            permissions: {contents: read}
            jobs:
              j:
                runs-on: ubuntu-latest
                timeout-minutes: 5
                steps:
                  - uses: actions/checkout@v7
                  - uses: actions/cache@v6
                    with: {path: fuzz/target, key: k}
                  - run: cargo build
        """)
        self.assertTrue(any("R13" in p and "`j`" in p for p in probs), probs)


class CIMdNamesEveryRule(unittest.TestCase):
    """.github/CI.md's rule table is where a contributor reads the rules; the
    checker's module docstring is where the rules are enforced. R11 lived only
    in the second for a month (sweep CI23), so a rule the checker names with
    no table row, a row for a rule the checker does not name, or a table out
    of numeric order (R10 sat above R9) fails here."""

    DOC_RULE_RE = cpc.re.compile(r"^  (R\d+)\s", cpc.re.MULTILINE)
    ROW_RE = cpc.re.compile(r"^\| (R\d+) \|", cpc.re.MULTILINE)

    def _rows(self) -> list[str]:
        with open(os.path.join(cpc.REPO_ROOT, ".github", "CI.md"),
                  encoding="utf-8") as f:
            return self.ROW_RE.findall(f.read())

    def test_the_docstring_reading_sees_the_rules(self):
        # Guards the reading itself: an indentation change that hid every
        # rule from DOC_RULE_RE would make the comparison below vacuous.
        rules = self.DOC_RULE_RE.findall(cpc.__doc__ or "")
        self.assertEqual(rules[:3], ["R1", "R2", "R3"], rules)
        self.assertGreaterEqual(len(rules), 11, rules)

    def test_every_rule_the_checker_names_has_a_row(self):
        rules = self.DOC_RULE_RE.findall(cpc.__doc__ or "")
        rows = self._rows()
        missing = [r for r in rules if r not in rows]
        self.assertEqual(missing, [], "rules ci_policy_check.py's docstring "
                         "names with no row in .github/CI.md's table")
        extra = [r for r in rows if r not in rules]
        self.assertEqual(extra, [], "CI.md rows for rules the checker's "
                         "docstring does not name")
        self.assertEqual(len(rows), len(set(rows)), f"a rule has two rows: {rows}")

    def test_the_table_is_in_rule_order(self):
        rows = self._rows()
        self.assertEqual(rows, sorted(rows, key=lambda r: int(r[1:])),
                         "CI.md's rule table is out of numeric order")


if __name__ == "__main__":
    unittest.main()
