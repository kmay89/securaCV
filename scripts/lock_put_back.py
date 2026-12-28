#!/usr/bin/env python3
"""Keep what a `cargo update` was asked for, and put back what it was not.

`cargo update -p <crate> --precise <version>` may also point other packages'
edges at a different release the lockfile already holds: a crate that accepts
two majors (`syn = ">=2, <4"`), or a range of `windows-sys`, has more than one
valid edge, and cargo chooses again (.github/RELEASE_LESSONS.md, 2026-12-12).
The lockfile it writes is valid. It is also a change to which release some
unrelated crate compiles against, inside a commit that says it bumped
something else.

This reads a lockfile as it was (`--base`, a git revision, default HEAD) and
as cargo left it (the working tree), and writes cargo's lockfile with one
difference: a package that is in both keeps each edge it had, as long as the
package that edge named is still in the lockfile. Everything else is cargo's:
new packages, removed packages, a package whose own release changed, an edge
whose target is gone, an edge for a crate the package did not depend on
before. A package nothing names any more after that is dropped, as cargo
would drop it.

    cd desktop/src-tauri && cargo update -p zbus@5.18.0 --precise 5.19.1
    cd ../.. && python3 scripts/lock_put_back.py desktop/src-tauri/Cargo.lock

    python3 scripts/lock_put_back.py --check <lockfile>...   # report, write nothing

It then asks cargo (`cargo metadata --locked`) whether it accepts the result,
and puts cargo's own lockfile back if it does not: this never leaves a
lockfile cargo would refuse. `--no-cargo` skips that question.

What it cannot know is intent. An edge moved on purpose between two releases
that both stay in the lockfile looks the same as one cargo re-chose; every
edge put back is printed, so read the list.

Before it changes anything it writes every package entry of both lockfiles
back out from its own reading of them and compares bytes. A lockfile format it
does not reproduce exactly is refused (exit 2), never rewritten.

Exit 0: nothing to put back, or put back and accepted. Exit 1: `--check`
found edges, or cargo refused the result. Exit 2: usage, or a lockfile this
does not reproduce.
"""
from __future__ import annotations

import argparse
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

PACKAGE = "[[package]]"
DEPS = re.compile(r'^dependencies = \[\n((?: "[^"\n]*",\n)*)\]\n', re.M)
FIELD = r'^{} = "([^"\n]*)"$'

# (name, version, source); source is None for a path package.
Key = tuple[str, str, str | None]


class Unreadable(Exception):
    """A lockfile this tool does not reproduce byte for byte."""


@dataclass
class Package:
    text: str  # the entry as written, without the blank line after it
    key: Key
    deps: list[str] | None  # the edges as written; None when there is no list
    targets: list[Key] = field(default_factory=list)

    @property
    def label(self) -> str:
        return f"{self.key[0]} {self.key[1]}"


@dataclass
class Lock:
    head: str  # everything before the first package entry
    packages: list[Package]
    tail: str  # after the last entry: nothing, or a blank line and more sections

    def keys(self) -> set[Key]:
        return {p.key for p in self.packages}


def join(head: str, entries: list[str], tail: str) -> str:
    """A lockfile from its parts: entries one blank line apart."""
    return head + "\n".join(entries) + tail


def _field(entry: str, name: str) -> str | None:
    found = re.search(FIELD.format(name), entry, re.M)
    return found.group(1) if found else None


def split(text: str) -> tuple[str, list[str], str]:
    """Head, package entries and tail, which `join` gives `text` back from."""
    lines = text.splitlines(keepends=True)
    starts = [i for i, line in enumerate(lines) if line.rstrip("\n") == PACKAGE]
    if not starts:
        raise Unreadable("no [[package]] entry")
    end = len(lines)
    for i in range(starts[-1] + 1, len(lines)):
        if lines[i].startswith("["):
            end = i
            break
    bounds = starts + [end]
    entries = ["".join(lines[a:b]) for a, b in zip(bounds, bounds[1:])]
    # Each entry but the last is followed by one blank line; what follows the
    # last one (nothing, or a blank line before another section) is the tail's.
    last = entries[-1].rstrip("\n") + "\n"
    tail = entries[-1][len(last):] + "".join(lines[end:])
    if any(not e.endswith("\n\n") or e.endswith("\n\n\n") for e in entries[:-1]):
        raise Unreadable("package entries are not one blank line apart")
    return "".join(lines[: starts[0]]), [e[:-1] for e in entries[:-1]] + [last], tail


def edge_form(key: Key, keys: set[Key]) -> str:
    """How cargo writes an edge to `key` in a lockfile holding `keys`: the
    name alone when it is the only package of that name, the version too when
    there are several, the source too when even that is not unique."""
    name, version, source = key
    same_name = [k for k in keys if k[0] == name]
    if len(same_name) == 1:
        return name
    if len([k for k in same_name if k[1] == version]) == 1:
        return f"{name} {version}"
    return f"{name} {version} ({source})"


def edge_target(edge: str, keys: set[Key]) -> Key | None:
    """The package an edge names, or None when it names none or several."""
    name, _, rest = edge.partition(" ")
    version, _, source = rest.partition(" ")
    found = [
        k
        for k in keys
        if k[0] == name
        and (not version or k[1] == version)
        and (not source or f"({k[2]})" == source)
    ]
    return found[0] if len(found) == 1 else None


def edge_order(edge: str) -> tuple:
    """Cargo's order within a dependency list: name, then version, then
    source, each as text, an absent one first."""
    name, _, rest = edge.partition(" ")
    version, _, source = rest.partition(" ")
    return (name, bool(version), version, bool(source), source)


def without_deps(entry: str) -> str:
    """`entry` with its dependency list taken out: what must not differ
    between two entries for the same package."""
    return DEPS.sub("", entry, count=1)


def with_deps(entry: str, edges: list[str]) -> str:
    """`entry` with its dependency list replaced by `edges`."""
    block = "dependencies = [\n" + "".join(f' "{e}",\n' for e in edges) + "]\n"
    return DEPS.sub(lambda _: block, entry, count=1)


def parse(text: str, what: str) -> Lock:
    head, entries, tail = split(text)
    packages = []
    for entry in entries:
        name, version = _field(entry, "name"), _field(entry, "version")
        if name is None or version is None:
            raise Unreadable(f"{what}: a package entry without a name or a version")
        found = DEPS.search(entry)
        deps = re.findall(r'"([^"\n]*)"', found.group(1)) if found else None
        if found is None and "dependencies" in entry:
            raise Unreadable(f"{what}: {name} {version}: a dependency list in a form not read")
        packages.append(Package(entry, (name, version, _field(entry, "source")), deps))
    lock = Lock(head, packages, tail)
    keys = lock.keys()
    if len(keys) != len(packages):
        raise Unreadable(f"{what}: two entries for one package")
    for package in packages:
        for edge in package.deps or []:
            target = edge_target(edge, keys)
            if target is None:
                raise Unreadable(f"{what}: {package.label}: edge {edge!r} names no one package")
            package.targets.append(target)
        # The proof that this reading is cargo's writing: the same entry comes
        # back, byte for byte, from the targets alone.
        if render(package, package.targets, keys) != package.text:
            raise Unreadable(
                f"{what}: {package.label}: its dependency list is not written the way this "
                "tool writes one (edge form or order)"
            )
    return lock


def render(package: Package, targets: list[Key], keys: set[Key]) -> str:
    """The entry with edges to `targets`, in the forms and the order cargo
    uses in a lockfile holding `keys`."""
    if package.deps is None:
        return package.text
    edges = sorted((edge_form(t, keys) for t in targets), key=edge_order)
    return with_deps(package.text, edges)


@dataclass
class Result:
    text: str
    put_back: list[tuple[str, str, str]]  # (package, cargo's edge, the edge kept)
    dropped: list[str]  # packages nothing names once the edges are back


def put_back(old: Lock, new: Lock) -> Result:
    old_by_key = {p.key: p for p in old.packages}
    keys = new.keys()
    targets: dict[Key, list[Key]] = {}
    moved: list[tuple[Package, Key, Key]] = []
    for package in new.packages:
        was = old_by_key.get(package.key)
        chosen = list(package.targets)
        if was is not None and without_deps(was.text) != without_deps(package.text):
            raise Unreadable(
                f"{package.label}: more than its dependency list differs between the two "
                "lockfiles (a checksum or a source); not a change this tool reads"
            )
        if was is not None and was.targets != package.targets:
            chosen = []
            for name in sorted({t[0] for t in package.targets}):
                cargo = [t for t in package.targets if t[0] == name]
                before = [t for t in was.targets if t[0] == name and t in keys]
                if len(before) > len(cargo):
                    # Fewer edges to this crate than it had: which one went is
                    # cargo's to say.
                    chosen += cargo
                    continue
                fill = [t for t in cargo if t not in before][: len(cargo) - len(before)]
                kept = before + fill
                chosen += kept
                gone = [t for t in cargo if t not in kept]
                back = [t for t in before if t not in cargo]
                moved += [(package, g, b) for g, b in zip(gone, back)]
        targets[package.key] = chosen

    # A registry or git package that cargo's lockfile named and no edge names
    # any more is not part of the graph; cargo would drop it, and then what
    # only it named.
    was_named = {t for p in new.packages for t in p.targets}
    dropped: list[Key] = []
    while True:
        named = {t for k, ts in targets.items() if k not in dropped for t in ts}
        orphans = [
            p.key
            for p in new.packages
            if p.key[2] is not None
            and p.key in was_named
            and p.key not in named
            and p.key not in dropped
        ]
        if not orphans:
            break
        dropped += orphans
    keys = keys - set(dropped)

    entries = [
        render(p, targets[p.key], keys) for p in new.packages if p.key not in dropped
    ]
    return Result(
        join(new.head, entries, new.tail),
        [
            (p.label, edge_form(gone, new.keys()), edge_form(back, new.keys()))
            for p, gone, back in moved
        ],
        [f"{k[0]} {k[1]}" for k in dropped],
    )


def base_text(revision: str, path: Path) -> str:
    """The lockfile at `revision`, read from git."""
    top = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        cwd=path.parent, capture_output=True, text=True, check=True,
    ).stdout.strip()
    rel = path.resolve().relative_to(Path(top).resolve()).as_posix()
    shown = subprocess.run(
        ["git", "show", f"{revision}:{rel}"], cwd=top, capture_output=True, text=True
    )
    if shown.returncode != 0:
        raise Unreadable(f"{rel} is not in {revision}: {shown.stderr.strip()}")
    return shown.stdout


def cargo_accepts(directory: Path, run=subprocess.run) -> tuple[bool, str]:
    """Whether cargo takes the lockfile in `directory` as it stands, and what
    it said if not."""
    try:
        asked = run(
            ["cargo", "metadata", "--locked", "--format-version", "1"],
            cwd=directory, capture_output=True, text=True,
        )
    except FileNotFoundError:
        return False, "cargo is not on PATH (--no-cargo writes the lockfile without asking)"
    said = asked.stderr.strip().splitlines()
    return asked.returncode == 0, said[-1] if said else "(cargo printed nothing)"


def one(
    path: Path, revision: str, check: bool, ask_cargo: bool, out=print, accepts=cargo_accepts
) -> int:
    cargo_wrote = path.read_text(encoding="utf-8")
    result = put_back(
        parse(base_text(revision, path), f"{path} at {revision}"), parse(cargo_wrote, str(path))
    )
    if result.text == cargo_wrote:
        out(f"{path}: nothing to put back (compared with {revision})")
        return 0
    verb = "would be put back" if check else "put back"
    out(f"{path}: {len(result.put_back)} edge(s) {verb} (compared with {revision}):")
    for package, cargo, kept in result.put_back:
        out(f"    {package}: {cargo}  ->  {kept}")
    for package in result.dropped:
        out(f"    {package}: named by nothing after that, dropped")
    if check:
        out(f"    to apply: python3 scripts/lock_put_back.py --base {revision} {path}")
        return 1
    path.write_text(result.text, encoding="utf-8")
    if not ask_cargo:
        out("    cargo was not asked (--no-cargo): run `cargo metadata --locked` there")
        return 0
    accepted, said = accepts(path.parent)
    if not accepted or path.read_text(encoding="utf-8") != result.text:
        path.write_text(cargo_wrote, encoding="utf-8")
        out("    `cargo metadata --locked` did not accept that lockfile, so cargo's own was")
        out(f"    put back: {said}")
        return 1
    out("    `cargo metadata --locked` accepts it and leaves it alone")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Put back the lockfile edges a `cargo update` re-chose.",
        epilog="The module docstring says what stays cargo's and what does not.",
    )
    parser.add_argument("lockfiles", nargs="+", type=Path, metavar="Cargo.lock")
    parser.add_argument("--base", default="HEAD", help="the revision to compare with (HEAD)")
    parser.add_argument("--check", action="store_true", help="report only; write nothing")
    parser.add_argument("--no-cargo", action="store_true", help="do not ask cargo afterwards")
    args = parser.parse_args(argv)
    worst = 0
    for path in args.lockfiles:
        try:
            worst = max(worst, one(path, args.base, args.check, not args.no_cargo))
        except (Unreadable, OSError, subprocess.CalledProcessError) as problem:
            print(f"{path}: {problem}", file=sys.stderr)
            worst = 2
    return worst


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
