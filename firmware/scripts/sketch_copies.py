#!/usr/bin/env python3
"""The canary-wap sketch's staged copies: one table, one check, one command.

The Arduino IDE compiles only the sketch folder, and a GitHub zip download
must build with no setup step, so every shared file the canary-wap sketch
needs is committed twice: once at its source, once beside `canary_wap.ino`.
COPIES below is the whole list. To change a shared file, edit the source and
run `--write`; to share a new one, add its row and run `--write`.

    python3 firmware/scripts/sketch_copies.py           # check (CI)
    python3 firmware/scripts/sketch_copies.py --write   # re-stage the copies
    python3 firmware/scripts/sketch_copies.py --list    # source -> copy

The check fails when:

  * a copy is missing, or differs from its source;
  * a file in the sketch folder has the name of a file in a shared tree
    (SHARED_ROOTS) and no row here holds it, so a new copy cannot be staged
    and then drift unseen;
  * a CSI library file's source is gone and its copy is still there.

Not copied from here: the files in ADAPTED, which differ from their source on
purpose, each with the reason and what holds it; and the canary-display
sketch, which `canary-display/setup.sh regen` generates whole
(check_display_arduino_sync.sh). The OTA engine's display copies are held
here as well: that module decides which firmware a device will run.
"""

from __future__ import annotations

import argparse
import difflib
import shutil
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SKETCH = "firmware/projects/canary-wap/arduino/canary_wap"
DISPLAY_SKETCH = "firmware/projects/canary-display/arduino/canary_display"

# Source directory -> the files staged from it. The comment on each row says
# what goes wrong if the two products run different versions of it.
COPIES: dict[str, list[str]] = {
    # Radio links two builds must agree on, or they stop hearing each other.
    "firmware/canary/lib/securacv_mesh/src": [
        "loop_snapshot.h",
        "mesh_beacon.cpp", "mesh_beacon.h",
        "mesh_channel_hop.cpp", "mesh_channel_hop.h",
        "mesh_hub_election.cpp", "mesh_hub_election.h",
        "mesh_revocation.cpp", "mesh_revocation.h",
        "mesh_wire.h",
    ],
    "firmware/common/fleet_link": ["fleet_beacon.h", "fleet_chirp.h"],
    # The BLE Scout. ble_heap_guard.h is the boot-loop fix: its threshold must
    # never fork. ble_scout.cpp and ble_scout_nimble.cpp are in ADAPTED.
    "firmware/canary/lib/securacv_ble_scan/src": [
        "ble_heap_guard.h",
        "ble_scan.cpp", "ble_scan.h",
        "ble_scout.h",
        "ble_scout_advert_kind.h",
        "ble_scout_key.cpp", "ble_scout_key.h",
        "ble_scout_pairing.h",
        "ble_scout_registry_store.h",
        "ble_scout_state.cpp", "ble_scout_state.h",
        "bt_defaults.h",
    ],
    # The acoustic module's interface; securacv_audio.cpp is in ADAPTED.
    "firmware/canary/lib/securacv_audio/src": ["securacv_audio.h"],
    "firmware/common/boot": ["boot_banner.cpp", "boot_banner.h"],
    "firmware/common/core": ["ct_compare.h"],
    # The whole CSI library ("*"): every .h and .cpp directly in it.
    "firmware/common/csi/src": ["*"],
    # The /api/fleet shape the Witness Wall and the Flasher read.
    "firmware/common/fleet_selfreport": ["fleet_selfreport.h"],
    "firmware/common/gnss": ["gnss_time.h"],
    # How Home Assistant tells a Canary from an impersonator, and the rules
    # for a new key and its birth day.
    "firmware/common/identity": [
        "birth_day.h",
        "device_pseudonym.h",
        "device_signature.cpp", "device_signature.h",
        "key_draw_check.h",
    ],
    "firmware/common/io": ["reset_hold.h"],
    # Setup, joining, the broker's transport decision and the access gates.
    "firmware/common/network": [
        "ap_security_policy.h",
        "auth_backoff.h",
        "claim_ticket.h",
        "host_guard.h",
        "improv_core.h",
        "mqtt_transport_logic.h",
        "node_status.h",
        "onboarding_fsm.h",
        "provision_core.h",
        "provisioning_gate.h",
        "wifi_credential_policy.h",
        "wifi_join_policy.h",
        "wifi_store.h",
    ],
    # The signed update engine and the one release key every channel trusts.
    "firmware/common/ota/src": [
        "ota_release_key.h", "securacv_ota.cpp", "securacv_ota.h",
    ],
    "firmware/common/power": ["power_logic.h"],
    "firmware/common/provision_qr": ["provision_qr.h"],
    "firmware/common/storage": ["nvs_session_depth.h"],
    "firmware/common/time": ["tz_rule.h"],
    # The witness log's line format and the chain's stored state.
    "firmware/common/witness": [
        "chain_persist.h", "chain_state.h", "witness_store.h",
    ],
}

# Staged into the display's sketch too, as its own regen would.
OTA = "firmware/common/ota/src"

# Same name as a shared file, different on purpose: never overwritten.
ADAPTED: dict[str, str] = {
    "ble_scout.cpp": "no fleet_roster_feed; held by check_ble_scan_sync.sh",
    "ble_scout_nimble.cpp": "owns NimBLE's init; held by check_ble_scan_sync.sh",
    "securacv_audio.cpp": "the sketch's log names; held by check_audio_sync.sh",
    "mesh_crypto.cpp": "the sketch's own SHA-256 shim; nothing compares it",
    "mesh_crypto.h": "the sketch's own SHA-256 shim; nothing compares it",
}

SHARED_ROOTS = ("firmware/common", "firmware/canary/lib")
SOURCE_SUFFIXES = {".h", ".hpp", ".c", ".cpp"}

CSI = "firmware/common/csi/src"
# A sketch file with one of these prefixes came from the CSI library, unless
# it is one of the sketch's own.
CSI_PREFIXES = ("csi_", "core_", "anomaly_baseline.", "meta_")
CSI_SKETCH_OWN = {
    "csi_dashboard_html.h",
    "csi_event_egress.cpp", "csi_event_egress.h",
    "csi_event_log.cpp", "csi_event_log.h",
    "csi_integration.cpp", "csi_integration.h",
    "csi_mqtt.cpp", "csi_mqtt.h",
    "csi_settings_nvs.cpp", "csi_settings_nvs.h",
    "csi_tune_lab.cpp", "csi_tune_lab.h",
}


def pairs(repo: Path) -> list[tuple[str, str]]:
    """Every (source, copy), as repo-relative paths."""
    out = []
    for directory, names in COPIES.items():
        if names == ["*"]:
            names = sorted(p.name for p in (repo / directory).glob("*")
                           if p.suffix in SOURCE_SUFFIXES)
        sketches = [SKETCH, DISPLAY_SKETCH] if directory == OTA else [SKETCH]
        out += [(f"{directory}/{name}", f"{sketch}/{name}")
                for sketch in sketches for name in names]
    return out


def shared_files(repo: Path) -> dict[str, list[str]]:
    """Each shared tree's source files, by name."""
    out: dict[str, list[str]] = {}
    for root in SHARED_ROOTS:
        for path in sorted((repo / root).rglob("*")):
            if path.suffix in SOURCE_SUFFIXES and path.is_file():
                out.setdefault(path.name, []).append(str(path.relative_to(repo)))
    return out


def compare(repo: Path, source: str, copy: str) -> list[str]:
    src, dst = repo / source, repo / copy
    if not src.is_file():
        return [f"{source} is listed in COPIES and does not exist"]
    if not dst.is_file():
        return [f"{copy} is missing (its source is {source})"]
    a, b = src.read_bytes(), dst.read_bytes()
    if a == b:
        return []
    diff = difflib.unified_diff(
        a.decode("utf-8", "replace").splitlines(),
        b.decode("utf-8", "replace").splitlines(), source, copy, lineterm="", n=1)
    return [f"{copy} differs from {source}\n" + "\n".join(list(diff)[:60])]


def problems(repo: Path) -> list[str]:
    table = pairs(repo)
    if not any(source.startswith(CSI + "/") for source, _ in table):
        return [f"{CSI} holds no source files"]
    found = []
    for source, copy in table:
        found += compare(repo, source, copy)

    held = {Path(copy).name for _, copy in table if copy.startswith(SKETCH + "/")}
    shared = shared_files(repo)
    for path in sorted((repo / SKETCH).iterdir()):
        name = path.name
        if name in held or name in ADAPTED:
            continue
        if name in shared:
            found.append(f"{SKETCH}/{name} has the name of {shared[name][0]} and no row"
                         " here holds it: add it to COPIES, or to ADAPTED with the reason")
        elif (name.startswith(CSI_PREFIXES) and path.suffix in SOURCE_SUFFIXES
              and name not in CSI_SKETCH_OWN):
            found.append(f"{SKETCH}/{name} has no source in {CSI}: delete it, or add it to"
                         " CSI_SKETCH_OWN if it is the sketch's own")
    if (repo / SKETCH / "device_pseudonym.cpp").exists():
        found.append(f"{SKETCH}/device_pseudonym.cpp is stale: the module is header-only")
    return found


def write(repo: Path) -> list[str]:
    """Copy every source that differs over its copy; return what changed."""
    changed = []
    for source, copy in pairs(repo):
        src, dst = repo / source, repo / copy
        if not dst.is_file() or src.read_bytes() != dst.read_bytes():
            shutil.copyfile(src, dst)
            changed.append(copy)
    return changed


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="The canary-wap sketch's staged copies.")
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="compare every copy (the default)")
    mode.add_argument("--write", action="store_true", help="re-stage the copies that differ")
    mode.add_argument("--list", action="store_true", help="print source -> copy")
    args = ap.parse_args(argv)

    if args.list:
        for source, copy in pairs(REPO):
            print(f"{source} -> {copy}")
        return 0
    if args.write:
        for copy in write(REPO):
            print(f"staged {copy}")
    found = problems(REPO)
    for problem in found:
        print(f"::error::{problem}")
    if found:
        print("\nEdit the source, never the copy, then run:"
              "\n  python3 firmware/scripts/sketch_copies.py --write")
        return 1
    print(f"sketch_copies: {len(pairs(REPO))} staged copies match their sources.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
