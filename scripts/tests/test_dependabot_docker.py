#!/usr/bin/env python3
"""Every Dockerfile's directory has a Dependabot docker entry.

The base images are pinned by digest, and a digest pin only stays fresh if
something proposes the next one. Dependabot's docker ecosystem reads the
Dockerfiles in the one directory an entry names, so a Dockerfile in a
directory with no entry keeps its digest until a person notices: the Home
Assistant app's and the backoffice's did. This holds the list to the tree.

It also holds the one thing an entry leaves out. The Home Assistant app
builds on plain Alpine and runs on Home Assistant's own base images, and its
four bases are one Alpine release (privacy_witness_kernel/tests/
test_base_image_pins.py). Dependabot proposes each image by itself, and
Home Assistant publishes its bases for a new Alpine after Alpine does, so a
newer Alpine for the two plain stages alone cannot pass (#1979, #2068). The
app's entry leaves that one move out, and the classes below keep it to that:
the release of the plain Alpine stages, in a directory that pairs them with
Home Assistant's bases, and nothing else anywhere.

What Dependabot does with the rule is seen only on its own runs. This file
reads the configuration; it does not run Dependabot.

Discovered by lint.yml's `unittest discover -s scripts/tests`.
"""
from __future__ import annotations

import re
import subprocess
import unittest
from fnmatch import fnmatchcase
from pathlib import Path, PurePosixPath

import yaml

REPO = Path(__file__).resolve().parents[2]

# The two names Dependabot gives the app's bases, as its pull requests spell
# them: "bump library/alpine from 3.24 to 3.25" (#2068) and "bump
# home-assistant/amd64-base from ... to ..." (#2002).
PLAIN_ALPINE = "library/alpine"
HOME_ASSISTANT_BASE = "home-assistant/*-base"
# An Alpine release is a tag of two numbers (3.24), so a change of release is
# one of these two; a new digest of the same tag is neither.
RELEASE_MOVE = ["version-update:semver-major", "version-update:semver-minor"]

_FROM = re.compile(
    r"^[ \t]*FROM[ \t]+(?:--\S+[ \t]+)*(?P<ref>\S+)(?:[ \t]+AS[ \t]+(?P<stage>\S+))?",
    re.M | re.I,
)


def dockerfiles() -> dict[str, list[str]]:
    """Dependabot directory -> the tracked Dockerfiles in it."""
    out = subprocess.run(["git", "ls-files"], cwd=REPO, check=True, capture_output=True, text=True).stdout
    found: dict[str, list[str]] = {}
    for line in out.splitlines():
        path = PurePosixPath(line)
        name = path.name
        if name == "Dockerfile" or name.startswith("Dockerfile.") or name.endswith(".Dockerfile"):
            parent = path.parent.as_posix()
            found.setdefault("/" if parent == "." else "/" + parent, []).append(line)
    return found


def dockerfile_dirs() -> set[str]:
    return set(dockerfiles())


def registry_images(text: str) -> list[str]:
    """The images a Dockerfile takes from a registry, one per FROM line that
    names one, as Dependabot names them: the reference without its tag and
    digest and without the registry's host. A FROM that names an earlier
    stage, or is assembled from a build argument, names no image."""
    refs = [(m.group("ref"), m.group("stage")) for m in _FROM.finditer(text)]
    stages = {stage for _, stage in refs if stage}
    names = []
    for ref, _ in refs:
        if ref in stages or "$" in ref or ref == "scratch":
            continue
        image = ref.split("@", 1)[0]
        if ":" in image.rsplit("/", 1)[-1]:
            image = image.rsplit(":", 1)[0]
        host, slash, rest = image.partition("/")
        if slash and ("." in host or ":" in host or host == "localhost"):
            image = rest
        names.append(image)
    return names


class DockerEntries(unittest.TestCase):
    def test_each_dockerfile_directory_is_watched(self):
        doc = yaml.safe_load((REPO / ".github" / "dependabot.yml").read_text(encoding="utf-8"))
        entries = [u for u in doc["updates"] if u["package-ecosystem"] == "docker"]
        watched = {u["directory"] for u in entries}
        have = dockerfile_dirs()
        self.assertGreaterEqual(len(have), 4, "the Dockerfile listing came back short")
        self.assertEqual(have - watched, set(), "Dockerfile directories with no Dependabot docker entry")
        self.assertEqual(watched - have, set(), "Dependabot docker entries for directories with no Dockerfile")
        self.assertEqual(len(watched), len(entries), "a directory is listed twice")
        for u in entries:
            with self.subTest(directory=u["directory"]):
                self.assertEqual(u["schedule"], {"interval": "weekly"})
                self.assertEqual(u["commit-message"], {"prefix": "deps(docker)"})


class ImageNames(unittest.TestCase):
    def test_a_from_line_is_read_the_way_dependabot_names_it(self):
        digest = "@sha256:" + "0" * 64
        text = "\n".join([
            f"FROM ghcr.io/home-assistant/amd64-base:3.24{digest} AS runtime-amd64",
            f"FROM docker.io/library/alpine:3.24{digest} AS chef",
            "FROM chef AS planner",
            f"FROM rust:1.100-slim-bookworm{digest} AS build",
            "FROM --platform=$BUILDPLATFORM node:26-slim",
            "from registry.example:5000/team/app:1.2 as last",
            "FROM debian",
            "FROM scratch",
            "FROM runtime-${TARGETARCH}",
            "# FROM docker.io/library/alpine:3.25 in a comment is not a stage",
            "RUN echo FROM docker.io/library/alpine:3.25",
        ])
        self.assertEqual(
            registry_images(text),
            ["home-assistant/amd64-base", "library/alpine", "rust", "node", "team/app", "debian"],
        )


class WhatAnEntryLeavesOut(unittest.TestCase):
    def setUp(self):
        doc = yaml.safe_load((REPO / ".github" / "dependabot.yml").read_text(encoding="utf-8"))
        self.entries = {u["directory"]: u for u in doc["updates"] if u["package-ecosystem"] == "docker"}
        self.images = {
            directory: [name for path in paths for name in registry_images((REPO / path).read_text(encoding="utf-8"))]
            for directory, paths in dockerfiles().items()
        }
        # The directories whose Dockerfile pairs plain Alpine stages with
        # Home Assistant's bases: where a release move of the first alone
        # cannot pass.
        self.paired = {
            directory
            for directory, names in self.images.items()
            if PLAIN_ALPINE in names and any(fnmatchcase(name, HOME_ASSISTANT_BASE) for name in names)
        }

    def test_every_dockerfile_was_read(self):
        self.assertEqual(set(self.images), set(self.entries))
        for directory, names in self.images.items():
            with self.subTest(directory=directory):
                self.assertTrue(names, "no FROM line names an image: the reader found nothing to hold the rule to")

    def test_the_app_is_the_one_directory_with_the_pairing(self):
        # A second such Dockerfile gets the same rule; the app's leaving the
        # pairing takes the rule away. Either is an edit here, with its reason.
        self.assertEqual(self.paired, {"/privacy_witness_kernel"})
        names = self.images["/privacy_witness_kernel"]
        self.assertEqual(names.count(PLAIN_ALPINE), 2)
        self.assertEqual(
            sorted(name for name in names if name != PLAIN_ALPINE),
            ["home-assistant/aarch64-base", "home-assistant/amd64-base"],
        )

    def test_only_the_release_of_the_plain_alpine_stages_is_left_out_there(self):
        for directory in sorted(self.paired):
            with self.subTest(directory=directory):
                ignore = self.entries[directory].get("ignore")
                self.assertIsInstance(ignore, list, "the release move of the plain Alpine stages is proposed alone")
                # One rule: a second one would name something else, and the
                # Home Assistant bases stay proposed, since a proposal for
                # them is what says the next release's bases exist.
                self.assertEqual(len(ignore), 1, ignore)
                (rule,) = ignore
                # Exactly these two keys: no `versions`, and never the name
                # alone, which would leave out the digests as well.
                self.assertEqual(sorted(rule), ["dependency-name", "update-types"])
                self.assertEqual(rule["dependency-name"], PLAIN_ALPINE)
                self.assertEqual(sorted(rule["update-types"]), RELEASE_MOVE)

    def test_no_other_entry_leaves_anything_out(self):
        for directory, entry in self.entries.items():
            if directory in self.paired:
                continue
            with self.subTest(directory=directory):
                self.assertNotIn("ignore", entry, "an update is left out with no pairing that explains it")


if __name__ == "__main__":
    unittest.main()
