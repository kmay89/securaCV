#!/usr/bin/env python3
"""Tests for firmware/scripts/sketch_copies.py, which holds every shared file
the canary-wap sketch carries to its source. Each case edits a scratch copy of
the trees, so nothing in the checkout is touched.

Run:  python3 -m unittest discover -s scripts/tests -p 'test_sketch_copies.py'
"""

from __future__ import annotations

import importlib.util
import shutil
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]

_spec = importlib.util.spec_from_file_location(
    "sketch_copies", REPO / "firmware/scripts/sketch_copies.py")
sc = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(sc)


class SketchCopies(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="sketch-copies-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for tree in (*sc.SHARED_ROOTS, sc.SKETCH, sc.DISPLAY_SKETCH):
            shutil.copytree(REPO / tree, self.root / tree,
                            ignore=shutil.ignore_patterns(".pio", "build", "secrets.h"))
        self.sketch = self.root / sc.SKETCH

    def assert_one_problem(self, *words: str) -> None:
        found = sc.problems(self.root)
        self.assertEqual(len(found), 1, found)
        for word in words:
            self.assertIn(word, found[0])

    def test_the_committed_tree_is_clean(self) -> None:
        self.assertEqual(sc.problems(self.root), [])

    def test_every_copy_is_held_against_an_edit(self) -> None:
        for source, copy in sc.pairs(self.root):
            path = self.root / copy
            before = path.read_bytes()
            path.write_bytes(before + b"// drift\n")
            self.assertEqual(len(sc.compare(self.root, source, copy)), 1, copy)
            path.write_bytes(before)

    def test_a_missing_copy_fails_and_write_restores_it(self) -> None:
        (self.sketch / "host_guard.h").unlink()
        self.assert_one_problem("host_guard.h is missing")
        self.assertEqual(sc.write(self.root), [f"{sc.SKETCH}/host_guard.h"])
        self.assertEqual(sc.problems(self.root), [])

    def test_a_source_edit_reaches_every_copy_through_write(self) -> None:
        source = self.root / sc.OTA / "securacv_ota.cpp"
        source.write_bytes(source.read_bytes() + b"// fix\n")
        self.assertEqual(len(sc.problems(self.root)), 2)
        self.assertEqual(len(sc.write(self.root)), 2)
        self.assertEqual(sc.problems(self.root), [])

    def test_a_deleted_source_is_named(self) -> None:
        (self.root / "firmware/common/time/tz_rule.h").unlink()
        self.assert_one_problem("tz_rule.h", "does not exist")

    def test_a_new_csi_file_must_be_staged(self) -> None:
        (self.root / sc.CSI / "csi_new.h").write_text("#pragma once\n")
        self.assert_one_problem("csi_new.h is missing")

    def test_a_copy_whose_csi_source_is_gone_is_stale(self) -> None:
        (self.sketch / "meta_retired.h").write_text("#pragma once\n")
        self.assert_one_problem("meta_retired.h has no source")

    def test_a_shared_file_staged_on_no_list_fails(self) -> None:
        name = "spi_helper.h"
        (self.root / "firmware/common/io" / name).write_text("#pragma once\n")
        (self.sketch / name).write_text("#pragma once\n")
        self.assert_one_problem(name, "no row")

    def test_write_never_touches_an_adapted_file(self) -> None:
        before = {name: (self.sketch / name).read_bytes() for name in sc.ADAPTED}
        for _, copy in sc.pairs(self.root):
            self.assertNotIn(Path(copy).name, sc.ADAPTED)
        sc.write(self.root)
        self.assertEqual(before, {n: (self.sketch / n).read_bytes() for n in sc.ADAPTED})


if __name__ == "__main__":
    unittest.main()
