#!/usr/bin/env python3
"""Tests for touch-own-crates.sh, the step that follows a cargo cache restore.

Run:  python3 -m unittest discover -s .github/scripts -p 'test_*.py' -v

Cargo judges a path crate by file times, so a build cache another run saved
after this job's checkout holds builds newer than the checkout's sources, and
cargo links that run's code (RELEASE_LESSONS 2026-12-04). The script gives
every tracked Rust source and manifest the time of the moment it runs.

What can rot, and which test catches it:
  * it stops reaching a source (a pathspec typo)       -> "every tracked ..."
  * it starts touching build output or other files     -> "... and nothing else"
  * it depends on where it is called from              -> the same test, run
                                                          from another directory
  * it reports success on a tree it found nothing in   -> "refuses an empty tree"
  * the remedy stops working on the cargo in use       -> "cargo then builds the
                                                          checkout" (needs cargo;
                                                          skipped without it)

Which jobs must run it, and where in the job, is CI.md R13
(test_ci_policy_check.py).
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "touch-own-crates.sh")
LONG_AGO = 946684800  # 2000-01-01: older than any build


def write(root: str, rel: str, text: str = "") -> str:
    path = os.path.join(root, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    return path


def git(root: str, *args: str) -> None:
    subprocess.run(["git", "-C", root, *args], check=True, capture_output=True)


class Tree:
    """A checkout with the script at the place the workflows call it from."""

    def __init__(self, files: dict[str, str], untracked: dict[str, str] | None = None):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = os.path.join(self._tmp.name, "repo")
        os.makedirs(self.root)
        git(self.root, "init", "-q")
        shutil.copy(SCRIPT, write(self.root, ".github/scripts/touch-own-crates.sh"))
        for rel, text in files.items():
            write(self.root, rel, text)
        git(self.root, "add", "-A")
        for rel, text in (untracked or {}).items():
            write(self.root, rel, text)

    def age(self) -> None:
        """Every file as old as a checkout that happened long before any build."""
        for folder, _dirs, names in os.walk(self.root):
            if (os.sep + ".git" + os.sep) in (folder + os.sep):
                continue
            for name in names:
                os.utime(os.path.join(folder, name), (LONG_AGO, LONG_AGO))

    def run(self, cwd: str | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["bash", os.path.join(self.root, ".github/scripts/touch-own-crates.sh")],
            cwd=cwd or self.root, capture_output=True, text=True)

    def mtime(self, rel: str) -> float:
        return os.stat(os.path.join(self.root, rel)).st_mtime

    def close(self) -> None:
        self._tmp.cleanup()


class TouchOwnCrates(unittest.TestCase):
    def test_every_tracked_rust_source_and_manifest_moves_and_nothing_else(self):
        tree = Tree(
            {
                "Cargo.toml": "[package]\n",
                "src/lib.rs": "",
                "build.rs": "",
                "desktop/hub-io/Cargo.toml": "[package]\n",
                "desktop/hub-io/src/xz.rs": "",
                "desktop/hub-io/tests/it.rs": "",
                "README.md": "",
                "desktop/hub-io/Cargo.lock": "",
                "desktop/hub-io/src/table.json": "{}",
                "tools/notCargo.toml": "",
            },
            untracked={
                # what a cache restore puts back: never a tracked file
                "desktop/src-tauri/target/debug/build/app/out/generated.rs": "",
                "desktop/src-tauri/target/debug/deps/libhub_io.rlib": "",
            },
        )
        self.addCleanup(tree.close)
        tree.age()
        before = time.time()
        # From somewhere else: a job's default working directory is often a
        # crate's own, and the script must still find the checkout.
        done = tree.run(cwd=tempfile.gettempdir())
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("touched 6 tracked Rust sources and manifests", done.stdout)
        for rel in ("Cargo.toml", "src/lib.rs", "build.rs", "desktop/hub-io/Cargo.toml",
                    "desktop/hub-io/src/xz.rs", "desktop/hub-io/tests/it.rs"):
            # two seconds of slack for a filesystem that keeps whole seconds
            self.assertGreaterEqual(tree.mtime(rel), before - 2, rel)
        for rel in ("README.md", "desktop/hub-io/Cargo.lock", "desktop/hub-io/src/table.json",
                    "tools/notCargo.toml",
                    "desktop/src-tauri/target/debug/build/app/out/generated.rs",
                    "desktop/src-tauri/target/debug/deps/libhub_io.rlib"):
            self.assertEqual(tree.mtime(rel), LONG_AGO, rel)

    def test_it_refuses_an_empty_tree(self):
        # A step that says "touched 0" and passes would leave the race open
        # and look like the remedy.
        tree = Tree({"README.md": "", "tools/gen.py": ""})
        self.addCleanup(tree.close)
        done = tree.run()
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("no tracked Rust source", done.stdout)

    @unittest.skipUnless(shutil.which("cargo"), "no cargo on this machine")
    def test_cargo_then_builds_the_checkout_and_not_the_cache(self):
        """The 2026-11-25 failure on two small crates, then the remedy.

        `app` takes `plib` by path from outside its own directory. A first
        build stands for the run that saved the cache (plib as main had it).
        The checkout under test changes plib and calls what it added, with
        file times BEFORE that build, as a job that checked out a moment
        earlier has. Only the last step is asserted: cargo's freshness rule is
        cargo's to change, and the day it stops reading file times the middle
        of this test says so and R13 can go.
        """
        tree = Tree({
            "plib/Cargo.toml": '[workspace]\n[package]\nname = "plib"\nversion = "0.1.0"\nedition = "2021"\n',
            "plib/src/lib.rs": 'pub fn who() -> &\'static str { "main" }\n',
            "app/Cargo.toml": ('[workspace]\n[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n'
                               '[dependencies]\nplib = { path = "../plib" }\n'),
            "app/src/main.rs": 'fn main() { println!("{}", plib::who()); }\n',
        })
        self.addCleanup(tree.close)
        app = os.path.join(tree.root, "app")
        env = {**os.environ, "CARGO_TERM_COLOR": "never", "CARGO_NET_OFFLINE": "true"}
        for elsewhere in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"):
            env.pop(elsewhere, None)  # the build must land beside the crate

        def cargo(*args: str) -> subprocess.CompletedProcess:
            return subprocess.run(["cargo", *args], cwd=app, env=env,
                                  capture_output=True, text=True)

        first = cargo("build")
        self.assertEqual(first.returncode, 0, first.stderr)
        # rust-cache drops the builds of the crates inside the cached
        # directory before it saves, and keeps the path crate outside it.
        self.assertEqual(cargo("clean", "-p", "app").returncode, 0)

        write(tree.root, "plib/src/lib.rs",
              'pub fn who() -> &\'static str { "pull request" }\npub fn added() -> u8 { 1 }\n')
        write(tree.root, "app/src/main.rs",
              'fn main() { println!("{} {}", plib::who(), plib::added()); }\n')
        for rel in ("plib/Cargo.toml", "plib/src/lib.rs", "app/Cargo.toml", "app/src/main.rs"):
            os.utime(os.path.join(tree.root, rel), (LONG_AGO, LONG_AGO))

        raced = cargo("build")
        if raced.returncode == 0:
            sys.stderr.write(
                "\nnote: cargo rebuilt the path crate without the touch. Its freshness rule "
                "no longer reads file times alone; CI.md R13 may be retired.\n")
        else:
            self.assertIn("added", raced.stderr)
            self.assertNotIn("Compiling plib", raced.stderr,
                             "cargo did rebuild plib and failed for another reason")

        done = tree.run()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        fixed = cargo("build")
        self.assertEqual(fixed.returncode, 0, fixed.stderr)
        self.assertIn("Compiling plib", fixed.stderr)
        ran = subprocess.run([os.path.join(app, "target", "debug", "app")],
                             capture_output=True, text=True)
        self.assertEqual(ran.stdout.strip(), "pull request 1")


if __name__ == "__main__":
    unittest.main()
