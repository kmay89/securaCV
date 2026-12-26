#!/usr/bin/env python3
"""Install the real-Home-Assistant test lane under the pins of the core it runs.

    python scripts/ha_lane_install.py
    python scripts/ha_lane_install.py --plugin pytest-homeassistant-custom-component==0.13.329

Run it with the interpreter the lane uses (Python 3.14, in a virtualenv): it
installs into the interpreter that runs it.

`requirements_test_ha.txt` pins the plugin, and the plugin pins one Home
Assistant release with `==`. That fixes the core and little under it: what the
core's own dependencies state as a range (`habluetooth>=4.0`, three packages
down from the plugin) a bare `pip install -r` resolves to whatever is newest
that day. The lane called "real Home Assistant" then ran its core on packages
no release of it was built with, and the day habluetooth 10 dropped a function
the plugin's fixtures patch, every test in both cells failed at setup on a pull
request that had changed none of it.

Home Assistant carries the pins a release was built under inside its own wheel,
in `homeassistant/package_constraints.txt` — the file the core hands pip when
it installs an integration's requirements. So the install is three steps:

1. the plugin alone (`--no-deps`): its metadata names the core release;
2. that core alone (`--no-deps`): its wheel carries the constraints file;
3. everything, with `-c` that file.

Then it reads back what is installed and fails if a package the file pins is at
another version. One number decides a cell, as before: the plugin pin.

The file is not a lock of the whole tree. A package it states as a range, or
does not name, still resolves by range, here as in any install of that core.
"""
from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
from collections.abc import Callable, Sequence
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
REQUIREMENTS = REPO / "requirements_test_ha.txt"
PLUGIN = "pytest-homeassistant-custom-component"
CORE = "homeassistant"
CONSTRAINTS = "package_constraints.txt"

# One exact pin and nothing else: the value reaches a pip command line.
PLUGIN_PIN = re.compile(rf"{re.escape(PLUGIN)}==[0-9][0-9A-Za-z.]*")
CORE_PIN = re.compile(rf"{re.escape(CORE)}\s*==\s*([0-9][0-9A-Za-z.]*)")
EXACT = re.compile(r"([A-Za-z0-9][A-Za-z0-9._-]*)==([^\s;#]+)")

# (command, probe) -> the command's stdout when it is a probe, "" otherwise.
Runner = Callable[[Sequence[str], bool], str]


class LaneError(Exception):
    """The lane cannot be installed under its core's pins; the message says why."""


def requirement_of(line: str) -> str:
    """A requirements line without its comment."""
    return line.split("#", 1)[0].strip()


def plugin_pin(requirements: str) -> str:
    """The plugin pin a requirements file carries: exactly one."""
    pins = [req for req in map(requirement_of, requirements.splitlines()) if req.startswith(PLUGIN)]
    if len(pins) != 1:
        raise LaneError(f"expected one {PLUGIN} line in the requirements, found {len(pins)}")
    return checked_plugin(pins[0])


def checked_plugin(pin: str) -> str:
    """`pin`, when it is the plugin at one exact version."""
    if not PLUGIN_PIN.fullmatch(pin):
        raise LaneError(f"the plugin must be pinned as {PLUGIN}==<version>, not {pin!r}")
    return pin


def without_plugin(requirements: str) -> str:
    """The requirements file minus its plugin line (the plugin is named on the command line)."""
    kept = [line for line in requirements.splitlines() if not requirement_of(line).startswith(PLUGIN)]
    return "\n".join(kept) + "\n"


def core_pin(requires: Sequence[str]) -> str:
    """The Home Assistant release a plugin's requirements pin, as `homeassistant==X`."""
    # Older metadata writes the specifier in parentheses: `homeassistant (==X)`.
    named = [req.split(";", 1)[0].replace("(", "").replace(")", "").strip() for req in requires]
    named = [req for req in named if re.match(rf"{re.escape(CORE)}\s*([=<>!~(]|$)", req)]
    versions = set()
    for req in named:
        match = CORE_PIN.fullmatch(req)
        if not match:
            raise LaneError(f"the plugin states its core as {req!r}, not as one exact release")
        versions.add(match.group(1))
    if len(versions) != 1:
        raise LaneError(f"the plugin pins {len(versions)} Home Assistant releases; expected one")
    return f"{CORE}=={versions.pop()}"


def normal(name: str) -> str:
    """A distribution name as pip compares it (PEP 503)."""
    return re.sub(r"[-_.]+", "-", name).lower()


def constraint_pins(constraints: str) -> dict[str, str]:
    """Every `name==version` line of a constraints file. Ranges and marked lines are not pins."""
    pins = {}
    for line in constraints.splitlines():
        match = EXACT.fullmatch(requirement_of(line))
        if match:
            pins[normal(match.group(1))] = match.group(2)
    return pins


def same_version(left: str, right: str) -> bool:
    """Whether two version strings name one release (`1.0` and `1.0.0` do)."""
    if left == right:
        return True
    try:
        from packaging.version import InvalidVersion, Version
    except ImportError:  # the lane's own environment has it: the core requires it
        return False
    try:
        return Version(left) == Version(right)
    except InvalidVersion:
        return False


def drifted(pins: dict[str, str], installed: dict[str, str]) -> list[tuple[str, str, str]]:
    """(name, pinned, installed) for each installed package the constraints pin elsewhere."""
    have = {normal(name): version for name, version in installed.items()}
    return sorted(
        (name, pinned, have[name])
        for name, pinned in pins.items()
        if name in have and not same_version(pinned, have[name])
    )


def run(command: Sequence[str], probe: bool) -> str:
    """Run one command of the install. A probe's stdout comes back; pip's own goes to the log."""
    if probe:
        return subprocess.run(command, check=True, stdout=subprocess.PIPE, text=True).stdout
    print("+ " + " ".join(command), flush=True)
    subprocess.run(command, check=True)
    return ""


def install(requirements: Path, plugin: str | None, run: Runner = run, python: str = sys.executable) -> str:
    """Install the lane; returns the line that says what was installed under what."""
    text = requirements.read_text(encoding="utf-8")
    pin = checked_plugin(plugin) if plugin else plugin_pin(text)
    pip = [python, "-m", "pip", "install"]

    run([*pip, "--no-deps", pin], False)
    core = core_pin(json.loads(run([python, "-c", _REQUIRES], True)))

    run([*pip, "--no-deps", core], False)
    package = json.loads(run([python, "-c", _LOCATION], True))
    constraints = Path(package) / CONSTRAINTS if package else None
    if constraints is None or not constraints.is_file():
        raise LaneError(f"{core} carries no {CONSTRAINTS}: the lane has no list to hold its tree to")

    with tempfile.TemporaryDirectory() as scratch:
        rest = Path(scratch) / "requirements_test_ha_rest.txt"
        rest.write_text(without_plugin(text), encoding="utf-8")
        run([*pip, "-c", str(constraints), "-r", str(rest), pin], False)

    pins = constraint_pins(constraints.read_text(encoding="utf-8"))
    installed = json.loads(run([python, "-c", _INSTALLED], True))
    off = drifted(pins, installed)
    if off:
        lines = "".join(f"\n  {name}: {have} installed, {pinned} pinned" for name, pinned, have in off)
        raise LaneError(f"installed beside the pins of {core}:{lines}")
    held = sum(1 for name in installed if normal(name) in pins)
    return (
        f"{core} (pinned by {pin}) under its own {CONSTRAINTS}: "
        f"{held} of its {len(pins)} pins are installed here, each at the pinned version"
    )


_REQUIRES = f"import importlib.metadata, json; print(json.dumps(importlib.metadata.requires({PLUGIN!r}) or []))"
_LOCATION = (
    "import importlib.util, json; "
    f"spec = importlib.util.find_spec({CORE!r}); "
    "print(json.dumps(list(spec.submodule_search_locations)[0] if spec and spec.submodule_search_locations else None))"
)
_INSTALLED = (
    "import importlib.metadata, json; "
    "print(json.dumps({d.metadata['Name']: d.version for d in importlib.metadata.distributions() if d.metadata['Name']}))"
)


def main(argv: Sequence[str] | None = None, run: Runner = run) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--plugin", help=f"another {PLUGIN}==<version> than the file's (the floor cell)")
    parser.add_argument("--requirements", type=Path, default=REQUIREMENTS, help="default: %(default)s")
    args = parser.parse_args(argv)
    try:
        print(install(args.requirements, args.plugin, run=run))
    except LaneError as err:
        print(f"ha_lane_install: {err}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as err:
        print(f"ha_lane_install: `{' '.join(err.cmd)}` exited {err.returncode}", file=sys.stderr)
        return err.returncode or 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
