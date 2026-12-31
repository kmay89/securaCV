"""scripts/check_advisory_ignores.py holds the two advisory ignore lists equal.

Discovered by lint.yml's `unittest discover -s scripts/tests`.
"""
from __future__ import annotations

import contextlib
import importlib.util
import io
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "check_advisory_ignores.py"
spec = importlib.util.spec_from_file_location("check_advisory_ignores", SCRIPT)
cai = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cai)  # type: ignore[union-attr]


class IgnoreLists(unittest.TestCase):
    def run_on(self, audit: str, deny: str) -> tuple[int, str]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".cargo").mkdir()
            (root / ".cargo" / "audit.toml").write_text(f"[advisories]\nignore = {audit}\n")
            (root / "deny.toml").write_text(f"[advisories]\nignore = {deny}\n")
            err = io.StringIO()
            with mock.patch.object(cai, "ROOT", root), contextlib.redirect_stderr(err), \
                    contextlib.redirect_stdout(io.StringIO()):
                return cai.main(), err.getvalue()

    def test_the_committed_lists_agree(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(cai.main(), 0)

    def test_equal_lists_pass_in_either_form(self):
        self.assertEqual(self.run_on('["A", "B"]', '["B", { id = "A", reason = "x" }]'), (0, ""))

    def test_an_entry_in_one_list_only_is_named(self):
        for audit, deny in (('["A", "B"]', '["A"]'), ('["A"]', '["A", "B"]')):
            with self.subTest(audit=audit):
                code, err = self.run_on(audit, deny)
                self.assertEqual(code, 1)
                self.assertIn("['B']", err)
