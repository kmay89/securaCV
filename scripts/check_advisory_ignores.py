#!/usr/bin/env python3
"""One advisory policy, two files: .cargo/audit.toml (cargo-audit, the CI gate)
and deny.toml (a local `cargo deny check`) must ignore the same advisories.
Run from audit.yml; exits 1 naming what differs.

An ignore entry silences its advisory for every version of the crate, in
every lockfile cargo-audit reads. An entry that exists only because one
locked copy is compiled into nothing is held to that copy here (SCOPED):

  * every OTHER version of the crate, in every tracked Cargo.lock, must be a
    patched one, so the entry cannot come to hide a copy that is built;
  * the named copy must still be in its lockfile, so the entry cannot
    outlive its reason;
  * `--built DIR` asks cargo whether any target of the crate in DIR compiles
    the copy (`cargo tree --locked --all-features --target all -i`). That is
    the claim the entry rests on. It runs where that crate's dependencies
    are fetched anyway: desktop-hub-core.yml, for the Flasher.
"""
from __future__ import annotations

import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# advisory -> the crate it names, the versions that carry its fix (RustSec's
# `patched` list, as `cargo audit` prints it), and the one locked copy the
# ignore entry is for: {directory of the Cargo.lock: version}.
SCOPED = {
    "RUSTSEC-2026-0724": {
        "crate": "zbus",
        "patched_text": "^5.19.1 or >=6.9.0",
        "patched": lambda v: (5, 19, 1) <= v < (6, 0, 0) or v >= (6, 9, 0),
        "unbuilt": {"desktop/src-tauri": "4.4.0"},
    },
}


def ignores(rel: str) -> set[str]:
    doc = tomllib.loads((ROOT / rel).read_text(encoding="utf-8"))
    return {e["id"] if isinstance(e, dict) else e for e in doc.get("advisories", {}).get("ignore", [])}


def version_tuple(version: str) -> tuple[int, ...] | None:
    """`5.19.1` -> (5, 19, 1); build metadata is dropped. None for a
    pre-release, which no patched range here matches: `5.19.1-rc.1` comes
    before 5.19.1, and a range written without a pre-release tag (`^5.19.1`,
    `>=6.9.0`) takes none in the semver matching RustSec's `patched` uses,
    not even `6.10.0-rc.1`."""
    core, dash, _ = version.split("+")[0].partition("-")
    return None if dash else tuple(int(part) for part in core.split("."))


def is_patched(scope: dict, version: str) -> bool:
    numbers = version_tuple(version)
    return numbers is not None and scope["patched"](numbers)


def locked_versions(lock_text: str, crate: str) -> list[str]:
    return [p["version"] for p in tomllib.loads(lock_text).get("package", []) if p["name"] == crate]


def tracked_lockfiles() -> dict[str, str]:
    """{directory: Cargo.lock text} for every lockfile git tracks."""
    out = subprocess.run(["git", "-C", str(ROOT), "ls-files", "--", "Cargo.lock", "*/Cargo.lock"],
                         capture_output=True, text=True, check=True).stdout.split()
    return {str(Path(rel).parent.as_posix()): (ROOT / rel).read_text(encoding="utf-8") for rel in out}


def scope_problems(ignored: set[str], locks: dict[str, str], scoped: dict = SCOPED) -> list[str]:
    """What is wrong with the scoped entries, given the ignore list and the
    lockfiles ({directory: text}). Empty when every entry is what it says."""
    problems = []
    for advisory, scope in scoped.items():
        crate, unbuilt = scope["crate"], scope["unbuilt"]
        named = ", ".join(f"{crate} {v} in {d}" for d, v in sorted(unbuilt.items()))
        if advisory not in ignored:
            problems.append(f"{advisory} is scoped in scripts/check_advisory_ignores.py but no longer "
                            f"ignored: remove its SCOPED entry too.")
            continue
        for directory, text in sorted(locks.items()):
            for version in locked_versions(text, crate):
                if unbuilt.get(directory) == version:
                    continue
                if not is_patched(scope, version):
                    problems.append(
                        f"{directory}/Cargo.lock holds {crate} {version}, which {advisory} names "
                        f"(patched: {scope['patched_text']}). The ignore entry is for {named} only "
                        f"and would hide this one: take the bump.")
        for directory, version in sorted(unbuilt.items()):
            if directory not in locks:
                problems.append(f"{advisory}: no tracked {directory}/Cargo.lock to hold {crate} {version}.")
            elif version not in locked_versions(locks[directory], crate):
                problems.append(
                    f"{directory}/Cargo.lock no longer holds {crate} {version}, the copy {advisory} is "
                    f"ignored for. The entry has no reason left: drop it from .cargo/audit.toml, "
                    f"deny.toml and SCOPED, and say so in SECURITY.md.")
    return problems


def built_problems(directory: str, scoped: dict = SCOPED, run=subprocess.run) -> list[str]:
    """Ask cargo whether the crate in `directory` compiles a copy an ignore
    entry calls unbuilt: on any target, through any kind of edge, with every
    feature of that crate on."""
    problems = []
    for advisory, scope in scoped.items():
        version = scope["unbuilt"].get(directory)
        if version is None:
            continue
        spec = f"{scope['crate']}@{version}"
        done = run(["cargo", "tree", "--locked", "--all-features", "--target", "all", "-i", spec],
                   cwd=ROOT / directory, capture_output=True, text=True)
        if done.returncode != 0:
            problems.append(f"{directory}: `cargo tree -i {spec}` failed, so nothing says {spec} is "
                            f"unbuilt ({advisory}):\n{done.stderr.strip()}")
        elif done.stdout.strip():
            problems.append(
                f"{directory}: cargo compiles {spec}, the copy {advisory} is ignored for because "
                f"nothing built it. The ignore entry is no longer true: remove what pulled it in, or "
                f"drop the entry and take the advisory.\n{done.stdout.strip()}")
        else:
            print(f"{directory}: no target compiles {spec} ({advisory}'s ignored copy)")
    return problems


def main(argv: list[str]) -> int:
    if argv[:1] == ["--built"] and len(argv) == 2:
        if not any(argv[1] in scope["unbuilt"] for scope in SCOPED.values()):
            print(f"no scoped ignore entry names a copy in {argv[1]}", file=sys.stderr)
            return 2
        problems = built_problems(argv[1])
    elif not argv:
        audit, deny = ignores(".cargo/audit.toml"), ignores("deny.toml")
        if audit != deny:
            print(f"advisory ignore lists differ: only in .cargo/audit.toml {sorted(audit - deny)}, "
                  f"only in deny.toml {sorted(deny - audit)}. Move them together.", file=sys.stderr)
            return 1
        print(f"advisory ignore lists agree: {sorted(audit)}")
        locks = tracked_lockfiles()
        problems = scope_problems(audit, locks)
        if not problems:
            for advisory, scope in SCOPED.items():
                print(f"{advisory} is ignored for "
                      + ", ".join(f"{scope['crate']} {v} in {d}" for d, v in sorted(scope["unbuilt"].items()))
                      + f" only: every other {scope['crate']} in {len(locks)} lockfiles is patched")
    else:
        print(__doc__, file=sys.stderr)
        return 2
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
