#!/usr/bin/env python3
"""Generate canary-local/devices/flash.json — the browser flasher's catalog.

Honest by construction, the canary.local way: the *facts* the flasher shows
(which products exist, which ESP32 chip each one runs on, how much flash it
carries, which registry board it is) are not typed here by hand and hoped to
stay true. This generator carries an explicit product table — the human copy
and the release-asset names, mirroring the release workflow — and takes each
product's silicon from the device manifest that claims it
(devices/<slug>/device.json: board.mcu, board.flash_mb, board.board_id, the
family whose PlatformIO project builds it). It then RE-DERIVES the product's
PlatformIO board from the firmware tree and refuses to write if the table
disagrees with it. Change a board in firmware and forget to regenerate, and
CI's drift gate fails — exactly like gen_start.py / gen_wap.py.

Sources of truth this reads:
  - devices/<slug>/device.json ......... which manifest claims each product
                                         (flasher.product / .variants), and
                                         its chip, flash size, board_id and
                                         family (scripts/lint_device_manifests.py
                                         proves those against boards.json and
                                         the envs; _devices.py reads them)
  - firmware/flavors.json .............. the variant list (dir per family)
  - firmware/**/platformio.ini + envs .. the `board =` per build env
  - firmware/boards/boards.json ........ the support tier per board_id
  - .github/workflows/firmware-release.yml the published product ids + assets
  - canary-local/devices/registry.json . the firmware train (fw_train)
  - CAPABILITY_TRAINS (below) ........... the first train whose RELEASE
                                         carries a capability the tree shows
                                         (broker_tls, ble_setup); a clone's
                                         fw-v* tags corroborate it when they
                                         are present

What the flasher does at runtime with this file:
  - chip guard: only products whose `chip` matches the physically-detected
    chip are offered — a board can never be handed another board's image.
  - live binaries come from the signed release manifest (manifest_url); this
    catalog supplies labels, chips, and the human copy so the page is
    honest and useful even before the first release exists.

Run:  python3 canary-local/tools/gen_flash.py
CI:   the same command + `git diff --exit-code devices/flash.json`.
"""
from __future__ import annotations

import functools
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

from _devices import by_flasher_product, load_manifests
from _tooling import die, read_const, repo_root

REPO = repo_root()
CANARY_LOCAL = REPO / "canary-local"

REPO_SLUG = "kmay89/securaCV"
# Firmware ships in its OWN tagged release, fw-v<train>, and the flasher pins its
# manifest to that tag — deliberately NOT /releases/latest/. This repo also
# publishes the native desktop app + flasher (app-v*, flasher-v*), and GitHub's
# "latest" is the newest release of ANY kind: a native-app release silently
# shadows the firmware manifest at /latest/, and the flasher then shows "no
# release yet" though the firmware release is sitting right there. The train is
# the committed single source of truth (registry.json), drift-gated in CI, so
# the pinned URL is exact, reproducible, and can't be shadowed. The manifest it
# points to still names the versioned factory binaries (as absolute URLs).
def release_download_base(fw_train: str) -> str:
    return f"https://github.com/{REPO_SLUG}/releases/download/fw-v{fw_train}"

# The Ed25519 release public key the device pins, single-sourced so the browser
# flasher verifies signatures against the SAME key (docs/firmware_ota.md).
OTA_KEY_HEADER = REPO / "firmware/common/ota/src/ota_release_key.h"


def read_release_pubkey() -> str:
    """Extract SECURACV_OTA_RELEASE_PUBKEY[32] from the firmware header as hex.

    Returns 64 hex chars. All-zero means the signing ceremony hasn't happened
    (the flasher treats that as unprovisioned and verifies by checksum only) —
    and it comes ONLY from a header that parses to 32 zero bytes. A header that
    is missing or does not parse is a broken tree, not an unprovisioned one:
    returning zeros there would silently downgrade every flasher's signature
    check to checksum-only.
    """
    if not OTA_KEY_HEADER.exists():
        die(f"{OTA_KEY_HEADER}: missing — the flasher pins its release key from this header")
    text = OTA_KEY_HEADER.read_text(encoding="utf-8")
    m = re.search(r"SECURACV_OTA_RELEASE_PUBKEY\[32\]\s*=\s*\{(.*?)\}", text, re.S)
    if not m:
        die(f"{OTA_KEY_HEADER}: no SECURACV_OTA_RELEASE_PUBKEY[32] initializer found")
    bytes_ = re.findall(r"0x([0-9a-fA-F]{2})", m.group(1))
    if len(bytes_) != 32:
        die(f"{OTA_KEY_HEADER}: SECURACV_OTA_RELEASE_PUBKEY has {len(bytes_)} bytes, expected 32")
    return "".join(b.lower() for b in bytes_)

# Board → silicon (esptool's chip identity string, ESPLoader.chip.CHIP_NAME)
# and board → flash size are NOT tabled here any more. Each product's manifest
# carries them (devices/<slug>/device.json board.mcu / board.flash_mb), and
# scripts/lint_device_manifests.py proves them against the board registry and
# against the env's own `board =`. main() reads them off the manifest that
# claims the product; a manifest without a flash size refuses to generate.

# Per-chip human copy. Every Canary board through the C-series is native-USB
# (the ESP32 chip's own USB, no CH340/CP210x bridge) so the download-mode
# gesture is uniform there. The classic ESP32 is the "future bridge board"
# this was kept per-chip for: it has no USB peripheral at all, so a serial
# adapter is always in the path and the gesture depends on the board's wiring
# rather than the silicon (per-product BOARD_ACCESS carries that part).
CHIP_INFO = {
    "ESP32-S3": {
        "label": "ESP32-S3",
        "native_usb": True,
        "download_mode": "Hold the BOOT (B) button, tap RESET (R), then let go of BOOT.",
    },
    "ESP32-C3": {
        "label": "ESP32-C3",
        "native_usb": True,
        "download_mode": "Hold the BOOT (B) button, tap RESET (R), then let go of BOOT.",
    },
    "ESP32-C6": {
        "label": "ESP32-C6",
        "native_usb": True,
        "download_mode": "Hold the BOOT (B) button, tap RESET (R), then let go of BOOT.",
    },
    "ESP32": {
        # The original dual-core ESP32 has NO USB peripheral. Every one of
        # these boards reaches your computer through a UART bridge — soldered
        # on (DevKit family) or a separate adapter you wire yourself
        # (ESP32-CAM). The port you pick in the browser is that bridge, never
        # the chip, so the device name you see is the bridge's (CP2102 /
        # CH340), not "ESP32" — which reads as "wrong device" if unwarned.
        "label": "ESP32 (classic)",
        "native_usb": False,
        "download_mode": "Most DevKits do this for you — the adapter's DTR/RTS "
                         "lines drive it and you never touch a button. If yours "
                         "doesn't (or there's no bridge on the board), hold IO0 "
                         "to GND, tap RESET, then release IO0.",
    },
}

# The published, flashable product line. Mirrors the release assets in
# .github/workflows/firmware-release.yml — including the display flavors
# (watch / dash / dash-modes), built there from the sketch's committed
# profiles. `env` + `board` are re-verified against the firmware tree below;
# `asset_stem` is the release binary name minus version and extension, and
# the project_name a release stamps into each app's descriptor
# (firmware/scripts/stamp_app_desc.py), so it stays within 31 characters.
#
# Every `id` here must be claimed by exactly one device manifest
# (devices/<slug>/device.json `flasher.product` or `flasher.variants`); that
# manifest supplies the chip, the flash size, the registry board (`tier`)
# and the firmware project — none of those is typed in this table. The two
# keys a row may still declare about hardware, and why:
#   board_id  ONLY when the product installs onto one of the manifest's
#             `board.variants` rather than its `board_id` (the modes build
#             targets the 4.3B, a SKU sibling of the plain 4.3 the Dash
#             manifest names). Naming the manifest's own board_id is
#             refused as a duplicate.
#   figure    ONLY for a build that compiles no boards/<id>/pins header (the
#             WAP's Arduino sketch), where nothing can derive it; checked to
#             equal the manifest's `figure` and the ledger.
# Order matters for the picker's recommendation: the sensing flagship stays
# first per chip, so the display cards never outrank a witness by accident.
PRODUCTS = [
    {
        "id": "securacv-canary",
        "family": "canary",
        # "Sense", spelled out: three products share the plain "Seeed XIAO
        # ESP32-S3" silicon, but only the Sense expansion board carries the
        # camera/mic/SD this firmware drives. An identical label across the
        # Sense and non-Sense products once made the flagship unfindable to
        # the person holding the Sense board it was written for.
        "board_label": "Seeed XIAO ESP32-S3 Sense",
        "pick_label": "Seeed XIAO ESP32-S3 Sense — the one we build",
        "name": "Canary",
        "tagline": "The all-rounder witness — full sensing plus the Home Assistant bridge.",
        "asset_stem": "canary",
        "env": "release_ha",
        "board": "seeed_xiao_esp32s3",
        "provisioning": "ap",
    },
    # ── The Phase 0 reach ports (docs/strategy/30) ────────────────────────
    # Boards people already own, rather than boards we chose. All three enter
    # at compile-tested: CI builds them on every PR, nobody has booted one.
    # That tier is DERIVED from firmware/boards/boards.json below and shown
    # on the card — the flasher is where the claim meets a real person, so it
    # is the one place the honesty cannot be optional.
    {
        "id": "securacv-canary-esp32cam",
        "family": "canary",
        "board_label": "AI-Thinker ESP32-CAM",
        "pick_label": "ESP32-CAM — the $6 board with a camera on it",
        "name": "Canary · ESP32-CAM",
        "tagline": "The witness on the most-owned camera board there is — camera and Wi-Fi sensing, no mic.",
        "asset_stem": "canary-esp32cam",
        "env": "esp32cam",
        "board": "esp32cam",
        "provisioning": "ap",
    },
    {
        "id": "securacv-canary-wroom",
        "family": "canary",
        "board_label": "ESP32-WROOM-32 DevKit",
        "pick_label": "A plain ESP32 DevKit — no camera on it",
        "name": "Canary · ESP32 DevKit",
        "tagline": "Turns the ESP32 in your drawer into a presence witness — it feels the room through Wi-Fi, with no camera at all.",
        "asset_stem": "canary-wroom",
        "env": "esp32-wroom",
        "board": "esp32dev",
        "provisioning": "ap",
    },
    {
        "id": "securacv-canary-freenove-s3",
        "family": "canary",
        "board_label": "Freenove ESP32-S3-WROOM CAM",
        "pick_label": "Freenove ESP32-S3 camera kit — the big black board",
        "name": "Canary · Freenove S3",
        "tagline": "The witness on the S3 camera kit most people are shipped — camera and Wi-Fi sensing, no SD yet.",
        "asset_stem": "canary-freenove-s3",
        "env": "freenove-s3",
        "board": "esp32-s3-devkitc-1",
        "provisioning": "ap",
    },
    {
        "id": "securacv-canary-wap",
        # The WAP's Arduino sketch compiles no boards/<id>/pins header, so
        # there is nothing to derive the figure from. Declared instead —
        # checked against the manifest and the ledger, and the one product
        # here that is. (Its registry board needs no declaration: the
        # manifest's board_id is the row.)
        "figure": "device.canary-wap",
        "family": "wap",
        # Sense board here too — same disambiguation as the flagship above.
        "board_label": "Seeed XIAO ESP32-S3 Sense",
        "name": "Canary WAP",
        "tagline": "Feels presence through the WiFi field itself — no camera. Sets itself up from a phone.",
        "asset_stem": "canary-wap",
        "env": "arduino:XIAO_ESP32S3",
        "board": "seeed_xiao_esp32s3",
        "provisioning": "ap",
    },
    {
        "id": "securacv-canary-vision",
        "family": "vision",
        "board_label": "ESP32-C3 DevKit",
        "pick_label": "ESP32-C3 DevKitM-1",
        "name": "Canary Vision",
        "tagline": "Person detection on the camera module itself — only “someone is here” ever leaves the board.",
        "asset_stem": "canary-vision",
        "env": "canary-vision-default",
        "board": "esp32-c3-devkitm-1",
        "provisioning": "usb-secrets",
    },
    {
        "id": "securacv-canary-vision-c3-super-mini",
        "family": "vision",
        "board_label": "ESP32-C3 Super Mini",
        "pick_label": "C3 Super Mini (the thumbnail-sized one)",
        "name": "Canary Vision · C3 Super Mini",
        "tagline": "The Vision witness on the cheapest board in the hobby.",
        "asset_stem": "canary-vision-c3-super-mini",
        "env": "canary-vision-c3-super-mini",
        "board": "esp32-c3-devkitm-1",
        "provisioning": "usb-secrets",
    },
    {
        "id": "securacv-canary-vision-xiao-c3",
        "family": "vision",
        "board_label": "Seeed XIAO ESP32-C3",
        "pick_label": "XIAO ESP32-C3",
        "name": "Canary Vision · XIAO C3",
        "tagline": "The Vision witness on a Seeed XIAO ESP32-C3.",
        "asset_stem": "canary-vision-xiao-c3",
        "env": "canary-vision-xiao-c3",
        "board": "seeed_xiao_esp32c3",
        "provisioning": "usb-secrets",
    },
    {
        "id": "securacv-canary-vision-xiao-s3",
        "family": "vision",
        "board_label": "Seeed XIAO ESP32-S3",
        "pick_label": "XIAO ESP32-S3",
        "name": "Canary Vision · XIAO S3",
        "tagline": "The Vision witness on a Seeed XIAO ESP32-S3.",
        "asset_stem": "canary-vision-xiao-s3",
        "env": "canary-vision-xiao-s3",
        "board": "seeed_xiao_esp32s3",
        "provisioning": "usb-secrets",
    },
    {
        "id": "securacv-canary-sense",
        "family": "sense",
        "board_label": "Seeed XIAO ESP32-C6",
        "pick_label": "presence only",
        "name": "Canary Sense",
        "tagline": "Radar-native presence on 60 GHz mmWave — no camera, no mic.",
        "asset_stem": "canary-sense",
        "env": "canary-sense-default",
        "board": "seeed_xiao_esp32c6",
        "provisioning": "usb-secrets",
    },
    {
        "id": "securacv-canary-sense-wellbeing",
        "family": "sense",
        "board_label": "Seeed XIAO ESP32-C6",
        "pick_label": "with wellbeing (breathing/heartbeat)",
        "name": "Canary Sense · Wellbeing",
        "tagline": "The mmWave witness with breathing/heartbeat sensing — a distinct privacy surface.",
        "asset_stem": "canary-sense-wellbeing",
        "env": "canary-sense-wellbeing",
        "board": "seeed_xiao_esp32c6",
        "provisioning": "usb-secrets",
    },
    {
        "id": "securacv-canary-display-watch",
        "family": "display",
        "board_label": "XIAO ESP32-S3 + Seeed Round Display",
        "pick_label": "Watch Station — the round puck",
        "name": "Canary Watch Station",
        "tagline": "The bedside glance — your whole fleet on one calm round glass.",
        "asset_stem": "canary-display-watch",
        "env": "profile:watch",
        "board": "seeed_xiao_esp32s3",
        "provisioning": "on-glass",
    },
    {
        "id": "securacv-canary-display-dash",
        "family": "display",
        "board_label": "Waveshare 4.3 panel module",
        "pick_label": "Dash — the plain 4.3 wall panel",
        "name": "Canary Dash",
        "tagline": "The wall glass — quiet 4.3″ 800×480 truth for the whole house.",
        "asset_stem": "canary-display-dash",
        "env": "profile:dash",
        "board": "waveshare_esp32s3_lcd43",
        "provisioning": "on-glass",
    },
    {
        "id": "securacv-canary-display-dash-modes",
        # Arduino profile build (profile:modes) on the 4.3B — a SKU sibling
        # the Dash manifest lists under board.variants, not its board_id, so
        # the row says which one (see the PRODUCTS note above).
        "board_id": "waveshare-esp32s3-lcd43b",
        "family": "display",
        "board_label": "Waveshare 4.3B panel module",
        "pick_label": "Dash · Modes — the 4.3B multi-tool",
        "name": "Canary Dash · Modes",
        "tagline": "The 4.3B multi-tool — the fleet face plus the bench, demo, debug and arcade gears.",
        "asset_stem": "canary-display-dash-modes",
        "env": "profile:modes",
        "board": "waveshare_esp32s3_lcd43",
        "provisioning": "on-glass",
    },
    # The Nightstand Line boards (docs/hardware/display_nightstand_line.md).
    # Unlike the three profile-built displays above, these are PlatformIO-env
    # builds — the same envs firmware.yml compiles on every push — exported by
    # firmware-release.yml into the display staging layout (see its "Build
    # canary-display board envs" step). Board pins/geometry live in the env,
    # so there is no flavor_local.h staging to get wrong.
    {
        "id": "securacv-canary-display-dash7",
        "family": "display",
        "board_label": "Waveshare 7″ panel module",
        "pick_label": "Dash 7 — the 7″ big glass",
        "name": "Canary Dash 7",
        "tagline": "The 4.3″ Dash grown to 7″ — same quiet truth, room-scale glass.",
        "asset_stem": "canary-display-dash7",
        "env": "canary-display-dash7",
        "board": "esp32-s3-devkitc-1",
        "provisioning": "on-glass",
    },
    {
        # The SAME 7" board as the Dash 7, wearing the bedside personality:
        # clock hero + weather, a red clock-focus night face, and the
        # lantern. A distinct product because the OTA engine must never
        # cross-grade a bedroom glass into a wall dashboard.
        "id": "securacv-canary-display-nightstand7",
        "family": "display",
        "board_label": "Waveshare 7″ panel module",
        "pick_label": "Nightstand 7 — the 7″ bedside glass",
        "name": "Canary Nightstand 7",
        "tagline": "The 7″ glass turned toward the bed — a big quiet clock, the day's weather, and a night light that never lies about your fleet.",
        "asset_stem": "canary-display-nightstand7",
        "env": "canary-display-nightstand7",
        "board": "esp32-s3-devkitc-1",
        "provisioning": "on-glass",
    },
    {
        "id": "securacv-canary-display-nightstand-s3",
        "family": "display",
        "board_label": "Waveshare ESP32-S3-LCD-1.47 (USB-A stick)",
        "pick_label": "Nightstand — the 1.47″ USB-A stick",
        "name": "Canary Nightstand",
        "tagline": "The 1.47″ portrait glance with an ambient light — plugs straight into a USB port.",
        "asset_stem": "canary-display-nightstand-s3",
        "env": "canary-display-nightstand-s3",
        "board": "esp32-s3-devkitc-1",
        "provisioning": "on-glass",
    },
    {
        "id": "securacv-canary-display-touch169",
        "family": "display",
        "board_label": "Waveshare ESP32-S3-Touch-LCD-1.69",
        "pick_label": "Nightstand Touch \u2014 the 1.69\u2033 touch + battery board",
        "name": "Canary Nightstand Touch",
        "tagline": "The portrait glance you can touch \u2014 tap to peek, hold to acknowledge; runs on a battery.",
        "asset_stem": "canary-display-touch169",
        "env": "canary-display-touch169",
        "board": "esp32-s3-devkitc-1",
        "provisioning": "on-glass",
    },
    {
        # The flagship glance glass: the nightstand app on the 2.41" 450x600
        # AMOLED (true black is free, brightness is a panel command), with
        # FT6336 touch, RTC-trusted time and the SD deep archive. A distinct
        # product because the OTA engine must never cross-grade an AMOLED
        # panel into an ST7789 sibling (different glass entirely).
        "id": "securacv-canary-display-amoled241",
        "family": "display",
        "board_label": "Waveshare ESP32-S3-Touch-AMOLED-2.41",
        "pick_label": "Glance AMOLED — the 2.41″ AMOLED in the metal case",
        "name": "Canary Glance AMOLED",
        "tagline": "The flagship glance glass — true black, living color, touch, and the whole nightstand story.",
        "asset_stem": "canary-display-amoled241",
        "env": "canary-display-amoled241",
        "board": "esp32-s3-devkitc-1",
        "provisioning": "on-glass",
    },
    {
        "id": "securacv-canary-display-nightstand-c6",
        "family": "display",
        "board_label": "Waveshare ESP32-C6-LCD-1.47 (pin-header)",
        "pick_label": "Nightstand C6 — the 1.47″ pin-header board",
        "name": "Canary Nightstand C6",
        "tagline": "The 1.47″ portrait glance on the Wi-Fi 6 pin-header board — breadboard-friendly.",
        "asset_stem": "canary-display-nightstand-c6",
        "env": "canary-display-nightstand-c6",
        "board": "esp32-c6-devkitc-1",
        "provisioning": "on-glass",
    },
    {
        # The pocket C3 board wearing the kid-facing personality: a
        # 7-segment clock, the canary companion's timed visits, and the
        # lamp (warm orange / Rainbow / Moonbeam white) — with the
        # backlight duty hard-capped at 50% in the HAL (closed PETG pocket
        # case; a heat budget, not a preference). A distinct product
        # because the OTA engine must never cross-grade it into a fleet
        # nightstand (different SoC AND a different bedside promise).
        "id": "securacv-canary-display-nightlight-c3",
        "family": "display",
        "board_label": "Waveshare ESP32-C3-LCD-1.47 (pocket)",
        "pick_label": "Nightlight — the 1.47″ pocket clock + lamp",
        "name": "Canary Nightlight",
        "tagline": "A bedside clock with a friend living in it — a soft lamp, a 7-segment clock, and a canary who keeps your kid's rhythm.",
        "asset_stem": "canary-display-nightlight-c3",
        "env": "canary-display-nightlight-c3",
        "board": "esp32-c3-devkitm-1",
        "provisioning": "on-glass",
    },
]

# The family layer — how a ten-product line stays un-intimidating (the
# Arduino-IDE lesson in reverse: no 400-item board menu, no FQBN options).
# The picker shows FAMILIES (five, each a plain sentence); a family with
# more than one product asks ONE plain-language question (`pick`) and each
# product answers it with its `pick_label`. Detection does the rest — the
# chip guard plus the read flash size usually name the exact board before
# the user chooses anything. Validation below: every product belongs to
# exactly one listed family; a multi-product family must carry its question.
FAMILIES = [
    {
        "id": "canary",
        "name": "Canary",
        "pitch": "The all-rounder witness — full sensing plus the Home Assistant bridge.",
        # Four boards now answer this: the XIAO we build, and the three
        # already-in-a-drawer boards from the Phase 0 reach ports. The
        # question names what's VISIBLE (a camera, the silkscreen) rather
        # than the chip, because the chip guard has already narrowed it and
        # a classic ESP32 can't be told from its neighbor electrically.
        "pick": "Which board is in your hand?",
    },
    {
        "id": "wap",
        "name": "Canary WAP",
        "pitch": "Feels presence through the WiFi field itself — no camera.",
        "pick": None,
    },
    {
        "id": "vision",
        "name": "Canary Vision",
        "pitch": "Person detection on the camera module itself — events, never video.",
        "pick": "Which board is yours? (It's printed on the silkscreen.)",
    },
    {
        "id": "sense",
        "name": "Canary Sense",
        "pitch": "Radar-native presence on 60 GHz mmWave — no camera, no mic.",
        "pick": "Which sensing? Wellbeing adds breathing/heartbeat — a distinct privacy surface.",
    },
    {
        "id": "display",
        "name": "Canary Display",
        "pitch": "The fleet's face — it shows, it never watches.",
        "pick": "Which glass is in your hands?",
    },
]

# Provisioning copy — what happens after the flash, per scheme. This is the
# "what do I do now" the user needs, and it is true to the firmware: AP-based
# variants bring up their own WiFi to be set up from; the sensor variants
# seed WiFi/MQTT into NVS from the build's secrets and inherit it thereafter
# (docs/firmware_ota.md § canary-vision: generic release builds + NVS).
# ── Getting a cable onto the chip, per FAMILY ───────────────────────────────
# A property of how the board is PACKAGED, not of the firmware — which is why
# it lives here and not in the per-product rows. Only families whose flashing
# port is not simply "the port you can see" carry an entry; every other Canary
# is one cable and done, and inventing ceremony for those would be noise.
#
# This exists because the failure is silent and expensive: the user plugs into
# the port that is reachable, nothing appears in the browser's device chooser
# (or the wrong thing does), and the honest conclusion — "my board is dead" —
# is wrong. Both flashers render this BEFORE the connect step, because it is
# the one instruction that has to arrive before the cable does.
BOARD_ACCESS = {
    # Keyed by FAMILY or by PRODUCT id — product wins, because the classic
    # ESP32 boards sit in the same family as the XIAO (which needs no
    # ceremony at all) and would otherwise inherit or impose instructions
    # that are wrong for the other.
    "securacv-canary-esp32cam": {
        # The one board here with no USB connector of any kind. This is not a
        # quirk to soften: a user who plugs "the cable" into an ESP32-CAM
        # finds no cable fits, and the honest answer is that flashing it
        # needs a part they may not own.
        "headline": "No USB port — this board needs a serial adapter",
        "flash_port": "a USB-to-serial (UART) adapter you connect to the "
                      "board's U0T / U0R pins — 3.3 V logic",
        "other_port": "the 5V / GND header pins",
        "other_effect": "Those power the board but carry no data. There is no "
                        "port on an ESP32-CAM that a computer can talk to on "
                        "its own — the adapter is not optional.",
        "steps": [
            "Wire the adapter: its TX to the board's U0R, its RX to U0T, GND "
            "to GND, and 5V to 5V. (TX↔RX crossed — the commonest mistake is "
            "wiring them straight through.)",
            "Connect IO0 to GND with a jumper. This is what puts the chip in "
            "download mode; the ESP32-CAM has no BOOT button to do it for you.",
            "Plug the adapter into your computer, then tap RESET on the board.",
            "Flash. When it finishes, REMOVE the IO0 jumper and tap RESET "
            "again — leave it on and the board just re-enters download mode "
            "instead of running the firmware.",
        ],
        "enclosure_note": "The ESP32-CAM-MB backplane (the shield the board "
                          "clips into, often sold with it) does all of the "
                          "above with a USB port and its own buttons. If you "
                          "have one, use it — no wiring, no jumper.",
        "doc": "https://github.com/kmay89/securaCV/blob/main/firmware/boards/"
               "esp32cam-ai-thinker/README.md",
    },
    "securacv-canary-wroom": {
        # This one flashes normally — the note exists because the device the
        # browser offers is named after the bridge chip, not the board, and
        # "I don't see my ESP32" is the predictable stall.
        "headline": "Pick the serial adapter, not an “ESP32”",
        "flash_port": "the board's own micro-USB or USB-C port",
        "other_port": "—",
        "other_effect": "",
        "steps": [
            "Plug the board in with a USB DATA cable. (Charge-only cables are "
            "the other classic stall — they power the board and carry nothing.)",
            "In the browser's device chooser, pick the entry named after the "
            "bridge chip — CP2102, CH340, or similar. It will not say “ESP32”: "
            "the classic ESP32 has no USB of its own, so what your computer "
            "sees is the little adapter chip beside it.",
            "Flash. The adapter drives the boot pins for you — no buttons.",
        ],
        "enclosure_note": "",
        "doc": "https://github.com/kmay89/securaCV/blob/main/firmware/boards/"
               "esp32-wroom-devkit/README.md",
    },
    "sense": {
        # The 60 GHz radar kit is a carrier board with the XIAO seated in its
        # socket. Flashing always talks to the XIAO's own chip.
        "headline": "Two boards — the one that flashes is the XIAO",
        "flash_port": "the XIAO ESP32-C6's own USB-C — the small board seated "
                      "in the radar carrier's socket",
        "other_port": "the port you normally leave plugged in for power",
        "other_effect": "It powers the Canary, but it is not wired to the "
                        "ESP32-C6's USB — flashing from there either shows no "
                        "device at all or a device that isn't your Canary. "
                        "Nothing is harmed; it simply cannot work.",
        "steps": [
            "Find the XIAO — the small board seated in the radar carrier's "
            "socket — and plug a USB-C DATA cable into its port, not the big "
            "radar board's.",
            "If that port isn't reachable on your build, open the case to get "
            "to it (the stock kit case encloses it).",
            "Flash, then go back to the power port for everyday running.",
        ],
        # Do NOT send every Sense owner to a screwdriver: our own printed
        # radome routes the XIAO's port out through the bottom wall
        # (canary_sense_enclosure.scad — the opening is cut in back(), and the
        # sealed preset's `usb_cover` is a shallow weather RECESS around it,
        # also a cut, not a lid over it). Only enclosures that swallow the
        # XIAO need opening, and stripping printed M2 posts for no reason is a
        # real cost.
        "enclosure_note": "Printed the SecuraCV radome? The XIAO's USB-C comes "
                          "out through the bottom wall — nothing to open. "
                          "(A sealed build adds a shallow weather recess "
                          "around that opening, not a cover.)",
        # The radome rule is a real constraint on reassembly, for the people
        # who did have to open something.
        "reassembly": "If you did open it: keep the radar's front window clear "
                      "when you close it — no foil labels, no metal, nothing "
                      "added in front of the antenna. 60 GHz has to pass "
                      "through that face.",
        "doc": "https://github.com/kmay89/securaCV/blob/main/docs/hardware/"
               "canary_sense_ports_and_access.md",
    },
    "securacv-canary-display-watch": {
        # The Watch Station puck: the XIAO ESP32-S3 rides the Round Display's
        # back socket, USB-C pointing radially out through the drum's side
        # slot. The desk stand is a full-depth cradle — the drum sinks in far
        # enough to bury that slot (canary_watch_station.scad: pocket_dep
        # "buries the USB slot"), and the chin channel under the cradle
        # passes a cable that is already plugged, not a hand plugging one.
        # Keyed by product id: the rest of the display family plugs straight
        # in and must not inherit this ceremony.
        "headline": "In the desk stand the USB-C is buried — lift the drum "
                    "out first",
        "flash_port": "the XIAO ESP32-S3's own USB-C, through the drum's "
                      "side slot",
        "other_port": "—",
        "other_effect": "",
        "steps": [
            "Flash the bare display+XIAO stack, or undock the drum first — "
            "grip it through the saddle's open top and pull it forward; the "
            "detent clicks and it slides off the rails.",
            "Plug a USB-C DATA cable into the XIAO's port through the drum's "
            "side slot and flash.",
            "Dock the drum again with the cable already plugged — slide it "
            "back USB-down until it clicks; the lead runs down the chin "
            "pocket and through the channel under the cradle.",
        ],
        "enclosure_note": "Printed the SecuraCV desk stand? Its saddle "
                          "deliberately buries the side slot (13 mm of barrel "
                          "in the saddle is what keeps the puck from rocking), "
                          "and the chin pocket is cut for a 90-degree lead's "
                          "elbow, not a straight plug. The bare drum keeps the "
                          "slot reachable.",
        "doc": "https://github.com/kmay89/securaCV/blob/main/docs/hardware/"
               "enclosure/README.md",
    },
}

PROVISIONING = {
    # The all-rounder Canary (firmware/canary): a setup network and nothing
    # else — it compiles no Bluetooth setup door. Its network has a KEY, the
    # cv-… one its boot banner prints; "nothing to type" was false.
    "ap": "When it boots it raises a WiFi network of its own (SecuraCV-canary-XXXX) with a "
          "key it prints on its serial console at boot — join it and a setup page "
          "opens automatically.",
    # The WAP: the same setup network, plus the Bluetooth setup door (Improv
    # Wi-Fi, FULL profile — every shipped WAP image) the iPhone app walks
    # through. Lead with the door; the network stays as the fallback.
    "ap-door": "Power it on near the SecuraCV iPhone app and tap the card that appears — "
               "it hands over your WiFi in one tap. No iPhone? It also raises a WiFi "
               "network of its own (named for its kind, like SecuraCV-wap-XXXX) with a key it prints on its serial "
               "console at boot — join it and a setup page opens automatically.",
    "usb-secrets": "Fill in WiFi during the install and it’s written straight into the "
                   "chip’s settings region — the signed generic release then joins YOUR "
                   "network on first boot, no custom build needed. (Leave it empty and "
                   "the firmware falls back to its compiled defaults, exactly as before.)",
    "on-glass": "It sets itself up on its own glass: the screen walks you through WiFi "
                "and the fleet on first boot. Bake WiFi here during the install and it "
                "skips straight to meeting your Canaries.",
}


def provisioning_note(provisioning: str, door: bool) -> str:
    """The confirm card's one-line promise about first boot. Keyed by the
    provisioning kind, except that the two `ap` families differ in a way an
    owner feels at once: the WAP opens the Bluetooth setup door and the
    all-rounder Canary does not, so the WAP leads with the iPhone card.
    `door` is the catalog's setup_door (train_gated_setup_door): the build
    compiles the door AND the pinned train's images carry it, never the
    product's role."""
    if provisioning == "ap" and door:
        return PROVISIONING["ap-door"]
    return PROVISIONING[provisioning]


def arduino_feature_on(text: str, feature: str, who: str) -> bool:
    """Whether `feature` is ON in the WAP sketch's build_config.h for the build
    the release makes: arduino-cli names no profile and no hardware, so the
    file's own defaults apply (the `#if !defined(...)` fallbacks — FULL on the
    XIAO ESP32-S3). The feature's `#define` in the FULL block is evaluated by
    resolving each identifier through the FULL block's own defines and the
    default hardware block's (HW_HAS_BLE and friends); `&&`, `||`, `!` and
    parentheses over 0/1 are the whole grammar. Anything this cannot spell —
    a missing define, a token outside those blocks, any other operator — is a
    refusal, not a False: a wrong answer here sends an owner to wait for a
    card that never comes, or hides a door that is open."""
    def block(head_re: str) -> str:
        m = re.search(head_re + r"(.*?)(?=\n#(?:elif|else|endif)\b)", text, re.S)
        if not m:
            raise SystemExit(f"gen_flash.py: {who}: build_config.h has no block matching {head_re!r} — "
                             f"cannot derive {feature}; teach arduino_feature_on the new layout.")
        return m.group(1)
    if not re.search(r"#if !defined\(BUILD_PROFILE_MINIMAL\) && !defined\(BUILD_PROFILE_DEV\) && "
                     r"!defined\(BUILD_PROFILE_FULL\)\n(?:[^\n]*\n)*?#define BUILD_PROFILE_FULL\b", text):
        raise SystemExit(f"gen_flash.py: {who}: build_config.h no longer defaults to BUILD_PROFILE_FULL — "
                         f"the release's arduino-cli build names no profile, so {feature} cannot be derived.")
    if not re.search(r"#if !defined\(HARDWARE_XIAO_ESP32S3\) && !defined\(HARDWARE_XIAO_ESP32C3\)\n"
                     r"(?:[^\n]*\n)*?#define HARDWARE_XIAO_ESP32S3\b", text):
        raise SystemExit(f"gen_flash.py: {who}: build_config.h no longer defaults to HARDWARE_XIAO_ESP32S3 — "
                         f"{feature} cannot be derived without knowing the default board.")
    scopes = [block(r"#elif defined\(BUILD_PROFILE_FULL\)"), block(r"#elif defined\(HARDWARE_XIAO_ESP32S3\)")]

    def define_of(name: str) -> str | None:
        for scope in scopes:
            m = re.search(rf"(?m)^\s*#define\s+{re.escape(name)}\s+(.+?)\s*(?://.*)?$", scope)
            if m:
                return m.group(1).strip()
        return None

    def value(expr: str, depth: int) -> bool:
        if depth > 8:
            raise SystemExit(f"gen_flash.py: {who}: {feature} resolves through more than 8 defines — refusing.")
        tokens = re.findall(r"[A-Za-z_]\w*|\d+|&&|\|\||!|\(|\)", expr)
        if "".join(tokens).replace("&&", "").replace("||", "") != re.sub(r"\s+", "", expr).replace("&&", "").replace("||", ""):
            raise SystemExit(f"gen_flash.py: {who}: {feature}'s definition {expr!r} uses an operator this "
                             f"derivation does not evaluate — refusing rather than guessing.")
        py = []
        for t in tokens:
            if t == "&&":
                py.append(" and ")
            elif t == "||":
                py.append(" or ")
            elif t == "!":
                py.append(" not ")
            elif t in "()":
                py.append(t)
            elif t.isdigit():
                py.append("True" if int(t) else "False")
            else:
                d = define_of(t)
                if d is None:
                    raise SystemExit(f"gen_flash.py: {who}: {feature} depends on {t}, which neither the FULL "
                                     f"profile block nor the XIAO ESP32-S3 hardware block defines — refusing.")
                py.append("(" + ("True" if value(d, depth + 1) else "False") + ")")
        return bool(eval("".join(py), {"__builtins__": {}}, {}))  # only True/False/and/or/not/()

    d = define_of(feature)
    if d is None:
        raise SystemExit(f"gen_flash.py: {who}: the FULL profile block defines no {feature} — refusing to derive setup_door.")
    return value(d, 0)


def has_setup_door(project: str, env: str) -> bool:
    """Whether this product's build compiles the Bluetooth setup door
    (Improv Wi-Fi) — the source half of the catalog's `setup_door`, read
    from what the build compiles, never typed (train_gated_setup_door adds
    the pinned train's half). Both flashers gate the "leave the WiFi blank,
    your iPhone hands it over" note and the first-boot listener on it, so a
    product that wrongly says True sends an owner to wait for a card that
    never comes.

    PlatformIO envs (Sense, Vision): the env's resolved sections compile
    common/network/improv_ble.cpp through build_src_filter. The WAP's
    Arduino sketch: canary_wap.ino includes ble_improv.h, build_config.h
    turns FEATURE_IMPROV on in the FULL profile, and a build that names no
    profile — the release's arduino-cli build — is FULL. Displays and the
    all-rounder canary compile neither, and get False."""
    if env.startswith("arduino:"):
        sketches = list((REPO / project).glob("arduino/*/*.ino"))
        if not sketches:
            return False
        if '#include "ble_improv.h"' not in read(sketches[0]):
            return False
        cfg = sketches[0].parent / "build_config.h"
        if not cfg.exists():
            return False
        return arduino_feature_on(read(cfg), "FEATURE_IMPROV", f"{project} ({env})")
    if env.startswith("profile:"):
        return False
    sections = pio_sections(project)
    for sec in pio_section_chain(sections, f"env:{env}") | pio_section_chain(sections, "env"):
        filt = pio_value(sections.get(sec, ""), "build_src_filter") or ""
        if "improv_ble.cpp" in filt and not re.search(r"(?m)^\s*-<[^>]*improv_ble\.cpp>", filt):
            return True
    return False


def shared_runtime_config(project: str, name: str) -> list[Path]:
    """The runtime config a project takes from firmware/common/node: `name`
    there, when the project's env file compiles it, else nothing."""
    ini = REPO / "firmware/envs/platformio" / f"{Path(project).name}.ini"
    if ini.exists() and "+<../../../common/node/runtime_config.cpp>" in ini.read_text(encoding="utf-8"):
        return [REPO / "firmware/common/node" / name]
    return []


def wifi_scheme(project: str) -> str:
    """How this firmware reads its WiFi out of NVS — derived from the
    project's own source, never guessed. sense/vision runtime_config use
    Preferences getString (NVS string entries); the wap/canary family reads
    blobs. The flasher's seed writer must match or the firmware reads ''."""
    candidates = [REPO / project / "src/runtime_config.cpp",
                  *(REPO / project).glob("arduino/*/runtime_config.cpp"),
                  *shared_runtime_config(project, "runtime_config.cpp")]
    for rc in candidates:
        if rc.exists():
            text = rc.read_text(encoding="utf-8")
            # The credential loader reads via Preferences getString (nvs
            # string entries); "wifi_ssid" is the key it loads.
            if ".getString(" in text and '"wifi_ssid"' in text:
                return "string"
    return "blob"


def reads_broker(project: str) -> bool:
    """Whether this firmware takes its BROKER out of NVS — read from the
    project's own runtime_config, for the same reason wifi_scheme is: a
    hand-maintained list goes stale silently, and the failure it produces is
    invisible.

    This is deliberately independent of `provisioning`. Conflating the two is
    what broke the displays: they are provisioned `on-glass`, so the flasher
    gated their broker fields off and wrote empty strings — while
    canary-display's runtime_config.h carries mqtt_host/port/user/pass and
    mqtt_mgr.cpp reads them every boot. The result was a display that could
    never be told which hub to talk to: not by the flasher, which hid the
    fields, and not on the glass, whose portal only ever asked for WiFi.

    The flagship (firmware/canary) answers False, and rightly: it has no
    runtime_config.h, and its broker reader (lib/securacv_mqtt) takes
    mqtt_host as a blob and the port as a u32, where both flashers' NVS
    builders write a string and a u16 — a seed it would read as empty.
    tests/desktop_parity.test.js pins that reason.
    """
    candidates = [REPO / project / "include/canary/runtime_config.h",
                  *(REPO / project).glob("arduino/*/runtime_config.h"),
                  *shared_runtime_config(project, "canary/runtime_config.h")]
    for rc in candidates:
        if rc.exists():
            text = rc.read_text(encoding="utf-8")
            if "mqtt_host" in text and "mqtt_user" in text:
                return True
    return False


def project_source_text(project: str) -> str:
    """Every C/C++/Arduino source under the project, concatenated — the
    corpus the capability derivations grep (build products excluded)."""
    project_dir = REPO / project
    return "\n".join(
        path.read_text(encoding="utf-8", errors="replace")
        for path in sorted(project_dir.rglob("*"))
        if path.is_file()
        and not {".pio", "build", "dist"}.intersection(path.relative_to(project_dir).parts)
        and path.suffix.lower() in {".c", ".cc", ".cpp", ".h", ".hpp", ".ino"}
    )


def compiles_broker_tls_transport(project: str) -> bool:
    """Whether the firmware's own sources pull in the shared broker TLS
    transport (firmware/common/network/mqtt_transport.h — the
    WiFiClientSecure half of the CA / fingerprint / lab decision). Source
    evidence, like reads_broker(): the include line is the fact."""
    return bool(re.search(r'^\s*#\s*include\s+"network/mqtt_transport\.h"',
                          project_source_text(project), re.M))


def macro_test_form(project: str, macro: str) -> str | None:
    """How the firmware's own preprocessor tests `macro`: "defined" when
    every test asks whether it is defined (#ifdef / #ifndef / defined(MACRO)),
    "value" when any test reads its value (#if MACRO — where `=0` means the
    opposite of `=1`), None when no source line tests it at all (a flag no
    line reads changes nothing about the build)."""
    name = re.escape(macro)
    tests = [
        line for line in project_source_text(project).splitlines()
        if re.match(r"\s*#\s*(?:if|elif|ifdef|ifndef)\b", line) and re.search(rf"{name}(?![A-Za-z0-9_])", line)
    ]
    if not tests:
        return None
    for line in tests:
        rest = re.sub(rf"defined\s*\(?\s*{name}(?![A-Za-z0-9_])\s*\)?|#\s*ifn?def\s+{name}(?![A-Za-z0-9_])", " ", line)
        if re.search(rf"{name}(?![A-Za-z0-9_])", rest):
            return "value"
    return "defined"


def honors_broker_tls(project: str, env: str) -> bool:
    """Whether a provisioned `mqtt_tls` mode is HONORED by this build — the
    catalog's `broker_tls`, which both flashers gate their TLS controls on.

    True when the firmware reads its broker out of NVS (reads_broker), its
    sources compile the shared TLS transport, and this env does not build it
    out again with -DCANARY_MQTT_PLAIN_ONLY (the nightstand-c6: its OTA slot
    could not fit the transport, so mqtt_mgr.cpp REFUSES a non-zero mode at
    boot with the reason on its log — never a plain socket in its place).
    Offering a TLS mode for that board would seed one that cannot connect,
    so the flag is derived from the env's own build flags rather than kept
    by hand: a flavor that gains or loses the flag moves the catalog on the
    next generator run, and the drift gate names it.

    env_defines answers DEFINED-ness (the firmware asks `#if defined(...)`,
    so `=0` is plain-only too) and refuses a spelling it cannot parse. Were
    the firmware ever to test the macro's VALUE instead, that answer would
    be the wrong question, so this refuses then as well rather than guess.
    """
    if not reads_broker(project) or not compiles_broker_tls_transport(project):
        return False
    if not env_defines(project, env, "CANARY_MQTT_PLAIN_ONLY"):
        return True
    form = macro_test_form(project, "CANARY_MQTT_PLAIN_ONLY")
    if form == "value":
        raise SystemExit(
            f"gen_flash.py: {project} tests CANARY_MQTT_PLAIN_ONLY by VALUE (#if MACRO) but env {env} "
            f"defines it and this derivation only answers whether it is defined — teach env_defines the "
            f"value semantics (and the mirror in tests/desktop_parity.test.js) before deriving broker_tls.")
    # "defined": the source builds the transport out — a TLS mode is refused
    # at boot. None: the env sets a flag no source line reads, so the
    # transport is still compiled and honored.
    return form is None


# ── what the PINNED train carries, not just the working tree ────────────────
# Every capability derivation above reads the WORKING TREE, but the catalog
# describes the images at release_download — the fw-v<fw_train> tag. Between
# a firmware change and the version bump that ships it, the tree runs ahead of
# that release. The MQTT TLS transport landed in the tree five days after
# fw-v2.4.15 was cut, and the catalog went on marking Vision, Sense and the
# displays broker_tls for a 2.4.15 image with no TLS in it at all — so both
# flashers offered modes the installed firmware never reads (it ignores the
# key and connects plain, whatever was seeded).
#
# So a capability the sources show is offered only from the first train whose
# release images carry it: one row per capability, written by the bump that
# ships it, naming the file whose presence at a release tag is the evidence.
# A shallow CI checkout carries no tags, so the row is the authority there;
# where a clone DOES have the tags, corroborate_capability_trains() reads the
# evidence at every fw-v<train> tag and refuses a row the tags contradict.
#
# A row may name `also`: more files whose presence at a tag is the same
# evidence, each held to the tags the same way (the WAP's Bluetooth door is
# its own sketch's ble_improv.h, the Sense's and the Vision's the common
# improv_ble.h).
CAPABILITY_TRAINS = {
    "broker_tls": {
        "since": "2.4.16",
        "evidence": "firmware/common/network/mqtt_transport.h",
    },
    # The Bluetooth setup door (Improv Wi-Fi), the catalog's setup_door. It
    # shipped in 2.4.16: both files are absent at every tag through
    # fw-v2.4.15 and present from fw-v2.4.16 on.
    "ble_setup": {
        "since": "2.4.16",
        "evidence": "firmware/common/network/improv_ble.h",
        "also": ["firmware/projects/canary-wap/arduino/canary_wap/ble_improv.h"],
    },
}


def train_key(train: str) -> tuple[int, ...]:
    """'2.4.16' -> (2, 4, 16). Refuses any other spelling: a train this
    cannot order cannot be compared with a capability's first train."""
    if not isinstance(train, str) or not re.fullmatch(r"\d+(?:\.\d+)*", train):
        die(f"firmware train {train!r} is not dotted digits — the capability gate "
            f"(CAPABILITY_TRAINS) cannot order it")
    return tuple(int(part) for part in train.split("."))


def train_carries(capability: str, fw_train: str) -> bool:
    """Whether the release images of `fw_train` carry `capability`."""
    return train_key(fw_train) >= train_key(CAPABILITY_TRAINS[capability]["since"])


def corroborate_capability_trains() -> None:
    """Hold each CAPABILITY_TRAINS row to the release tags this clone has.

    For every local fw-v<digits> tag, the row's evidence file (and each of
    its `also` files) must exist at the tag exactly when the row says that
    train carries the capability: a `since` set too early (the bug this
    ledger exists for) or too late both fail here, by tag. No git, no
    repository, or no tags (a shallow CI checkout) means there is nothing to
    read, and the row stands as written — the catalog drift gate still pins
    what it produced."""
    try:
        listed = subprocess.run(
            ["git", "-C", str(REPO), "tag", "--list", "fw-v*"],
            capture_output=True, text=True, check=False)
    except OSError:
        return
    if listed.returncode != 0:
        return
    tags = [t for t in listed.stdout.split() if re.fullmatch(r"fw-v\d+(?:\.\d+)*", t)]
    for capability, row in CAPABILITY_TRAINS.items():
        for evidence in (row["evidence"], *row.get("also", ())):
            for tag in tags:
                train = tag[len("fw-v"):]
                present = subprocess.run(
                    ["git", "-C", str(REPO), "cat-file", "-e", f"{tag}:{evidence}"],
                    capture_output=True, check=False).returncode == 0
                if present != train_carries(capability, train):
                    die(f"CAPABILITY_TRAINS[{capability!r}] says {capability} arrives with "
                        f"{row['since']}, but {evidence} is "
                        f"{'present' if present else 'absent'} at {tag} — set `since` to the "
                        f"first release train whose tag carries it")


def train_gated_broker_tls(project: str, env: str, fw_train: str) -> tuple[bool, str | None]:
    """The catalog's (`broker_tls`, `broker_tls_from`) pair.

    broker_tls is honors_broker_tls() AND the pinned train carries the
    transport. broker_tls_from is set only when the sources honor TLS but the
    pinned train predates it — the train it arrives with — so the flashers
    can say THAT (the installed image would connect plain whatever mode was
    seeded) instead of the plain-only build's reason, which would be false."""
    if not honors_broker_tls(project, env):
        return False, None
    if train_carries("broker_tls", fw_train):
        return True, None
    return False, CAPABILITY_TRAINS["broker_tls"]["since"]


def train_gated_setup_door(project: str, env: str, fw_train: str) -> bool:
    """The catalog's `setup_door`: has_setup_door() (the build compiles the
    Bluetooth setup door) AND the pinned train's release images carry it
    (CAPABILITY_TRAINS["ble_setup"]). Both flashers' "leave the WiFi blank,
    your iPhone hands it over" note, the confirm card's provisioning_note
    and the done card's hatch read it, so a train that predates the door
    never sends an owner to wait for a card its image cannot show."""
    return has_setup_door(project, env) and train_carries("ble_setup", fw_train)

# Post-flash "hatching" copy. This lives in the generated catalog instead of
# desktop/web UI branches so every flasher surface can share the same first-use
# promise, and CI's catalog drift gate catches missing metadata for new products.
HATCH_MOMENTS = {
    # The all-rounder Canary (firmware/canary): no Bluetooth setup door, so
    # the setup network IS the first step — with its key, which the board
    # prints on its serial console (the Password line of its boot banner).
    "ap": {
        "kicker": "Canary hatched",
        "title": "Your Canary is on its perch.",
        "body": "The magical first proof is local and physical: join its setup network with the key it printed, open the dashboard, then make one harmless signal it can witness.",
        "steps": [
            "Join the SecuraCV-canary-XXXX Wi-Fi network it creates, using the key it prints on its serial console at boot (cv-…, the Password line of its boot banner) — the setup page opens on its own; if not, open canary.local.",
            "Tap Identify so the bird blinks and chirps — you know this is the board in your hand.",
            "Knock once near it or use the acoustic self-test card; Home Assistant automations are not fired by the self-test.",
        ],
    },
    # The WAP: the Bluetooth setup door first (the iPhone card), the setup
    # network — with its key — as the fallback. The two flashers print the
    # key off the board's own first-boot line when they hear it.
    "ap-door": {
        "kicker": "Canary hatched",
        "title": "Your Canary is on its perch.",
        "body": "The magical first proof is local and physical: hand it your Wi-Fi from your phone, open the dashboard, then make one harmless signal it can witness.",
        "steps": [
            "Open the SecuraCV iPhone app near it and tap the card that appears — it hands over your Wi-Fi.",
            "No card? Join the Wi-Fi network it creates (SecuraCV-wap-XXXX, SecuraCV-sense-XXXX or SecuraCV-vision-XXXX), using the key it prints on its serial console at boot (cv-… on a WAP; eight characters on a Sense or Vision) — the setup page opens on its own; if not, open canary.local.",
            "Tap Identify so the bird blinks and chirps — you know this is the board in your hand.",
            "Knock once near it or use the acoustic self-test card; Home Assistant automations are not fired by the self-test.",
        ],
    },
    "vision": {
        "kicker": "Vision Canary hatched",
        "title": "Your Vision Canary is waking up.",
        "body": "Give it one visible, privacy-safe thing to notice immediately: presence only, no faces and no saved frames.",
        "steps": [
            "If you have not flashed the Grove Vision AI V2 module yet, move the USB-C cable to the module port and flash the pinned model.",
            "Put the board where it can see a doorway, then walk through once.",
            "Open Home Assistant and watch the presence entity flip to detected, then clear.",
        ],
    },
    "sense": {
        "kicker": "Sense Canary hatched",
        "title": "Your Sense Canary is listening with radar.",
        "body": "The first satisfying test is motion in empty air: no camera, no mic, just the mmWave witness waking up.",
        "steps": [
            "Power it from the room where it will live and wait for Home Assistant discovery.",
            "Stand still for a breath, then walk past it at normal speed.",
            "Watch presence flip in Home Assistant.",
        ],
    },
    "sense-wellbeing": {
        "kicker": "Wellbeing Canary hatched",
        "title": "Your Sense Wellbeing Canary is listening with radar.",
        "body": "Prove ordinary presence first, then let the gentler wellbeing signal settle before trusting breathing/heartbeat tiles.",
        "steps": [
            "Power it from the room where it will live and wait for Home Assistant discovery.",
            "Walk past it once and watch presence flip in Home Assistant.",
            "Sit still after the presence card is stable; then watch the wellbeing tile settle into its first breathing/heartbeat reading.",
        ],
    },
    "display": {
        "kicker": "Display hatched",
        "title": "Your glass is waking up.",
        "body": "First light is the whole setup: the display guides you from its own screen — no app, no account, and it never reboot-loops on a fresh network.",
        "steps": [
            "Watch the splash land, then the hello: a fresh display shows a join QR on its own glass (a device-unique setup network).",
            "Scan the QR with your phone — the setup page opens by itself; pick your home Wi-Fi and you're done typing.",
            "The fleet face fades in and every Canary on your broker appears on its own — retained topics, no pairing, ever.",
        ],
    },
    "display-modes": {
        "kicker": "Display hatched — with gears",
        "title": "Your glass is waking up, and it's a multi-tool.",
        "body": "Same first light as any display — plus four extra gears a reboot away, each with a 3-second hold to come home.",
        "steps": [
            "Watch the splash land, then the hello: a fresh display shows a join QR on its own glass (a device-unique setup network).",
            "Scan the QR with your phone — the setup page opens by itself; pick your home Wi-Fi and the fleet face fades in.",
            "Open Settings → modes to find the gears: the peripheral bench, the scripted demo, on-glass diagnostics, and the arcade. Hold the glass 3 s in any of them to return to the fleet face.",
        ],
    },
}


def hatch_kind(product_id: str, provisioning: str, door: bool) -> str:
    """Which HATCH_MOMENTS card this product's done screen shows. An `ap`
    product leads with the iPhone card ("ap-door") exactly when `door`, the
    catalog's setup_door (train_gated_setup_door), says the pinned image
    opens the Bluetooth setup door."""
    if "display" in product_id:
        return "display-modes" if "modes" in product_id else "display"
    if provisioning == "ap" and door:
        return "ap-door"
    if "sense-wellbeing" in product_id:
        return "sense-wellbeing"
    if "sense" in product_id:
        return "sense"
    if "vision" in product_id:
        return "vision"
    return provisioning


# ── about & legal: parsed, never typed ──────────────────────────────────────
# The settings/about panel's facts come from the files of record: the repo
# LICENSE names the license, each vendored module's PROVENANCE.txt names its
# package, version and license (md5 carries its terms in its own header).
# A moved or reworded source fails the build instead of shipping a wrong
# credit — same honesty rule as everything else here.

LICENSE_FILE = REPO / "LICENSE"
VENDOR_DIR = CANARY_LOCAL / "assets/vendor"
# The four modules the flasher page actually loads (the SRI import-map set).
FLASHER_VENDORS = ["esptool-js", "md5", "ed25519", "qrcode"]


def about_block() -> dict:
    lic_text = read(LICENSE_FILE)
    if "Apache License" in lic_text and "Version 2.0" in lic_text:
        license_name = "Apache-2.0"
    elif "MIT" in lic_text.splitlines()[0]:
        license_name = "MIT"
    else:
        die("LICENSE not recognized — teach about_block() its name")

    vendors = []
    for v in FLASHER_VENDORS:
        d = VENDOR_DIR / v
        prov = d / "PROVENANCE.txt"
        if prov.exists():
            text = read(prov)
            pkg = re.search(r"package:\s*(\S+)", text)
            lic = re.search(r"license:\s*([^\n(]+)", text)
            if not pkg or not lic:
                die(f"vendor {v}: PROVENANCE.txt missing package/license lines")
            vendors.append({"name": v, "package": pkg.group(1),
                            "license": lic.group(1).strip(),
                            "file": f"assets/vendor/{v}/PROVENANCE.txt"})
        else:
            # md5 carries its terms in its own file header.
            src = next(d.glob("*.js"), None)
            if not src or "Licensed under the MIT license" not in read(src):
                die(f"vendor {v}: no PROVENANCE.txt and no recognizable in-file license")
            vendors.append({"name": v, "package": "blueimp JavaScript-MD5",
                            "license": "MIT",
                            "file": f"assets/vendor/{v}/{src.name}"})

    return {
        "product": "The Canary Nursery — the SecuraCV browser flasher",
        "copyright": "© 2026 Errer Labs / SecuraCV",
        "license": {"name": license_name, "file": "LICENSE"},
        "source": f"https://github.com/{REPO_SLUG}",
        "privacy": "Everything on this page runs locally: firmware images come "
                   "from the pinned signed release, and nothing about you or "
                   "your board is sent anywhere. What this page remembers (an "
                   "optional saved WiFi, the session roster, the chirps choice) "
                   "lives only in this browser and is yours to clear below.",
        "vendors": vendors,
    }


# ── parity: every Canary proves itself TWO ways ─────────────────────────────
# One real proof (live, over the cable or on the glass) and one emulated twin
# (a lab page that shows the same behavior with no hardware in hand) — per
# ROLE, within each board's honest abilities. The done card renders this
# uniformly, and a test enforces that no product ships without both. Twin
# pages are checked to exist at generation time, so a moved page fails the
# build instead of shipping a dead link.
PROVE = {
    "canary": {
        "real": {"kind": "monitor",
                 "label": "Watch it boot & prove itself →",
                 "how": "The live monitor: boot log, the signed self-manifest (j), "
                        "health score and temperature — from the board's own mouth."},
        "emulated": {"href": "homeassistant.html",
                     "label": "🧪 the emulated twin — its Home Assistant life",
                     "how": "The Hub lab: the exact entities, cards and automations this "
                            "Canary raises, simulated from the same generated data."},
    },
    "wap": {
        "real": {"kind": "bench-field",
                 "label": "🌊 Feel the field — the live WiFi bench →",
                 "how": "The field bench: RF events, device counts, and the CSI stir "
                        "meter, live off the USB console."},
        "emulated": {"href": "wap.html",
                     "label": "🧪 the emulated twin — the guided WAP walkthrough",
                     "how": "The WAP lab: the same sensing pipeline and first-boot "
                            "story, simulated from the firmware's own facts."},
    },
    "vision": {
        "real": {"kind": "bench-camera",
                 "label": "👁 See through it — the camera bench →",
                 "how": "The module bench (the camera's OWN USB-C port): live frames, "
                        "boxes, the confidence meter and the two on-module dials."},
        "emulated": {"href": "vision.html",
                     "label": "🧪 the emulated twin — firmware-backed detection",
                     "how": "The Vision lab: the real detection math compiled for the "
                            "browser, running on a staged scene."},
    },
    "sense": {
        "real": {"kind": "bench-radar",
                 "label": "👋 Feel it sense — the live radar bench →",
                 "how": "The radar bench: presence, bands, count — and on Wellbeing, "
                        "live breathing and heart rate — off the USB console."},
        "emulated": {"href": "senselab.html",
                     "label": "🧪 the emulated twin — the Sense Lab bench",
                     "how": "The Sense Lab: the real presence/vitals FSMs ported to the "
                            "browser, with every reflex on a slider."},
    },
    "display": {
        "real": {"kind": "glass",
                 "label": "Watch the glass — it comes alive",
                 "how": "The proof is the screen itself: splash, then the face, then "
                        "the on-glass wizard. Touch works."},
        "emulated": {"href": "fleet.html",
                     "label": "🧪 the 1:1 twin — the same firmware, in the browser",
                     "how": "The fleet page boots the REAL display firmware compiled to "
                            "WASM — the pixels here are the pixels the glass shows. The "
                            "listening 4.3C variant gets its own does/doesn't mic bench "
                            "at dash-mic.html — same decision core, drift-locked."},
    },
}


def emulator_twin_ids() -> set:
    """Registry ids that really do boot a committed WASM twin.

    A display only has a twin if registry.json gives it an `emulator`
    module — that is the same gate displays_block() uses, so the two can
    never disagree about what exists."""
    reg = json.loads(read(REGISTRY))
    return {d["id"] for d in reg["devices"]
            if d.get("kind") == "display" and d.get("emulator")}


# Displays with no WASM twin of their own that DO have an honest stand-in:
# the same glass running a sibling build. Aliasing is only legitimate when
# the twin shows the same face — so it is spelled out here, per product,
# rather than guessed from a substring.
#
# Deliberately NOT aliased: canary-display-nightstand7. It shares the 7"
# glass with dash7 but its whole point is a DIFFERENT face (the bedside
# clock, not the wall dashboard), so the dash7 twin would misrepresent it.
# It gets a link when its own emulator target lands.
#
# canary-display-nightlight-c3 needs no alias either: it shares the 1.47"
# portrait format with the nightstand sticks but wears the nightlight face
# (7-segment clock + companion + lamp), so the nightstand twin would
# misrepresent it — and since sweep A54 it has its own flavor, linked
# through the Lab card its manifest names (`lab.card: canary-nightlight`).
TWIN_ALIASES = {
    # the modes build is the dash plus its bench/demo/debug gears
    "canary-display-dash-modes": "canary-display-dash",
    # the C6 stick's glass IS the S3 stick's, same 172x320 portrait face
    "canary-display-nightstand-c6": "canary-display-nightstand-s3",
}


def prove_block(role: str, product_id: str, lab_card: str | None = None) -> dict:
    p = {k: dict(v) for k, v in PROVE[role].items()}  # deep-ish copy per product
    if role == "display":
        # Deep-link straight to THIS display's sheet (registry ids drop the
        # securacv- prefix: canary-display-watch / canary-display-dash, or
        # the card the claiming manifest names in `lab.card` where the two
        # differ: the Nightlight's product is
        # securacv-canary-display-nightlight-c3, its card canary-nightlight)
        # — but ONLY to a twin that actually exists. `fleet.html#<id>` with no
        # registry entry silently lands on the generic gallery while the copy
        # promises "the same firmware, in the browser": an overclaim (brief
        # §4: don't oversell). Three honest outcomes instead of one lie:
        #   own twin  -> the 1:1 link, unchanged
        #   alias     -> the sibling's twin, and the copy SAYS it's a sibling
        #   neither   -> no emulated link at all; the glass is still the proof
        rid = lab_card or product_id.replace("securacv-", "")
        twins = emulator_twin_ids()
        if rid in twins:
            p["emulated"]["href"] = "fleet.html#" + rid
        elif TWIN_ALIASES.get(rid) in twins:
            alias = TWIN_ALIASES[rid]
            p["emulated"]["href"] = "fleet.html#" + alias
            p["emulated"]["label"] = ("🧪 the closest twin — the same glass, "
                                      "its sibling build")
            p["emulated"]["how"] = (
                "This board has no WASM build of its own yet, so the twin runs the "
                "sibling that shares its glass and its face. The pixels and the "
                "behavior are right; the build id on screen is the sibling's.")
        else:
            p.pop("emulated")
            return p
    page = p["emulated"]["href"].split("#")[0]
    if not (CANARY_LOCAL / page).exists():
        die(f"prove twin page missing: {page} (role {role})")
    return p


# ── waiting is learning: the coach's lesson deck ────────────────────────────
# Shown (optionally, dismissibly) while the long operations run — a safety
# copy takes a minute, a full erase takes a while, and that minute can leave
# the user knowing more than they arrived with. `stage` tags are matched
# against the words the live progress stages actually use ("saving a safety
# copy…", "downloading", "erasing", "writing firmware"); "any" fills the
# gaps. Every fact below is real and grounded in this repo — the coach
# teaches, it never invents.
LESSONS = [
    {"id": "backup-undo", "stage": "safety copy",
     "title": "This copy is your undo button",
     "body": "Right now every byte on the chip — firmware, settings, identity key, "
             "witness diary — is being read into one file in your downloads. Restore "
             "it any time from Advanced and the board rewinds to this exact moment."},
    {"id": "backup-harmless", "stage": "safety copy",
     "title": "Reading can’t hurt anything",
     "body": "A backup only reads. The witness chain, your settings, the firmware — "
             "all untouched. That’s why the Nursery does it automatically: all upside."},
    {"id": "dl-layers", "stage": "download",
     "title": "One file, three layers",
     "body": "A factory image is really three things fused together: a tiny second-stage "
             "bootloader, a partition table (the chip’s floor plan), and the firmware "
             "itself. The release pipeline merges them so a blank chip boots from zero."},
    {"id": "dl-pinned", "stage": "download",
     "title": "Pinned, never “latest”",
     "body": "The flasher fetches from the exact release tag for this firmware train — "
             "never from “latest”, which any newer release of anything could shadow. "
             "Reproducible today, reproducible in five years."},
    {"id": "verify-sha", "stage": "authentic",
     "title": "The checksum handshake",
     "body": "Your browser just computed the download’s SHA-256 and compared it against "
             "the fingerprint published in the release — before writing a single byte. "
             "After the write, the chip computes its own MD5 over what actually landed."},
    {"id": "verify-sig", "stage": "authentic",
     "title": "A signature that can’t be stripped",
     "body": "Once a release key is in force, an official image without a valid Ed25519 "
             "signature is refused outright — because a tampered manifest could always "
             "strip a signature. Failing closed is the whole point."},
    {"id": "erase-what", "stage": "erase",
     "title": "What a full erase really is",
     "body": "Every flash cell returns to its blank state (all ones). Settings, WiFi, "
             "witness history — gone by design. On first boot the firmware mints a "
             "fresh identity key and starts a brand-new diary."},
    {"id": "write-nobrick", "stage": "writ",
     "title": "Why you can’t brick it",
     "body": "The chip’s first-stage bootloader lives in mask ROM — etched at the "
             "factory, physically unwritable. Whatever happens to the flash, the ROM "
             "can always drop back into download mode and take a fresh image."},
    {"id": "write-nvs", "stage": "writ",
     "title": "NVS — the chip’s settings drawer",
     "body": "One small region holds key-value settings: WiFi, the detection dials, "
             "the radar reflexes. It’s exactly where your choices from the confirm "
             "card are being baked right now, in the same pass as the firmware."},
    {"id": "write-ab", "stage": "writ",
     "title": "Two slots, zero drama",
     "body": "The floor plan keeps two firmware slots. Over-the-air updates write the "
             "spare slot and only flip when it verifies — a failed update just boots "
             "the old one. The update counter you saw at hello counts those flips."},
    {"id": "write-witness", "stage": "writ",
     "title": "The diary and the deep install",
     "body": "This Canary keeps a tamper-evident hash diary. Over-the-air updates "
             "never touch it — they swap firmware slots and nothing else. A USB "
             "factory install like this one is deeper: it starts the settings "
             "region over, where the identity key and the diary’s chain state "
             "live, so the board starts a new chain under a new key. Visible "
             "by design — a new chain reads as a new chain, never as silently "
             "missing evidence."},
    {"id": "any-chip-board", "stage": "any",
     "title": "Chip vs. board",
     "body": "The CHIP is the silicon (ESP32-S3, -C3, -C6); the BOARD is the little "
             "PCB it sits on (a XIAO, a Waveshare). The chip guard reads the silicon "
             "itself, so a board can never be handed another chip’s firmware."},
    {"id": "any-baud", "stage": "any",
     "title": "Why the speed varies",
     "body": "Bytes move at the fastest rate your cable can carry — the Nursery starts "
             "quick and steps down by itself if the link stumbles. Speed never costs "
             "correctness: every byte is verified after, at any speed."},
    {"id": "any-manifest", "stage": "any",
     "title": "The board can prove itself",
     "body": "After the install, press the monitor’s “self-manifest” key (j): the "
             "running firmware answers with a signed statement of what it is — "
             "version, identity, health score, even its temperature."},
]


# ── the epic layer: roles, dials, reflexes, displays, per-setting help ──────
# Same honesty rule as everything above: every number below is PARSED out of
# the firmware tree (config.h / detect_config.h / registry.json / the lab's
# own drift-gated vision.json), never typed here and hoped true.

# The Vision's and the Sense's dials below are read with _tooling.read_const:
# comments are not code, a name defined once, a plain decimal literal, and a
# refusal otherwise (sweep F313; moved there so gen_vision.py and
# vision.test.js read the same constants by the same rule, F369).


def product_role(pid: str) -> str:
    """Mirror of flash-core.js productRole — one word per board family."""
    if re.search(r"display|watch|dash", pid):
        return "display"
    if "sense" in pid:
        return "sense"
    if "vision" in pid:
        return "vision"
    if "wap" in pid:
        return "wap"
    return "canary"


# The project config owns the four first-boot seeds detect_config.cpp loads
# (sweep F313, F182's follow-up); the flavor config under firmware/configs/ no
# longer copies them.
VISION_CONFIG_H = REPO / "firmware/projects/canary-vision/include/canary/config.h"
VISION_BOUNDS = REPO / "firmware/projects/canary-vision/include/canary/detect_config.h"
VISION_LAB = CANARY_LOCAL / "devices/vision.json"


def vision_detect_block() -> dict:
    """The Vision's four runtime dials: defaults from the project config.h
    (the compiled seeds detect_config.cpp falls back to before NVS holds a
    value), bounds from detect_config.h (the clamps the setters enforce), and
    the room presets from the lab's own drift-gated vision.json — the exact
    values the Home Assistant numbers write, now bakeable at flash time
    (NVS namespace "securacv": det_target u8, det_score u8, det_lost u32,
    det_dwell u32 — detect_config.cpp)."""
    defaults = {
        "target": read_const(VISION_CONFIG_H, "PERSON_TARGET", read),
        "score": read_const(VISION_CONFIG_H, "SCORE_MIN", read),
        "lost_ms": read_const(VISION_CONFIG_H, "LOST_TIMEOUT_MS", read),
        "dwell_ms": read_const(VISION_CONFIG_H, "DWELL_START_MS", read),
    }
    bounds = {
        "score": [read_const(VISION_BOUNDS, "DETECT_SCORE_MIN_LO", read),
                  read_const(VISION_BOUNDS, "DETECT_SCORE_MIN_HI", read)],
        "target": [0, 255],
        "lost_ms": [read_const(VISION_BOUNDS, "DETECT_LOST_MS_LO", read),
                    read_const(VISION_BOUNDS, "DETECT_LOST_MS_HI", read)],
        "dwell_ms": [read_const(VISION_BOUNDS, "DETECT_DWELL_MS_LO", read),
                     read_const(VISION_BOUNDS, "DETECT_DWELL_MS_HI", read)],
    }
    lab = json.loads(read(VISION_LAB))
    presets = [{
        "id": "ships",
        "icon": "🐤",
        "title": "As it ships",
        "blurb": "The firmware’s own defaults — balanced for a first bring-up. "
                 "Pick nothing and this is what you get.",
        "values": dict(defaults),
    }]
    for uc in lab["placement"]["use_cases"]:
        presets.append({
            "id": uc["id"],
            "icon": uc.get("icon", "·"),
            "title": uc["title"],
            "blurb": uc["blurb"],
            "values": {
                "score": uc["preset"]["score"],
                "lost_ms": uc["preset"]["lost_ms"],
                "dwell_ms": uc["preset"]["dwell_ms"],
            },
        })
    return {
        "note": "These are the SAME four numbers Home Assistant tunes live later "
                "(cfg/*/set → NVS). Baking a preset here just means the Canary is "
                "already dialed for its room on first boot — nothing is locked in.",
        "nvs": {"namespace": "securacv",
                "keys": {"target": "det_target", "score": "det_score",
                         "lost_ms": "det_lost", "dwell_ms": "det_dwell"}},
        "defaults": defaults,
        "bounds": bounds,
        "presets": presets,
    }


SENSE_CFG = {
    "default": REPO / "firmware/configs/canary-sense/default/config.h",
    "wellbeing": REPO / "firmware/configs/canary-sense/wellbeing/config.h",
}

SENSE_CONFIG_H = REPO / "firmware/projects/canary-sense/include/canary/sense_config.h"

SENSE_KNOBS = [
    # (id, macro, nvs key, bounds macros stem, unit, console name, flavor)
    # flavor None = both builds carry it. The NVS keys and bounds come from
    # sense_config.{h,cpp} — the runtime twin of vision's detect_config.
    # The console name is the token the firmware's USB serial tuning console
    # answers to (`set <name> <value>`, common/console/tuning_console.h) —
    # carried here so both flashers wire their sliders to the same words.
    ("present_debounce_ms", "CS_PRESENT_DEBOUNCE_MS", "sns_debounce", "SENSE_DEBOUNCE_MS", "ms", "debounce", None),
    ("clear_timeout_ms", "CS_CLEAR_TIMEOUT_MS", "sns_clear", "SENSE_CLEAR_MS", "ms", "clear", None),
    ("stall_timeout_ms", "CS_RADAR_STALL_MS", "sns_stall", "SENSE_STALL_MS", "ms", "stall", None),
    ("range_near_cm", "CS_RANGE_NEAR_CM", "sns_near", "SENSE_NEAR_CM", "cm", "near", None),
    ("range_mid_cm", "CS_RANGE_MID_CM", "sns_mid", "SENSE_MID_CM", "cm", "mid", None),
    ("vitals_lock_ms", "CS_VITALS_LOCK_MS", "sns_vlock", "SENSE_VLOCK_MS", "ms", "vlock", "wellbeing"),
    ("vitals_lost_ms", "CS_VITALS_LOST_MS", "sns_vlost", "SENSE_VLOST_MS", "ms", "vlost", "wellbeing"),
    ("breath_min_bpm", "CS_BREATH_MIN_BPM", "sns_bmin", "SENSE_BREATH_MIN", "bpm", "breath_min", "wellbeing"),
    ("breath_max_bpm", "CS_BREATH_MAX_BPM", "sns_bmax", "SENSE_BREATH_MAX", "bpm", "breath_max", "wellbeing"),
    ("heart_min_bpm", "CS_HEART_MIN_BPM", "sns_hmin", "SENSE_HEART_MIN", "bpm", "heart_min", "wellbeing"),
    ("heart_max_bpm", "CS_HEART_MAX_BPM", "sns_hmax", "SENSE_HEART_MAX", "bpm", "heart_max", "wellbeing"),
]

# Room presets for the radar — authored here (like the hatch moments), values
# guided by the Sense pages' raise-it-when/lower-it-when playbook and bounded
# by sense_config.h (asserted below, so an out-of-range preset can't ship).
# "As it ships" is prepended at build time and writes nothing.
#
# A preset with "only": "wellbeing" is skipped on the presence-only build —
# the pet-vitals presets (dog, human sleep) tune the breath/heart bands, which
# don't exist without -DCANARY_SENSE_VITALS, so offering them there would be a
# lie. The mouse preset carries no vitals values (a mouse's heart/breath sit
# far outside this human-tuned module's reported range — see the mouse_cage
# help topic), so it applies to both builds as a pure movement/wake-sleep tune.
SENSE_PRESETS = [
    {
        "id": "bedside", "icon": "🛏",
        "title": "Bedside / sleep watch",
        "blurb": "Slow to alarm, steady through stillness. Longer debounce and clear "
                 "ride out turning-over; tighter bands match a bed two steps away; "
                 "vitals lock waits for a genuinely settled signal.",
        "values": {"present_debounce_ms": 500, "clear_timeout_ms": 5000,
                   "range_near_cm": 100, "range_mid_cm": 250,
                   "vitals_lock_ms": 6000, "vitals_lost_ms": 8000},
    },
    {
        "id": "living", "icon": "🛋",
        "title": "Living room / shared space",
        "blurb": "Occupancy over motion: a long clear timeout rides through reading "
                 "and TV stillness; wider bands cover the whole room.",
        "values": {"present_debounce_ms": 300, "clear_timeout_ms": 4000,
                   "range_near_cm": 200, "range_mid_cm": 450},
    },
    {
        "id": "hall", "icon": "🚶",
        "title": "Hallway / corridor",
        "blurb": "People transit fast — a short debounce catches them, a snappy "
                 "clear frees the room the moment they’re gone.",
        "values": {"present_debounce_ms": 200, "clear_timeout_ms": 800,
                   "range_near_cm": 150, "range_mid_cm": 350},
    },
    {
        "id": "workshop", "icon": "🧰",
        "title": "Garage / workshop",
        "blurb": "Machinery shakes the air: a longer debounce shrugs off vibration "
                 "phantoms; a far mid band covers the long room.",
        "values": {"present_debounce_ms": 600, "clear_timeout_ms": 2000,
                   "range_near_cm": 150, "range_mid_cm": 500},
    },
    # ── pet & sleep-watch presets ──
    # Movement-based wake/sleep for a caged small rodent. Cage-mount, very
    # close range, so the whole cage is the "near" band. This is a PRESENCE
    # tune, not vitals: mmWave presence confirms a live, MOVING occupant, so
    # for a fixed cage "present" reads as awake/active and sustained stillness
    # reads as settled/asleep. A short debounce catches a brief scurry; a
    # multi-second clear waits for genuine stillness before calling it asleep.
    # No breath/heart bands — a mouse's rates are far outside what this
    # human-tuned module reports (see the mouse_cage help topic).
    {
        "id": "mouse_cage", "icon": "🐭",
        "title": "Mouse / small-pet cage — wake & sleep",
        "blurb": "Cage-mounted movement watch for a small rodent. Reads activity "
                 "vs. stillness for wake/sleep — not heart or breathing (a mouse’s "
                 "rates are far above what this module can read). Close mount, "
                 "the whole cage is one band.",
        "values": {"present_debounce_ms": 250, "clear_timeout_ms": 3000,
                   "range_near_cm": 50, "range_mid_cm": 100},
    },
    # Resting/sleeping-dog vitals for a kennel or crate. A calm dog’s heart
    # (≈50–160 bpm) and breathing (≈8–35 /min) overlap the human bands this
    # module was tuned for, so a settled dog within ~1.5 m reads like a human
    # torso. Wider bands than the human presets cover small-breed heart rates
    # and a dog’s faster resting breathing; longer lock windows suit an animal
    # that holds still in bursts. Panting or moving breaks the lock, same as a
    # fidgeting person — this is a resting/sleeping monitor.
    {
        "id": "dog_kennel", "icon": "🐕", "only": "wellbeing",
        "title": "Dog kennel / crate — resting heart & breathing",
        "blurb": "Breathing- and heart-rate watch for a resting or sleeping dog in "
                 "a kennel. Bands widened for a dog (heart ~50–160, breath ~8–40); "
                 "lock waits for a genuinely settled signal. Best for a calm, single "
                 "dog within ~1.5 m — panting or pacing breaks the lock.",
        "values": {"present_debounce_ms": 400, "clear_timeout_ms": 5000,
                   "range_near_cm": 120, "range_mid_cm": 300,
                   "vitals_lock_ms": 6000, "vitals_lost_ms": 8000,
                   "breath_min_bpm": 8, "breath_max_bpm": 40,
                   "heart_min_bpm": 45, "heart_max_bpm": 160},
    },
    # Human sleep/wake vitals — the module’s home turf. Bands trimmed to a
    # sleeping/resting adult (breath ~6–24, heart ~40–110) so a settled sleeper
    # locks and a restless one doesn’t latch noise; long debounce/clear ride out
    # turning over. The wake/sleep read is the breathing lock plus presence.
    {
        "id": "human_sleep", "icon": "🛌", "only": "wellbeing",
        "title": "Human sleep & wake watch",
        "blurb": "Bedside breathing/heart watch tuned to a sleeping adult: settle "
                 "and breathing locks; the numbers appear once it holds. Human bands "
                 "(breath 6–24, heart 40–110), long debounce so turning over doesn’t "
                 "flip presence.",
        "values": {"present_debounce_ms": 500, "clear_timeout_ms": 6000,
                   "range_near_cm": 100, "range_mid_cm": 250,
                   "vitals_lock_ms": 5000, "vitals_lost_ms": 7000,
                   "breath_min_bpm": 6, "breath_max_bpm": 24,
                   "heart_min_bpm": 40, "heart_max_bpm": 110},
    },
]


def sense_reflexes_block(flavor: str) -> dict:
    """The radar build's reflexes — now RUNTIME dials. Compiled CS_* values
    seed the first boot; after that the seven numbers live in NVS
    (sense_config.cpp), are HA-tunable over cfg/*/set, and the flasher can
    bake a room preset at install time — the exact posture the Vision's
    detect dials established. Defaults parsed from the flavor config,
    bounds from sense_config.h, so no surface can drift from the firmware."""
    cfg = SENSE_CFG[flavor]
    knobs = []
    for kid, macro, nvs_key, bstem, unit, console, only in SENSE_KNOBS:
        if only and only != flavor:
            continue
        knobs.append({
            "id": kid, "macro": macro, "unit": unit,
            "value": read_const(cfg, macro, read),
            "nvs": nvs_key,
            "console": console,
            "bounds": [read_const(SENSE_CONFIG_H, bstem + "_LO", read),
                       read_const(SENSE_CONFIG_H, bstem + "_HI", read)],
        })
    by_id = {k["id"]: k for k in knobs}
    presets = [{
        "id": "ships", "icon": "🐤",
        "title": "As it ships",
        "blurb": "The firmware’s own reflexes — balanced for a first bring-up. "
                 "Pick nothing and this is what you get.",
        "values": {k["id"]: k["value"] for k in knobs},
    }]
    for pr in SENSE_PRESETS:
        # A vitals-tuning preset (only=wellbeing) is skipped on the
        # presence-only build, where the breath/heart knobs don't exist.
        if pr.get("only") and pr["only"] != flavor:
            continue
        values = {kid: v for kid, v in pr["values"].items() if kid in by_id}
        for kid, v in values.items():
            lo, hi = by_id[kid]["bounds"]
            if not (lo <= v <= hi):
                die(f"sense preset {pr['id']}: {kid}={v} outside [{lo},{hi}]")
        # A preset only overrides what it names; unnamed knobs keep defaults.
        presets.append({**{k: pr[k] for k in ("id", "icon", "title", "blurb")},
                        "values": {**presets[0]["values"], **values}})
    return {
        "applies": "runtime",
        "nvs": {"namespace": "securacv",
                "keys": {k["id"]: k["nvs"] for k in knobs}},
        "note": "These are live numbers now: they persist in the chip’s settings "
                "region and Home Assistant can retune every one of them later "
                "(cfg/*/set). Baking a preset here just means the Canary is already "
                "dialed for its room on first boot — nothing is locked in.",
        "lab": "senselab.html",
        "knobs": knobs,
        "presets": presets,
    }


REGISTRY = CANARY_LOCAL / "devices/registry.json"


def displays_block() -> list:
    """The boards that SHOW. Since the mode-system wave they are ALSO
    flashable products (see PRODUCTS — watch/dash/dash-modes ride the
    signed release train); this block remains the emulator-preview layer:
    the flasher names a display when it reads one off the wire, and offers
    the same 1:1 WASM firmware emulator fleet.html boots as the honest
    preview of the glass. Facts from registry.json + the committed
    emulator build's own meta."""
    reg = json.loads(read(REGISTRY))
    # The flashable product a card presents: the flasher.product of the
    # manifest whose Lab card it is (`lab.card`, else the manifest's own
    # slug) — the same join prove_block() makes the other way, so a card
    # whose id is not its product's (the Nightlight) still links its own.
    presents: dict[str, list[str]] = {}
    for slug, m in load_manifests(REPO).items():
        product = (m.get("flasher") or {}).get("product")
        if product:
            presents.setdefault((m.get("lab") or {}).get("card") or slug, []).append(product)
    out = []
    for d in reg["devices"]:
        if d.get("kind") != "display" or not d.get("emulator"):
            continue
        products = presents.get(d["id"], [])
        if len(products) != 1:
            die(f"registry card {d['id']} has a twin, but {len(products)} device manifests present it "
                f"({', '.join(products) or 'none'}) — its flash_product needs exactly one")
        meta_path = CANARY_LOCAL / (d["emulator"]["module"].replace(".js", ".meta.json"))
        meta = json.loads(read(meta_path))
        g = d.get("glass", {})
        out.append({
            "id": d["id"],
            "name": d["name"],
            "tagline": d.get("tagline", ""),
            "board": d.get("board", ""),
            "match": "display",  # app-descriptor project names carry it
            "panel": f'{g.get("panel", "?")} · {g.get("w")}×{g.get("h")}'
                     + (" round" if g.get("round") else ""),
            "glass": {"w": g.get("w"), "h": g.get("h"), "round": bool(g.get("round"))},
            "shows": d.get("shows", []),
            "emulator": {"module": d["emulator"]["module"],
                         "factory": d["emulator"]["factory"],
                         "fw_version": meta.get("fw_version"),
                         "lvgl": meta.get("lvgl")},
            "build_note": "Flashable right here — the display flavors ship in the "
                          "firmware release train now. The emulator is the SAME "
                          "firmware compiled for the browser: try the glass before "
                          "(or after) you flash it.",
            # Cross-link to the flashable product card the manifests name.
            "flash_product": products[0],
        })
    if not out:
        die("no display devices found in registry.json — displays block would lie")
    return out


def settings_help_block(vision: dict, sense_default: dict, sense_wellbeing: dict) -> dict:
    """Every dial and toggle the flasher shows, explained once — what it is,
    when to touch it, what the default means. Short, calm, never scolding;
    numeric defaults are interpolated from the parsed firmware values so the
    help can't drift from the code. flash-core.js helpTopic() looks these up."""
    vd = vision["defaults"]
    sk = {k["id"]: k["value"] for k in sense_default["knobs"]}
    wk = {k["id"]: k["value"] for k in sense_wellbeing["knobs"]}
    return {
        # ── the install itself ──
        "erase_all": {
            "label": "Erase the entire chip first",
            "what": "Wipes every byte of flash — firmware, settings, stored WiFi, the identity "
                    "key and the chain, and the partitions a normal install never writes (the "
                    "second firmware slot, the file system) — then writes fresh. A normal "
                    "install already starts the settings region over, the identity key with it, "
                    "so the board comes up with a new identity either way. More than a factory "
                    "reset: the 10-second BOOT reset keeps the key.",
            "when": "A board that misbehaves in ways an ordinary reinstall doesn’t fix, "
                    "or one you’re handing to someone else.",
            "default": "Off — a normal install writes only the regions its image covers (the "
                       "bootloader, the partition table, a fresh settings region and the "
                       "firmware) and leaves the rest.",
        },
        "skip_backup": {
            "label": "Skip the automatic safety copy",
            "what": "Normally every byte on the board is saved to your downloads before "
                    "anything is written — that file is your undo button.",
            "when": "Only when you already backed this exact board up this session and "
                    "want to save the minute.",
            "default": "Off — the copy happens by itself.",
        },
        "wifi_bake": {
            "label": "WiFi at install time",
            "what": "Typed here, your network is written into the chip’s settings region "
                    "in the same pass as the firmware — the Canary joins it on first boot. "
                    "It never leaves this page except over the USB cable.",
            "when": "Always worth it if you know the network; leave it empty and the "
                    "board raises its own setup WiFi instead.",
            "default": "Empty — the setup network is the fallback either way.",
        },
        "local_file": {
            "label": "Install a local file",
            "what": "Flashes a .bin you built or downloaded yourself. Signatures can’t be "
                    "checked for a personal file, but the write is still verified against "
                    "the chip and the board still can’t be bricked.",
            "when": "Your own builds, air-gapped setups, or restoring someone’s shared image.",
        },
        "restore_backup": {
            "label": "Restore a backup",
            "what": "Rewinds the board to the exact moment a backup file was taken — "
                    "firmware, settings, identity, everything.",
            "when": "After an experiment, a downgrade gone odd, or to clone a known-good state "
                    "back onto the same board.",
        },
        "dev_channel": {
            "label": "Dev channel",
            "what": "?channel=dev in the address bar switches to the rolling prerelease — "
                    "signed with the same key, newer, less soaked.",
            "when": "You’re testing a fix the maintainer just cut. Remove the parameter to "
                    "return to stable.",
            "default": "Stable release.",
        },
        "flash_speed": {
            "label": "Flash speed",
            "what": "How fast bytes move over USB (921600 baud first). The flasher steps "
                    "down by itself when a cable can’t keep up — speed never costs "
                    "correctness, every byte is verified after.",
            "default": "Automatic — no setting to get wrong.",
        },
        # ── Vision: the four live dials ──
        "det_score": {
            "label": "Confidence floor",
            "what": "How sure the camera must be before “someone is here” counts (0–100). "
                    "Higher shrugs off shadows and screen-people; lower catches more at "
                    "the cost of false alarms.",
            "when": "Raise it in rooms with monitors or glare; lower it if real people "
                    "go unnoticed.",
            "default": f"{vd['score']} — the shipped balance.",
        },
        "det_lost": {
            "label": "Lost timeout",
            "what": "How long with no person in frame before presence flips back to "
                    "“clear”. Short feels snappy; long rides through someone sitting still.",
            "when": "Short for doorways and hallways, long for sofas and desks.",
            "default": f"{vd['lost_ms']} ms.",
        },
        "det_dwell": {
            "label": "Dwell threshold",
            "what": "How long someone must stay before it counts as dwelling — the "
                    "difference between passing through and being there.",
            "when": "Short where any stop matters (an entryway), long where lingering "
                    "is the signal (a hallway at night).",
            "default": f"{vd['dwell_ms']} ms.",
        },
        "det_target": {
            "label": "What it looks for",
            "what": "The model class treated as “person”. With the pinned person-detection "
                    "model this stays 0 — it exists so a future model swap can’t strand "
                    "the firmware.",
            "when": "Only with a custom model whose person class sits elsewhere.",
            "default": f"{vd['target']} — person, for the pinned model.",
        },
        "tscore": {
            "label": "Module confidence (TSCORE)",
            "what": "The camera module’s own reporting floor — below it, the module "
                    "doesn’t even mention a box. Lives on the module, set over the "
                    "bench wire, separate from the firmware’s confidence floor.",
            "default": "50 — the model zoo default.",
        },
        "tiou": {
            "label": "Module overlap (TIOU)",
            "what": "How much two candidate boxes may overlap before the module merges "
                    "them into one person instead of reporting two.",
            "default": "45 — the model zoo default.",
        },
        # ── Sense: the radar reflexes (compile-time, shown honestly) ──
        "sense_flavor": {
            "label": "Which Sense build",
            "what": "Canary Sense watches presence only. Sense · Wellbeing adds breathing "
                    "and heart-rate sensing — a genuinely different privacy surface, which "
                    "is why it’s a separate firmware, not a toggle.",
            "when": "Wellbeing only where vitals are wanted (a bedside); presence-only "
                    "everywhere else.",
        },
        "present_debounce_ms": {
            "label": "Presence debounce",
            "what": "How long the radar must keep seeing a target before “someone is "
                    "here” is announced — the guard against blinks and noise.",
            "default": f"{sk['present_debounce_ms']} ms in this build.",
        },
        "clear_timeout_ms": {
            "label": "Clear timeout",
            "what": "How long with no target before the room reads empty again.",
            "default": f"{sk['clear_timeout_ms']} ms in this build.",
        },
        "stall_timeout_ms": {
            "label": "Radar stall alarm",
            "what": "No frames at all from the radar for this long means the sensor link "
                    "itself is in trouble — state becomes “unknown”, never a silent guess.",
            "default": f"{sk['stall_timeout_ms']} ms in this build.",
        },
        "range_near_cm": {
            "label": "Near band",
            "what": "Inside this distance counts as “near”. Only the coarse band ever "
                    "leaves the device — raw centimeters stay on the board.",
            "default": f"{sk['range_near_cm']} cm in this build.",
        },
        "range_mid_cm": {
            "label": "Mid band",
            "what": "Between near and this is “mid”; beyond it, “far”. Three honest "
                    "buckets instead of a tracking dot.",
            "default": f"{sk['range_mid_cm']} cm in this build.",
        },
        "vitals_lock_ms": {
            "label": "Vitals lock",
            "what": "Breathing must hold steady this long before the Wellbeing build "
                    "trusts it — and vitals are suppressed entirely unless exactly one "
                    "person is in view.",
            "default": f"{wk['vitals_lock_ms']} ms in the Wellbeing build.",
        },
        "vitals_lost_ms": {
            "label": "Vitals lost",
            "what": "How long without a plausible breathing signal before the lock is "
                    "dropped rather than guessed at.",
            "default": f"{wk['vitals_lost_ms']} ms in the Wellbeing build.",
        },
        "breath_min_bpm": {
            "label": "Breath min",
            "what": "The slowest breathing the Wellbeing build will believe. Radar "
                    "readings below this band are treated as noise, never as a person — "
                    "the floor of the plausibility band the vitals lock trusts.",
            "default": f"{wk['breath_min_bpm']} bpm in the Wellbeing build.",
        },
        "breath_max_bpm": {
            "label": "Breath max",
            "what": "The fastest breathing the Wellbeing build will believe — the "
                    "ceiling of the plausibility band. Together with breath min it "
                    "decides which radar readings can ever earn the breathing lock.",
            "default": f"{wk['breath_max_bpm']} bpm in the Wellbeing build.",
        },
        "heart_min_bpm": {
            "label": "Heart min",
            "what": "The slowest heart rate the Wellbeing build will believe. If a "
                    "resting heart rate sits below this floor the lock politely refuses — "
                    "lower it on the tuning bench and watch the lock latch.",
            "default": f"{wk['heart_min_bpm']} bpm in the Wellbeing build.",
        },
        "heart_max_bpm": {
            "label": "Heart max",
            "what": "The fastest heart rate the Wellbeing build will believe — the "
                    "ceiling of the heart plausibility band the vitals lock trusts.",
            "default": f"{wk['heart_max_bpm']} bpm in the Wellbeing build.",
        },
        # ── pet & sleep presets (feasibility stated honestly) ──
        "mouse_cage": {
            "label": "Mouse / small-pet cage",
            "what": "A movement watch for a caged small rodent, not a vitals monitor. "
                    "For a fixed cage, the radar confirming a live, moving occupant "
                    "reads as awake/active; sustained stillness reads as settled or "
                    "asleep. It does NOT read a mouse’s heart or breathing — those "
                    "rates (heart 300–800 bpm, breath 80–230/min) sit far above the "
                    "human-tuned band this module reports.",
            "when": "Mount close over or beside a small cage; keep other movement out "
                    "of the ~0.5 m near field.",
        },
        "dog_kennel": {
            "label": "Dog kennel / crate",
            "what": "Resting/sleeping-dog breathing and heart rate. A calm dog’s heart "
                    "(≈50–160 bpm) and breathing (≈8–35/min) overlap the bands this "
                    "module was built for, so a settled dog within ~1.5 m reads like a "
                    "human torso. Wellbeing build only.",
            "when": "A single, resting or sleeping dog, radar aimed at the chest. "
                    "Panting, pacing, or a second animal breaks the lock — same "
                    "physics as a fidgeting person.",
        },
        "human_sleep": {
            "label": "Human sleep & wake",
            "what": "Bedside breathing/heart watch tuned to a sleeping adult — the "
                    "module’s native use case. Breathing locks once the sleeper "
                    "settles; wake/sleep is the breathing lock plus presence. "
                    "Wellbeing build only.",
            "when": "One sleeper, radar within ~1.5 m of the chest. Vitals suppress "
                    "themselves whenever more than one person is in view.",
        },
        # ── the passport & facts (what the flasher reads off the board) ──
        "chip": {
            "label": "Chip",
            "what": "The exact silicon on this board, read from its mask ROM — the one "
                    "fact the chip guard trusts. Only firmware built for this chip is "
                    "ever offered.",
        },
        "mac": {
            "label": "Hardware address",
            "what": "The chip's factory network address. Every Wi-Fi frame this board "
                    "sends carries it, so it names this one board to anything in radio "
                    "range — which is why the flasher hides it until you tap Show, never "
                    "copies it, and never writes it into a saved report or a file name. "
                    "It stays on this computer.",
        },
        "flash_size": {
            "label": "Flash",
            "what": "How much storage the chip carries. The safety copy reads all of it; "
                    "the install only touches the regions the new firmware needs.",
        },
        "updates_seen": {
            "label": "Updates seen",
            "what": "How many firmware updates this board has taken in its life, read "
                    "from the chip's own update ledger (otadata). A brand-new board says "
                    "nothing at all.",
        },
        "boots": {
            "label": "Lifetime boots",
            "what": "How many times this board has ever powered up, from its witness "
                    "counters. A high number is a life well lived, not a problem.",
        },
        "witness_records": {
            "label": "Witness records",
            "what": "How many entries this Canary's tamper-evident hash chain holds — "
                    "its sealed diary. The chain rides through over-the-air updates "
                    "untouched; an install here starts the settings region over, so the "
                    "board starts a new chain under a new key (export the old one first).",
        },
        "tamper_flag": {
            "label": "Tamper flag",
            "what": "The firmware's own 'something opened me' marker. Expected if you've "
                    "had the enclosure apart; worth a look if you haven't.",
        },
        "crash_record": {
            "label": "Crash record",
            "what": "Whether the chip holds a saved crash dump — proof of a past hard "
                    "fault. One dump isn't alarming; repeated ones are worth a Rescue.",
        },
        "self_check": {
            "label": "Self-check score",
            "what": "The running firmware's own 0-100 health verdict, straight from its "
                    "mouth over the cable — sensors, storage, radio, chain, all rolled "
                    "into one honest number.",
        },
        "temperature": {
            "label": "Temperature",
            "what": "The chip's internal die temperature. Warm is normal (they run "
                    "30-60 °C); past ~70 °C give it airflow or shade.",
        },
        # ── the tools ──
        "health_check": {
            "label": "Health check",
            "what": "A deep, read-only tour of the board's story: partition map, both "
                    "firmware slots, update history, crash dumps, witness counters. "
                    "Changes nothing — ever.",
        },
        "serial_monitor": {
            "label": "Serial monitor",
            "what": "The board's live voice over USB: watch it think, and send the "
                    "commands its firmware answers (a display's reads none). Nothing "
                    "typed here can break it.",
        },
        "rescue": {
            "label": "Rescue",
            "what": "The back-to-known-good lever: safety copy (attempted), full wipe, "
                    "newest signed firmware. For a board that's misbehaving in ways a "
                    "plain reinstall doesn't cure.",
        },
        # ── the verdicts & the session ──
        "verdict": {
            "label": "The install verdict",
            "what": "What this install IS for this board: an update (newer), a "
                    "downgrade (older — allowed, never silent), a reinstall (same "
                    "version, byte-for-byte fresh), or a role switch (a different kind "
                    "of Canary).",
        },
        "journey": {
            "label": "The journey bar",
            "what": "Where you are on the path: Connect → Meet it → Choose → Install → "
                    "First flight. Tools and side-quests never move it — only the main "
                    "road does.",
        },
        "roster": {
            "label": "The session roster",
            "what": "Every board hatched in this tab, in order — so a batch never loses "
                    "its place. It shows which firmware and which dials. It also keeps "
                    "each board's hardware address, only to recognize the board if it "
                    "comes back, and never shows it. All of it is kept only until the "
                    "tab closes.",
        },
        "chirps": {
            "label": "Chirps",
            "what": "Tiny synthesized birdsong at the big moments — hello, hatch, first "
                    "sight. Off until you invite it; the choice sticks to this browser.",
            "default": "Off — sound is invited, never sprung.",
        },
        # ── the benches ──
        "radar_bench": {
            "label": "The radar bench",
            "what": "The Sense's live senses off the USB cable: presence, the near/mid/"
                    "far band, the 0/1/2+ count — the same coarse truths it publishes, "
                    "never raw centimeters.",
        },
        "field_bench": {
            "label": "The field bench",
            "what": "The WAP's live verdict on the room: RF events, a device count "
                    "(never an identity), a confidence word, and the CSI stir score — "
                    "how much a moving body bends the radio.",
        },
        # ── displays ──
        "display_emulator": {
            "label": "The 1:1 emulator",
            "what": "The real display firmware — same C++, same LVGL — compiled to run "
                    "in the browser. The pixels you see are the pixels the glass will "
                    "show, framebuffer out, touch in. It boots on the fleet page; the "
                    "flasher itself runs a stricter security policy on purpose.",
            "when": "Before building a Watch Station or Dash: try the face, the touch, "
                    "the night floor, without hardware.",
        },
    }


def read(path: Path) -> str:
    if not path.exists():
        die(f"missing source: {path.relative_to(REPO)}")
    return path.read_text(encoding="utf-8")


FIGURES_LEDGER = REPO / "canary-local/devices/figures.json"
FIGURES_PICKER = REPO / "canary-local/devices/figures.picker.json"


def figure_hardware_for(project: str, env: str) -> str | None:
    """Which board this build compiles against, in the fleet-figure vocabulary.

    Read from the pins header the build actually includes — the same
    load-bearing declaration `gen_figures.mjs` keys its exact lookup on
    (docs/design/FLEET_FIGURES.md §7). A build that names no such header gets
    None and the picker shows its placeholder; the coarse PlatformIO `board`
    is deliberately NOT a fallback, because `seeed_xiao_esp32s3` alone is
    shared by the all-rounder Canary, the WAP, a Vision host and the Watch
    Station, and picking one of those would put the wrong device on the row.
    """
    # Arduino profile builds (canary-display, canary-wap): the sketch compiles
    # a flat pins_<profile>.h next to it.
    if env.startswith("profile:") or env.startswith("arduino:"):
        prof = env.split(":", 1)[1]
        for sketch in sorted((REPO / project).glob("arduino/*/")):
            for cand in (sketch / f"pins_{prof.lower()}.h", sketch / "pins.h"):
                if not cand.exists():
                    continue
                m = re.search(r'#define\s+CANARY_FIGURE_HARDWARE\s+"([^"]+)"', read(cand))
                if m:
                    return m.group(1)
        return None
    # PlatformIO envs: the -I boards/<id>/pins include, inherited via extends.
    blocks: dict[str, str] = {}
    for ini in sorted((REPO / "firmware/envs/platformio").glob("*.ini")) + [
        REPO / project / "platformio.ini"
    ]:
        if not ini.exists():
            continue
        for name, body in re.findall(r"^\[env:([^\]]+)\]\n(.*?)(?=^\[|\Z)", read(ini), re.S | re.M):
            blocks[name] = body
    seen: set[str] = set()
    cur = env
    while cur and cur in blocks and cur not in seen:
        seen.add(cur)
        m = re.search(r"boards/([a-z0-9._-]+)/pins", blocks[cur])
        if m:
            return m.group(1)
        ext = re.search(r"^extends\s*=\s*env:(\S+)", blocks[cur], re.M)
        cur = ext.group(1) if ext else None
    return None


BOARDS_REGISTRY = REPO / "firmware/boards/boards.json"

# What each registry tier means to someone about to press Install. The
# registry (firmware/HARDWARE.md) defines the tiers; this is the same fact
# said to a person instead of to CI. `first` marks the tier where the user
# would be the first human to boot this image — the flasher leads with that.
# NOTE ON THE WORD "VERIFIED": the registry's tier KEYS stay `verified` /
# `community` (firmware/HARDWARE.md defines them, and boards.json is machine
# state). The user-facing LABELS below deliberately do not use that word.
# AGENTS.md rule 4 reserves "verified" for an Ed25519 signature checked
# against a pinned key — and this copy sits inches from the flasher's real
# signature check, which is exactly where conflating "a human booted it" with
# "the bytes are cryptographically authentic" would do damage. Bench work is
# called bench work.
TIER_COPY = {
    "verified": {
        "label": "Bench-tested by a maintainer",
        "line": "A maintainer has run this board on the bench and signed off "
                "on how it behaves.",
        "first": False,
    },
    "community": {
        "label": "Bench-tested by the community",
        "line": "Someone outside the project ran this on real hardware and "
                "filed the test report linked from the board's page.",
        "first": False,
    },
    "compile-tested": {
        "label": "Compile-tested — never booted",
        "line": "CI builds this image for your board on every change, but "
                "nobody has run it on real hardware yet. It may not work, and "
                "if it does you'd be the first to know it. Nothing here can "
                "brick the board — the ROM bootloader is unerasable — so the "
                "worst case is that it doesn't come up and you re-flash "
                "something else.",
        "first": True,
    },
}


def board_tier(p: dict, manifest: dict) -> dict | None:
    """This build's support tier, read from firmware/boards/boards.json.

    Keyed on the board the env actually compiles against (the same pins-header
    derivation the figures use), so a tier can never drift from the pin map it
    describes: promoting a board in the registry moves the flasher card on the
    next generator run, and nothing else has to be remembered.

    The row is the device manifest's `board.board_id` — the same id the
    linter proves each of the device's envs compiles (or, for the `canary`
    tree, whose pins ride in build flags, the registry row it declares). One
    exception, stated per row: a product that installs onto a `board.variants`
    sibling (the modes build on the 4.3B) declares that sibling as `board_id`,
    and anything else declared there is refused — the manifest's own board_id
    as a duplicate, an unlisted board as a contradiction.

    The registry row's silicon must also agree with the manifest's `mcu`, the
    fact the chip guard is about to trust: the linter checks this too, but
    the generator is the last thing between that fact and a person with a
    board in hand, so it does not assume the linter ran.
    """
    board = manifest["board"]
    bid = board["board_id"]
    declared = p.get("board_id")
    if declared:
        if declared == bid:
            die(f"{p['id']}: board_id '{declared}' is already the manifest's board_id "
                f"(devices/{manifest['slug']}) — drop it from PRODUCTS")
        if declared not in board.get("variants", []):
            die(f"{p['id']}: board_id '{declared}' is neither devices/{manifest['slug']}'s "
                f"board_id ({bid}) nor one of its variants — a product cannot install "
                f"onto hardware its device does not list")
        bid = declared
    for b in json.loads(read(BOARDS_REGISTRY)):
        if b.get("id") != bid:
            continue
        if b.get("mcu") != board["mcu"]:
            die(f"{p['id']}: boards.json {bid} is a {b.get('mcu')} but devices/{manifest['slug']} "
                f"says board.mcu {board['mcu']} — the chip guard would trust the wrong silicon")
        copy = TIER_COPY.get(b.get("tier"))
        if not copy:
            die(f"board '{bid}' has tier '{b.get('tier')}' with no TIER_COPY entry")
        out = {"tier": b["tier"], "board_id": bid, **copy}
        if b.get("tier_evidence"):
            out["evidence"] = b["tier_evidence"]
        return out
    die(f"{p['id']}: board '{bid}' is not in firmware/boards/boards.json — "
        f"register it (firmware/PORTING.md) or fix devices/{manifest['slug']}")


def figure_block(p: dict, project: str, manifest: dict) -> dict | None:
    """The picker figure for one flash target, or None for the placeholder.

    Two ways a product can name a figure, in this order:
      1. the pins header its build compiles (derived — preferred, and the only
         one that cannot drift from the firmware)
      2. an explicit `figure` key in the PRODUCTS row (declared — for builds
         that compile no boards/ pins header, like the WAP's Arduino sketch)
    Either way the id is checked against the generated ledger, so a figure
    that has been renamed or removed fails the build here rather than showing
    a blank slot to somebody holding a board — and against the device
    manifest, so the picker can never draw a device as something its own
    manifest says it is not. A pins header the manifest does not list (as
    board_id or a variant) is the same contradiction, caught the same way.
    """
    ledger = json.loads(read(FIGURES_LEDGER))
    picker = json.loads(read(FIGURES_PICKER))["figures"]
    by_hw = {m["hardware"]: m for m in ledger["hardware"]["mapped"]}
    board = manifest["board"]
    allowed = {board["board_id"], *board.get("variants", [])}

    hw = figure_hardware_for(project, p["env"])
    if hw and hw not in allowed:
        die(f"{p['id']}: the build compiles boards/{hw}/pins, but devices/{manifest['slug']} "
            f"lists board_id {board['board_id']}"
            + (f" and variants {', '.join(board['variants'])}" if board.get("variants") else "")
            + " — fix the manifest or the product's env")
    if hw and hw in by_hw:
        row = by_hw[hw]
        fid, via = row["figure"], "the pins header this build compiles"
        shared = bool(row.get("shared"))
    elif p.get("figure"):
        fid, via, shared = p["figure"], "declared in the product table", False
        hw = hw or None
    else:
        return None

    if manifest.get("figure") != fid:
        die(f"{p['id']}: figure '{fid}' ({via}), but devices/{manifest['slug']} says "
            f"figure {manifest.get('figure') or 'none'} — the manifest is the join; fix "
            f"whichever is wrong")
    if fid not in picker:
        die(f"{p['id']}: figure '{fid}' is not in figures.picker.json — "
            f"run canary-local/tools/figures/gen_figures.mjs first")
    meta = next((f for f in ledger["figures"] if f["id"] == fid), None)
    return {
        "id": fid,
        "title": meta["title"] if meta else fid,
        "hardware": hw,
        "via": via,
        # One board, more than one product: the drawing is right for all of
        # them, the title names one. The picker says so rather than implying
        # this row is the only thing that board becomes.
        "shared": shared,
        "svg": picker[fid],
    }


def pio_sections(project: str) -> dict[str, str]:
    """Every `[section]` body across the project's platformio.ini and the
    inis it pulls in through extra_configs, name → body, so callers can
    follow PlatformIO `extends =` inheritance (e.g. a -wellbeing env that
    inherits its board from -default) and `${section.key}` interpolation."""
    proj_dir = REPO / project
    inis = [proj_dir / "platformio.ini"]
    base_ini = read(inis[0])
    # extra_configs / extends is a PlatformIO multiline list: the `key =` line
    # is followed by indented continuation lines, one path each. Gather both
    # the inline value and every indented line that follows.
    lines = base_ini.splitlines()
    for i, line in enumerate(lines):
        m = re.match(r"^\s*(?:extra_configs|extends)\s*=\s*(.*)$", line)
        if not m:
            continue
        vals = [m.group(1).strip()]
        for cont in lines[i + 1:]:
            if cont.strip() and (cont[0] in " \t"):
                vals.append(cont.strip())
            elif not cont.strip():
                continue
            else:
                break
        for frag in vals:
            frag = frag.strip()
            if frag.endswith(".ini"):
                inis.append((proj_dir / frag).resolve())

    sections: dict[str, str] = {}
    for ini in inis:
        if not ini.exists():
            continue
        text = ini.read_text(encoding="utf-8")
        for chunk in re.split(r"^\[", text, flags=re.M)[1:]:
            name, _, body = chunk.partition("]")
            sections.setdefault(name.strip(), body)
    return sections


def pio_value(body: str, key: str) -> str | None:
    """One PlatformIO key's whole value out of a section body: the `key =`
    line plus its continuation lines (configparser keeps a multi-line value
    going across blank and comment lines; a line at column 0 that is not a
    comment ends it), with `;` / `#` comment lines dropped. None when the
    section does not set the key at all — distinct from an empty value,
    because an unset key is what makes `extends` inheritance apply."""
    lines = body.splitlines()
    for i, line in enumerate(lines):
        m = re.match(rf"^\s*{re.escape(key)}\s*=\s*(.*)$", line)
        if not m:
            continue
        vals = [m.group(1).strip()]
        for cont in lines[i + 1:]:
            stripped = cont.strip()
            if not stripped or stripped.startswith((";", "#")):
                continue
            if cont[0] in " \t":
                vals.append(stripped)
            else:
                break
        return "\n".join(v for v in vals if v and not v.startswith((";", "#")))
    return None


def pio_build_flags(sections: dict[str, str], name: str, seen: set[str] | None = None) -> str:
    """The build flags a section resolves to: its own `build_flags` with
    every `${other.build_flags}` interpolation expanded, or — when it sets
    none — the flags of the section it `extends`. Cycle-safe."""
    seen = set() if seen is None else seen
    if name in seen or name not in sections:
        return ""
    seen.add(name)
    body = sections[name]
    flags = pio_value(body, "build_flags")
    if flags is None:
        m = re.search(r"^\s*extends\s*=\s*(\S+)", body, re.M)
        return pio_build_flags(sections, m.group(1).strip(), seen) if m else ""
    parts = [flags]
    for ref in re.findall(r"\$\{([A-Za-z0-9_.:-]+)\.build_flags\}", flags):
        parts.append(pio_build_flags(sections, ref, seen))
    return "\n".join(parts)


def pio_items(body: str) -> list[tuple[str, str]]:
    """Every `key = value` of a section body — the value with its indented
    continuation lines joined, comment lines dropped — i.e. the section's
    whole non-comment text, keyed. A reader that must refuse what it does
    not parse walks THIS, not only the one key it evaluates. A non-indented
    line that is not a `key =` line is kept under an empty key."""
    items: list[list[str]] = []
    for line in body.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith((";", "#")):
            continue
        m = re.match(r"^([A-Za-z0-9_.:-]+)\s*=\s*(.*)$", line) if line[0] not in " \t" else None
        if m:
            items.append([m.group(1), m.group(2).strip()])
        elif items and line[0] in " \t":
            items[-1][1] = (items[-1][1] + "\n" + stripped).strip()
        else:
            items.append(["", stripped])
    return [(k, v) for k, v in items]


def pio_section_chain(sections: dict[str, str], name: str) -> set[str]:
    """Every section `name` resolves through: itself, what it `extends`
    (recursively) and every `${other.key}` it interpolates — the input set
    of any answer about `name`. Cycle-safe; a name no ini defines stays in
    the set with an empty body."""
    chain: set[str] = set()
    todo = [name]
    while todo:
        cur = todo.pop()
        if cur in chain:
            continue
        chain.add(cur)
        body = sections.get(cur, "")
        todo.extend(s for s in re.split(r"[,\s]+", pio_value(body, "extends") or "") if s)
        todo.extend(re.findall(r"\$\{([A-Za-z0-9_.:-]+)\.[A-Za-z0-9_]+\}", body))
    return chain


def env_defines(project: str, env: str, macro: str) -> bool:
    """Whether a build env DEFINES `macro`: one bare, unquoted `-DMACRO` or
    `-DMACRO=<digits>` token in its resolved build_flags. The answer is
    defined-ness — the question `#if defined(MACRO)` asks — so `=0` defines
    it like `=1` does. Arduino profile / FQBN envs carry no build_flags of
    their own (their sketch.yaml sets none), so they define nothing here.

    REFUSES instead of answering when the macro is named, in any non-comment
    line of any section this env resolves through (or of the base [env],
    which PlatformIO applies to every env), in a spelling or under a key
    this reader does not evaluate: quoted (`'-DMACRO=1'`, as the same env
    already spells its string defines), split (`-D MACRO`), a non-numeric
    value, `build_unflags`, `build_src_flags`, a bare line. A strict match
    that silently misses one of those is a plain-only build the catalog
    calls TLS-capable with every gate green — the exact board the flag
    exists for — and a generator that cannot spell a value must refuse, not
    pass (CLAUDE.md).
    """
    return bool(env_define_tokens(
        project, env, macro, f"{project} env {env}'s broker_tls",
        "the miss would be a plain-only build the catalog calls TLS-capable"))


def env_define_tokens(project: str, env: str, macro: str, what: str, miss: str) -> list[str]:
    """Every `-DMACRO` / `-DMACRO=<digits>` token in a build env's resolved
    build_flags, after the refusal env_defines() states: the macro named
    anywhere in the env's sections (or the base [env]) in a spelling or under
    a key this reader does not evaluate stops the run, naming `what` cannot be
    derived and `miss`, what guessing would put in the catalog. env_defines()
    answers defined-ness from it, env_define_value() the value."""
    if env.startswith(("profile:", "arduino:")):
        return []
    sections = pio_sections(project)
    own = f"env:{env}"
    name = re.escape(macro)
    # [0-9], not \d: Python's \d also takes other scripts' digits, which
    # neither the compiler nor desktop_parity.test.js's JavaScript mirror does.
    strict = re.compile(rf"(?:^|\s)(-D{name}(?:=[0-9]+)?)(?=\s|$)")
    # Any token that ENDS in the macro name: `-DMACRO`, `'-DMACRO=1'`,
    # `-D MACRO`, a bare mention (no leading \b — the D of -D sits flush
    # against the name, so a word boundary there would miss every spelling
    # this exists to catch, the accepted one included). MACRO_GUARD is not it.
    named = re.compile(rf"{name}(?![A-Za-z0-9_])")
    for sec in sorted(pio_section_chain(sections, own) | pio_section_chain(sections, "env")):
        for key, value in pio_items(sections.get(sec, "")):
            if not named.search(value):
                continue
            leftover = strict.sub(" ", value) if key == "build_flags" else value
            if named.search(leftover):
                raise SystemExit(
                    f"gen_flash.py: [{sec}] {key or '(bare line)'} names {macro} in a spelling or under a key "
                    f"this derivation does not parse, so {what} cannot be derived. "
                    f"Accepted: one unquoted -D{macro} or -D{macro}=<digits> token in build_flags. Refused "
                    f"rather than guessed: {miss}.")
    flags = pio_build_flags(sections, own) or pio_build_flags(sections, "env")  # base [env]: the canary pattern
    return [m.group(1) for m in strict.finditer(flags)]


def env_define_value(project: str, env: str, macro: str, what: str, miss: str) -> int | None:
    """The value a build env's -D gives `macro`, or None when it gives none:
    `-DMACRO` is 1, as the compiler reads it, and `-DMACRO=<digits>` is the
    digits, a plain decimal (a leading zero is octal in C, so `010` is
    refused rather than read as 10). Refuses every spelling env_defines()
    refuses, and an env that defines the macro twice with different values
    (which one wins is the order of a command line this reader does not
    rebuild)."""
    values = set()
    for token in env_define_tokens(project, env, macro, what, miss):
        _, eq, digits = token.partition("=")
        if eq and len(digits) > 1 and digits.startswith("0"):
            die(f"{what}: {project} env {env} spells -D{macro}={digits}, a leading-zero (octal) value; "
                f"refusing to read a number out of it")
        values.add(int(digits) if eq else 1)
    if len(values) > 1:
        die(f"{what}: {project} env {env} defines {macro} as {sorted(values)}; which one the compiler takes "
            f"is the order of its command line, so refusing to pick one")
    return values.pop() if values else None


def board_for_env(project: str, env: str) -> str:
    """Re-derive a build env's PlatformIO board from the firmware tree.

    Fails loud if the env or its board can't be found, or if it disagrees
    with the product table — that disagreement is exactly the drift the CI
    gate exists to catch.
    """
    # Profile builds (canary-display): the FQBN — and therefore the board —
    # lives in the sketch's committed sketch.yaml, the same file the release
    # workflow compiles with (arduino-cli --profile). Read it from there so
    # the chip guard can't drift from what actually gets built.
    if env.startswith("profile:"):
        prof = env.split(":", 1)[1]
        candidates = list((REPO / project).glob("arduino/*/sketch.yaml"))
        if not candidates:
            die(f"{project}: profile env '{env}' but no arduino/*/sketch.yaml")
        text = read(candidates[0])
        m = re.search(rf"^  {re.escape(prof)}:\n(?:(?!^  \S).*\n)*?\s*fqbn:\s*esp32:esp32:([A-Za-z0-9_]+)",
                      text, re.M)
        if not m:
            die(f"{project}: profile '{prof}' (or its fqbn) not found in {candidates[0].name}")
        fqbn_board = m.group(1)
        fqbn_to_pio = {"XIAO_ESP32S3": "seeed_xiao_esp32s3",
                       "esp32s3": "waveshare_esp32s3_lcd43",
                       "waveshare_esp32_s3_touch_lcd_43b": "waveshare_esp32s3_lcd43"}
        if fqbn_board not in fqbn_to_pio:
            die(f"unknown profile FQBN board '{fqbn_board}' — extend fqbn_to_pio")
        return fqbn_to_pio[fqbn_board]

    # Arduino-cli variants name their board via FQBN in the release workflow.
    if env.startswith("arduino:"):
        fqbn_board = env.split(":", 1)[1]
        wf = read(REPO / ".github/workflows/firmware-release.yml")
        if f":{fqbn_board}:" not in wf and f":{fqbn_board}\n" not in wf:
            die(f"{project}: FQBN board '{fqbn_board}' not found in firmware-release.yml")
        # Map the FQBN board to a PlatformIO board id for the chip lookup.
        fqbn_to_pio = {"XIAO_ESP32S3": "seeed_xiao_esp32s3",
                       "esp32s3": "waveshare_esp32s3_lcd43",
                       "waveshare_esp32_s3_touch_lcd_43b": "waveshare_esp32s3_lcd43"}
        if fqbn_board not in fqbn_to_pio:
            die(f"unknown FQBN board '{fqbn_board}' — extend fqbn_to_pio")
        return fqbn_to_pio[fqbn_board]

    # PlatformIO envs: scan the project's platformio.ini plus any files it
    # pulls in through extra_configs for the [env:<env>] board, or fall back
    # to the base [env] board (the canary project sets board once there).
    sections = pio_sections(project)

    def board_of(body: str) -> str | None:
        mm = re.search(r"^\s*board\s*=\s*(\S+)", body, re.M)
        return mm.group(1) if mm else None

    def resolve(name: str, seen: set[str]) -> str | None:
        if name in seen or name not in sections:
            return None
        seen.add(name)
        body = sections[name]
        b = board_of(body)
        if b:
            return b
        m2 = re.search(r"^\s*extends\s*=\s*(\S+)", body, re.M)
        if m2:
            return resolve(m2.group(1).strip(), seen)
        return None

    found = resolve(f"env:{env}", set())
    if not found:
        found = board_of(sections.get("env", ""))  # base [env] (canary pattern)
    if not found:
        die(f"{project}: could not find a board for env '{env}'")
    return found


def supports_serial_receipt(project: str) -> bool:
    """Derive the native flasher's post-write receipt gate from firmware.

    A product supports the live receipt only when its own compiled sources wire
    the shared self-manifest builder to the public ``j`` serial command.  This
    deliberately is not another product capability table: adding or removing
    the command in firmware changes flash.json on the next generator run, and
    the existing catalog drift check makes that change visible in CI.
    """
    source = project_source_text(project)
    has_builder = 'attest/self_manifest.h' in source and "emit_self_manifest" in source
    has_command = bool(re.search(
        r"case\s+'j'|\{\s*'j'\s*,\s*\"self_manifest\"",
        source,
    ))
    return has_builder and has_command



# ── the post-flash monitor's command vocabulary (sweep A86) ─────────────────
# Every bench that watches a board after a flash offers its commands as
# one-tap chips beside a "type a command" box: the browser flasher's serial
# monitor (flash.js), the Flasher's (desktop/src/app.js) and the Lab app's
# receipt card (flash-native.js). They all read the product's `monitor`
# record from this catalog, so each product shows the vocabulary ITS firmware
# answers — not one firmware's menu labeled for all of them (the WAP sketch
# has no `j`, the flagship answers `t`/`w`/`m` as tests, tamper log and MQTT,
# Vision answers only `j` and `h`, Sense's tuning console reads words and the
# display firmware reads nothing).
#
# The table chooses WHICH commands get a chip and the short label each shows;
# it cannot invent one. monitor_block() refuses a chip whose command the
# firmware's own handler does not answer, and a label whose words are not the
# firmware's own help-menu words for that command. A key the handler answers
# only under one `#if FEATURE_X` may be compiled out of the very build being
# watched, so its chip names the gate, (key, label, "FEATURE_X"), and is
# offered only on a product whose env resolves FEATURE_X to 1 (sweep A93,
# feature_value); a key under any other conditional (nested, compound,
# defined(), #ifdef, an #else or #elif branch) is refused by name.
# Chips change nothing the board keeps, by choice: the reboot (`x`), the
# USB-drive mode cycle (`u`), the knob writes (`set`, `reset`) stay in the
# typed box. Sense's `stream on` / `stream off` are the one pair that change
# anything — the console session's radar line, which a reboot forgets.
# desktop_parity.test.js re-derives the same facts from the firmware with a
# second implementation of this reading (the same method, written again) and
# holds every product's chips to them.
MONITOR_PLACEHOLDERS = {
    "keys": "type a command — the firmware answers single keys; h shows its menu",
    "words": "type a command — the tuning console reads words; help lists them",
    "none": "this firmware reads no serial commands — its console only prints",
    # No product known (a board whose firmware was not identified, a local
    # file, a backup): no chips at all rather than another firmware's.
    "unknown": "type a command — this board’s firmware wasn’t identified, so no command chips are shown",
}

MONITOR_VOCAB: dict[str, dict[str, Any]] = {
    "firmware/canary": {
        "kind": "keys",
        "handler": "firmware/canary/src/main.cpp",
        # Where a gated chip's macro gets its default when the env sets none
        # (feature_value): the `#ifndef FEATURE_X` / `#define FEATURE_X 1`
        # pairs main.cpp includes first.
        "config": "firmware/canary/include/canary_config.h",
        "cmds": [("h", "help"), ("j", "self-manifest"), ("i", "identity"), ("s", "status"),
                 ("t", "all tests"), ("e", "last boot"), ("f", "provenance"), ("w", "tamper log"),
                 # Status readouts the handler answers only under their
                 # feature's #if (sweep A93): offered where the product's
                 # env compiles them in, absent where it does not.
                 ("b", "battery", "FEATURE_POWER_MONITOR"), ("p", "power policy", "FEATURE_POWER_POLICY"),
                 ("d", "diagnostics", "FEATURE_DIAGNOSTICS"), ("r", "data management", "FEATURE_DATA_MGMT"),
                 ("m", "MQTT", "FEATURE_HA_MQTT")],
    },
    "firmware/projects/canary-wap": {
        "kind": "keys",
        "handler": "firmware/projects/canary-wap/arduino/canary_wap/canary_wap.ino",
        "cmds": [("h", "help"), ("i", "identity"), ("s", "status"), ("t", "time"),
                 ("w", "Wi-Fi AP"), ("m", "system"), ("b", "battery"), ("g", "GPS")],
    },
    "firmware/projects/canary-vision": {
        "kind": "keys",
        "handler": "firmware/projects/canary-vision/src/main.cpp",
        "cmds": [("j", "install receipt"), ("h", "help")],
    },
    "firmware/projects/canary-sense": {
        "kind": "words",
        "handler": "firmware/common/console/tuning_console.h",
        "cmds": [("help", "help"), ("cfg", "all knobs"),
                 ("stream on", "radar line on"), ("stream off", "radar line off")],
    },
    "firmware/projects/canary-display": {"kind": "none", "cmds": []},
}


_C_NOISE = re.compile(
    r'(?<![A-Za-z0-9_])R"(?P<delim>[^()\\\s]{0,16})\((?:.|\n)*?\)(?P=delim)"'  # raw string literal
    r"|//[^\n]*"                                                # line comment
    r"|/\*(?:.|\n)*?\*/"                                         # block comment
    r'|"(?:\\.|[^"\\\n])*"'                                     # string literal
    r"|'(?:\\.|[^'\\\n])*'"                                     # char literal
)


@functools.lru_cache(maxsize=64)
def _c_strip(text: str) -> str:
    """`text` with every comment, string and char literal (raw strings too)
    blanked to spaces, newlines kept, so braces, `#if` lines and calls are
    read only where the compiler would read them. Cached by content: the
    monitor reader strips the same handler for every product env."""
    return _C_NOISE.sub(lambda m: re.sub(r"[^\n]", " ", m.group(0)), text)


def c_function_body(text: str, name: str, where: str) -> tuple[str, int]:
    """The body of C/C++ function `name` (between its braces) and its offset.
    Refuses a function it cannot find exactly once as a definition."""
    stripped = _c_strip(text)
    defs = [m for m in re.finditer(rf"\b{re.escape(name)}\s*\([^;{{)]*\)\s*(?:const\s*)?\{{", stripped)]
    if len(defs) != 1:
        die(f"{where}: expected one definition of {name}(), found {len(defs)}")
    start = defs[0].end()
    depth = 1
    i = start
    while i < len(stripped) and depth:
        if stripped[i] == "{":
            depth += 1
        elif stripped[i] == "}":
            depth -= 1
        i += 1
    if depth:
        die(f"{where}: {name}() has no closing brace")
    return text[start:i - 1], start


# A preprocessor conditional line, read on comment- and literal-blanked text:
# an opener (#if, #ifdef, #ifndef), a branch (#else, #elif and its C23
# spellings) or the close.
_PP_OPEN = re.compile(r"\s*#\s*if")
_PP_BRANCH = re.compile(r"\s*#\s*(?:else|elif)")
_PP_CLOSE = re.compile(r"\s*#\s*endif\b")
# The one gate a chip may sit behind: `#if NAME`, one macro name and nothing
# else on the line (a comment after it is blanked before this reads it).
_PP_GATE = re.compile(r"\s*#\s*if[ \t]+([A-Za-z_][A-Za-z0-9_]*)[ \t]*")
# A backslash that ends a physical line (blanks after it allowed, as GCC
# allows them): it splices the next line onto this one.
_PP_SPLICE = re.compile(r"\\[ \t]*\r?$")


@functools.lru_cache(maxsize=64)
def pp_logical_lines(text: str) -> tuple[tuple[tuple[int, ...], tuple[int, ...], str], ...]:
    """The logical lines of `text`, joined the way the compiler joins physical
    lines before it reads a directive (sweep A93, review): each as (the
    physical line indexes it spans, the indexes among them that carry code,
    and its text: those code lines, comments and literals blanked, joined by
    a space).

    A line that ends in a backslash splices the next one onto it; when that
    backslash sits in a `//` comment, the comment runs on over the next line,
    which then carries no code. A block comment or a raw string that spans a
    newline joins the lines it spans too (a comment is one space to the
    compiler), so `#if FEATURE_X /* note` over ` */ && 0` is the one
    directive `#if FEATURE_X && 0`, and an `#endif /* ... */` that closes on
    the next line swallows whatever code follows the comment there. Every
    physical line is in exactly one logical line."""
    raws = text.split("\n")
    lines = _c_strip(text).split("\n")
    spans: set[int] = set()   # lines whose newline sits inside a block comment or a raw string
    pos = line = 0
    for m in _C_NOISE.finditer(text):
        n = m.group(0).count("\n")
        if n:
            line += text.count("\n", pos, m.start())
            pos = m.start()
            spans.update(range(line, line + n))
    out: list[tuple[tuple[int, ...], tuple[int, ...], str]] = []
    i = 0
    while i < len(lines):
        idx, code, parts = [i], [i], [lines[i]]
        in_comment = False
        j = i
        while j + 1 < len(lines):
            if in_comment:
                if not _PP_SPLICE.search(raws[j]):
                    break
            elif j in spans:
                pass
            elif _PP_SPLICE.search(raws[j]):
                if _PP_SPLICE.search(lines[j]):
                    parts[-1] = _PP_SPLICE.sub("", parts[-1])
                else:
                    in_comment = True   # the backslash is the // comment's: it runs on
            else:
                break
            j += 1
            idx.append(j)
            if not in_comment:
                code.append(j)
                parts.append(lines[j])
        out.append((tuple(idx), tuple(code), " ".join(parts)))
        i = j + 1
    return tuple(out)


def pp_directives(text: str) -> list[tuple[int, str]]:
    """(first physical line index, text) of every preprocessor directive in
    `text`, read on its logical line (pp_logical_lines) with its blanks
    collapsed: `#if FEATURE_X /* a` over ` */ && 0` is `#if FEATURE_X && 0`."""
    return [(idx[0], " ".join(t.split())) for idx, _, t in pp_logical_lines(text) if re.match(r"\s*#", t)]


def gated_lines(body: str) -> list[tuple[str, str, tuple[tuple[str, str | None], ...]]]:
    """(stripped line, raw line, frames) for every physical line of `body`
    that carries code and is not part of a conditional directive. `frames` are
    the preprocessor conditionals opened inside `body` that enclose the line,
    outermost first, each as (opener, branch): the opener as the compiler
    reads it (its logical line, pp_logical_lines: comments blanked, a splice
    or a comment spanning a newline joined, blanks collapsed) and the `#else`
    / `#elif ...` the line sits after, or None in the opener's own branch. The
    lines a directive's logical line swallows (a splice, a block comment
    closed on the next line) and the lines a `//` comment runs on over are not
    code, so they are not returned. A close or a branch with nothing open (the
    body ends a conditional it did not open) marks every later line as under
    an unbalanced conditional, which no reader here takes as an answer."""
    out: list[tuple[str, str, tuple[tuple[str, str | None], ...]]] = []
    stack: list[tuple[str, str | None]] = []
    broken = False
    raws = body.split("\n")
    lines = _c_strip(body).split("\n")
    for idx, code, text in pp_logical_lines(body):
        directive = " ".join(text.split())
        if _PP_OPEN.match(directive):
            stack.append((directive, None))
            continue
        if _PP_BRANCH.match(directive):
            if stack:
                stack[-1] = (stack[-1][0], directive)
            else:
                broken = True
            continue
        if _PP_CLOSE.match(directive):
            if stack:
                stack.pop()
            else:
                broken = True
            continue
        frames = tuple(stack)
        if broken:
            frames = (("an unbalanced #else/#endif", None),) + frames
        out.extend((lines[n], raws[n], frames) for n in code)
    return out


def unconditional_lines(body: str) -> list[tuple[str, str]]:
    """(stripped line, raw line) pairs of `body` that sit under no preprocessor
    conditional opened inside it. A command answered only under `#if FEATURE_X`
    may be compiled out of the very build on the bench, so it is not one this
    catalog may offer as a chip unless MONITOR_VOCAB names the gate and the
    product's env resolves it (answered_keys, feature_value)."""
    return [(line, raw) for line, raw, frames in gated_lines(body) if not frames]


def gate_of(frames: tuple[tuple[str, str | None], ...]) -> tuple[str | None, str | None]:
    """(macro, None) when `frames` is exactly one `#if MACRO` and the line is
    in its own branch; (None, why) otherwise, `why` naming the gate as written
    and what this reader does not evaluate in it. The compiler would answer
    every one of the refused shapes; a reader that cannot answer it exactly
    refuses it by name rather than guess (CLAUDE.md)."""
    if len(frames) > 1:
        return None, "nested under " + " and ".join(f"`{o}`" for o, _ in frames)
    (opener, branch), = frames
    if branch is not None:
        return None, f"in the `{branch}` branch of `{opener}`"
    m = _PP_GATE.fullmatch(opener)
    if m:
        return m.group(1), None
    if re.match(r"#\s*if(?:n?def)\b", opener):
        hint = "it asks whether a macro is defined, not its value"
    elif re.search(r"&&|\|\||\bdefined\b", opener):
        hint = "a compound or defined() condition"
    else:
        hint = "not one macro name"
    return None, f"under `{opener}` ({hint})"


def label_words(text: str) -> set[str]:
    """Lowercase words with hyphens joined ("Wi-Fi" and "WiFi" are one word)."""
    return {w for w in re.split(r"[^a-z0-9]+", text.lower().replace("-", "")) if w}


def string_literals(text: str) -> list[str]:
    return [m.group(1) for m in re.finditer(r'"((?:[^"\\\n]|\\.)*)"', text)]


def answered_keys(handler: Path, where: str) -> tuple[set[str], dict[str, set[str]], dict[str, str], dict[str, str]]:
    """What handle_serial_commands() answers, each key read off a `case 'x':`
    label or Vision's `command == 'x'`: (keys, words, gated, refused).

    keys: the keys answered with no preprocessor condition around them.
    words: each key's help-menu words (its line in the handler's own help
        text or the print_help() beside it).
    gated: each key answered only under exactly one enclosing `#if MACRO`, in
        that #if's own branch, with MACRO: a chip may offer it where the
        product's env resolves MACRO to 1 (feature_value).
    refused: each other conditional key, with why: nested conditionals, a
        compound or defined() condition, #ifdef / #ifndef, the #else or #elif
        branch, or more than one gate. MONITOR_VOCAB naming one of these is
        refused with that reason."""
    text = handler.read_text(encoding="utf-8")
    body, start = c_function_body(text, "handle_serial_commands", where)
    depth_before = 0
    for _, d in pp_directives(text[:start]):
        if _PP_OPEN.match(d):
            depth_before += 1
        elif _PP_CLOSE.match(d):
            depth_before -= 1
    if depth_before:
        die(f"{where}: handle_serial_commands() is defined inside a preprocessor conditional")
    keys: set[str] = set()
    gates: dict[str, set[str]] = {}
    why: dict[str, list[str]] = {}
    for line, raw, frames in gated_lines(body):
        # The char literal is blanked in `line`, so it is read from `raw` —
        # but only where `line` shows the same code (not inside a comment).
        for m in re.finditer(r"\bcase\s+'(.)'\s*:|\b\w+\s*==\s*'(.)'", raw):
            if line[m.start()] == " ":
                continue
            key = m.group(1) or m.group(2)
            if not frames:
                keys.add(key)
                continue
            gate, reason = gate_of(frames)
            if gate:
                gates.setdefault(key, set()).add(gate)
            elif reason:
                why.setdefault(key, []).append(reason)
    gated: dict[str, str] = {}
    refused: dict[str, str] = {}
    for key in (set(gates) | set(why)) - keys:
        if key in why:
            refused[key] = "; ".join(why[key])
        elif len(gates[key]) > 1:
            refused[key] = "answered under more than one gate (" + ", ".join(f"`#if {g}`" for g in sorted(gates[key])) + ")"
        else:
            gated[key] = next(iter(gates[key]))
    help_text = body
    if re.search(r"\bprint_help\s*\(", body):
        help_text += c_function_body(text, "print_help", where)[0]
    words: dict[str, set[str]] = {}
    for lit in string_literals(help_text):
        m = re.match(r"^[\s│]*(\S)(?:\s*/\s*\S)?\s+[-:]\s+(.+?)[\s│]*$", lit)
        if m:
            words.setdefault(m.group(1), set()).update(label_words(m.group(2)))
    return keys, words, gated, refused


def answered_words(handler: Path, where: str) -> tuple[set[str], set[tuple[str, str]], dict[str, set[str]]]:
    """The tuning console's words: execute_()'s `ieq_(cmd, "w")` tests, the
    `ieq_(tok[1], "a")` arguments it reads, and each word's print_help() line."""
    text = handler.read_text(encoding="utf-8")
    body, _ = c_function_body(text, "execute_", where)
    words: set[str] = set()
    args: set[tuple[str, str]] = set()
    current = None
    def live(pat: str, line: str, raw: str) -> list[str]:
        # group 1 of each match in the raw line whose start the blanked line keeps
        return [m.group(1) for m in re.finditer(pat, raw) if line[m.start()] != " "]

    for line, raw in unconditional_lines(body):
        found = live(r'\bieq_\(\s*cmd\s*,\s*"([^"]+)"\s*\)', line, raw)
        if found:
            words.update(found)
            current = found[0]
        for a in live(r'\bieq_\(\s*tok\[1\]\s*,\s*"([^"]+)"\s*\)', line, raw):
            if current:
                args.add((current, a))
    help_body, _ = c_function_body(text, "print_help", where)
    help_words: dict[str, set[str]] = {}
    for lit in string_literals(help_body):
        m = re.match(r"^\[tune\]\s+(\w+)\b(.*)$", lit)
        if m:
            help_words.setdefault(m.group(1), set()).update(label_words(lit))
    return words, args, help_words


def header_default(header: Path, macro: str, where: str) -> int | None:
    """The default `header` gives `macro`, or None when it defines none.

    The definition is read by _tooling.read_const's rule (a whole word
    defined exactly once, a plain decimal literal, comments and literals not
    code), and it must be the overridable kind: the `#define` directly inside
    `#ifndef MACRO` (or `#if !defined(MACRO)`), in that conditional's own
    branch, under nothing else but the header's include guard. An env's
    -DMACRO then wins, as feature_value() reads it; a `#define` any other
    way would be the compiler's value whatever the env says, or one
    conditional on something this reader does not evaluate, so it is
    refused. So is an `#undef MACRO` anywhere in the header (after it the
    macro is undefined, 0 to `#if`, whatever the env or the default said),
    and a `#define` whose logical line runs past its physical one (a block
    comment closed on the next line, with code after it), which read_const
    itself refuses since F429; the check below stays, held to this reader's
    own logical lines. Directives are read on their logical lines
    (pp_directives), so a guard continued by a comment is read whole."""
    text = read(header)
    stripped = _c_strip(text)
    name = re.escape(macro)
    rel = header.relative_to(REPO).as_posix() if header.is_relative_to(REPO) else header.as_posix()
    directives = pp_directives(text)
    for i, d in directives:
        if re.fullmatch(rf"#[ \t]*undef[ \t]+{name}(?![A-Za-z0-9_]).*", d):
            die(f"{where}: {rel} line {i + 1} has `{d}`; after it {macro} is undefined, 0 to the "
                f"handler's `#if {macro}` whatever the env sets, and this reader does not follow "
                f"what the preprocessor does after an #undef; refusing to read {macro}")
    if not re.search(rf"^[ \t]*#[ \t]*define[ \t]+{name}(?![A-Za-z0-9_])", stripped, re.M):
        return None
    value = read_const(header, macro, read)
    lines = stripped.split("\n")
    stack: list[tuple[int, str, str | None]] = []
    for n, (i, d) in enumerate(directives):
        if _PP_OPEN.match(d):
            stack.append((n, d, None))
        elif _PP_BRANCH.match(d) and stack:
            stack[-1] = (stack[-1][0], stack[-1][1], d)
        elif _PP_CLOSE.match(d) and stack:
            stack.pop()
        elif re.fullmatch(rf"#[ \t]*define[ \t]+{name}(?![A-Za-z0-9_]).*", d):
            if d != " ".join(lines[i].split()):
                die(f"{where}: {rel} line {i + 1} defines {macro} as `{d}`, a logical line that runs "
                    f"past its physical one (a comment closed on a later line, code after it); "
                    f"refusing to read it")
            guard = re.compile(rf"#[ \t]*ifndef[ \t]+{name}|#[ \t]*if[ \t]+![ \t]*defined[ \t]*"
                               rf"(?:\([ \t]*{name}[ \t]*\)|[ \t]+{name})")
            ok = bool(stack) and stack[-1][2] is None and bool(guard.fullmatch(stack[-1][1]))
            for k, opener, branch in stack[:-1]:
                g = re.fullmatch(r"#[ \t]*ifndef[ \t]+([A-Za-z_][A-Za-z0-9_]*)", opener)
                nxt = directives[k + 1][1] if k + 1 < len(directives) else ""
                if not (g and branch is None and re.fullmatch(rf"#[ \t]*define[ \t]+{g.group(1)}", nxt)):
                    ok = False
            if not ok:
                die(f"{where}: {rel} line {i + 1} defines {macro}, but not as the `#ifndef {macro}` / "
                    f"`#define {macro} <digits>` default an env's -D{macro} overrides (inside "
                    + (" and ".join(f"`{o}`" + (f" (its `{br}` branch)" if br else "") for _, o, br in stack)
                       or "no conditional") +
                    "); refusing to say which value the compiler takes")
            return value
    die(f"{where}: {rel} names {macro}'s #define where this reader cannot place it; refusing to read it")


def handler_redefines(handler: Path, macro: str) -> list[tuple[int, str]]:
    """(line index, directive) of every `#define MACRO` or `#undef MACRO` in
    the handler's own file, read on logical lines. The handler's `#if MACRO`
    reads whatever its own file last did to MACRO, which neither the env nor
    the config header's default says, so a gated chip whose macro the handler
    file touches is refused (_monitor_record)."""
    name = re.escape(macro)
    return [(i, d) for i, d in pp_directives(read(handler))
            if re.fullmatch(rf"#[ \t]*(?:define|undef)[ \t]+{name}(?![A-Za-z0-9_]).*", d)]


def feature_value(project: str, env: str, macro: str, header: Path, where: str) -> int:
    """The value `macro` has when `env` compiles `project`, as `#if MACRO`
    reads it: the env's own -DMACRO / -DMACRO=<digits> when it sets one
    (env_define_value, which refuses every spelling env_defines refuses),
    otherwise `header`'s overridable default (header_default). 1 or 0; any
    other value, or a macro neither defines, is refused rather than read as
    on or off."""
    what = f"{where}: {macro} for {project} env {env}"
    miss = "the guess would offer a chip the build compiles out, or hide one it compiles in"
    from_env = env_define_value(project, env, macro, what, miss)
    from_header = header_default(header, macro, where)
    value = from_env if from_env is not None else from_header
    if value is None:
        die(f"{what}: neither the env's build_flags nor {header.relative_to(REPO).as_posix()} defines it; "
            f"refusing to read it as 0")
    if value not in (0, 1):
        die(f"{what} is {value}, neither 0 nor 1; refusing to say whether the chip's command is compiled in")
    return value


def includes_header(handler: Path, header: Path) -> bool:
    """Whether `handler` includes `header` (by its file name) at its top
    level, under no preprocessor conditional."""
    depth = 0
    for raw, line in zip(read(handler).splitlines(), _c_strip(read(handler)).splitlines()):
        if _PP_OPEN.match(line):
            depth += 1
        elif _PP_CLOSE.match(line):
            depth -= 1
        elif depth == 0 and re.match(r"\s*#\s*include\b", line):
            m = re.match(r'\s*#\s*include\s*[<"]([^>"]+)[>"]', raw)
            if m and Path(m.group(1)).name == header.name:
                return True
    return False


@functools.lru_cache(maxsize=None)
def _monitor_block(project: str, env: str) -> str:
    return json.dumps(_monitor_record(project, env))


def monitor_block(project: str, env: str) -> dict:
    """The product's monitor vocabulary, held to its firmware (see above) and
    to the build its env compiles (a gated chip is offered only where its
    macro resolves to 1) — derived once per firmware project and env, a
    fresh copy per product."""
    return json.loads(_monitor_block(project, env))


def _monitor_record(project: str, env: str) -> dict:
    spec = MONITOR_VOCAB.get(project)
    if spec is None:
        die(f"{project}: no MONITOR_VOCAB entry — say which commands its firmware answers "
            f"(kind 'none' when it reads no serial commands)")
    kind = spec["kind"]
    where = f"MONITOR_VOCAB[{project!r}]"
    for c in spec["cmds"]:
        if len(c) not in (2, 3) or (len(c) == 3 and kind != "keys"):
            die(f"{where}: chip {c!r} — a chip is (command, label), or (key, label, 'FEATURE_X') "
                f"for a key console's gated key")
    offered = []
    if kind == "none":
        if spec["cmds"]:
            die(f"{where}: kind 'none' carries no commands")
        reads = re.search(r"\bSerial\s*\.\s*(?:read|available|peek|readString|readBytes)\s*\(",
                          _c_strip(project_source_text(project)))
        if reads:
            die(f"{where}: kind 'none', but the firmware reads its serial console "
                f"({reads.group(0)!r}) — give it its vocabulary")
    elif kind == "keys":
        handler = REPO / spec["handler"]
        keys, help_words, gated, refused = answered_keys(handler, spec["handler"])
        if "h" not in keys or "h" not in [c[0] for c in spec["cmds"]]:
            die(f"{where}: the placeholder promises 'h shows its menu' — the firmware must "
                f"answer h and the chips must offer it")
        for key, label, *gate in spec["cmds"]:
            if len(key) != 1:
                die(f"{where}: chip {key!r} ({label}) — a key console's command is one key")
            if key in refused:
                die(f"{where}: chip {key!r} ({label}) — {spec['handler']} handle_serial_commands() answers it "
                    f"only {refused[key]}; this catalog reads exactly one `#if FEATURE_X` and refuses the rest")
            if gate:
                if key in keys:
                    die(f"{where}: chip {key!r} ({label}) names gate {gate[0]}, but {spec['handler']} answers it "
                        f"with no #if around it — drop the gate")
                if gated.get(key) != gate[0]:
                    found = f"under `#if {gated[key]}`" if key in gated else "nowhere"
                    die(f"{where}: chip {key!r} ({label}) names gate {gate[0]}, but {spec['handler']} "
                        f"handle_serial_commands() answers it {found}")
            elif key not in keys:
                hint = (f" — it is answered only under `#if {gated[key]}`: name the gate, "
                        f"({key!r}, {label!r}, {gated[key]!r})") if key in gated else ""
                die(f"{where}: chip {key!r} ({label}) — {spec['handler']} "
                    f"handle_serial_commands() does not answer it unconditionally{hint}")
            missing = label_words(label) - help_words.get(key, set())
            if missing:
                die(f"{where}: chip {key!r} is labeled {label!r}, but the firmware's own help line "
                    f"for {key!r} does not say {sorted(missing)}")
            if gate:
                if "config" not in spec:
                    die(f"{where}: chip {key!r} names gate {gate[0]} but the entry names no config header "
                        f"to read its default from")
                header = REPO / spec["config"]
                if not includes_header(handler, header):
                    die(f"{where}: {spec['handler']} does not include {spec['config']} at its top level, so "
                        f"that header's defaults are not the ones its #if lines read")
                touched = handler_redefines(handler, gate[0])
                if touched:
                    die(f"{where}: chip {key!r} names gate {gate[0]}, and {spec['handler']} itself has "
                        + ", ".join(f"`{d}` (line {i + 1})" for i, d in touched)
                        + f"; its #if then reads that, not the env's or {spec['config']}'s value; "
                        f"refusing to say whether {key!r} is compiled in")
                if feature_value(project, env, gate[0], header, where) != 1:
                    continue
            offered.append([key, label])
    elif kind == "words":
        words, args, help_words = answered_words(REPO / spec["handler"], spec["handler"])
        src = _c_strip(project_source_text(project))
        if not re.search(r"\.feed\s*\(\s*\(char\)\s*Serial\s*\.\s*read\s*\(\s*\)\s*\)", src):
            die(f"{where}: the firmware never feeds its serial console to the tuning console")
        for cmd, label in spec["cmds"]:
            word, *rest = cmd.split()
            if word not in words:
                die(f"{where}: chip {cmd!r} — {spec['handler']} execute_() does not answer {word!r}")
            for a in rest:
                if (word, a) not in args:
                    die(f"{where}: chip {cmd!r} — execute_() reads no {a!r} after {word!r}")
            missing = label_words(label) - help_words.get(word, set())
            if missing:
                die(f"{where}: chip {cmd!r} is labeled {label!r}, but the console's help line "
                    f"for {word!r} does not say {sorted(missing)}")
            offered.append([cmd, label])
    else:
        die(f"{where}: unknown kind {kind!r}")
    return {"kind": kind, "cmds": offered, "placeholder": MONITOR_PLACEHOLDERS[kind]}


def main() -> None:
    registry = json.loads(read(CANARY_LOCAL / "devices/registry.json"))
    fw_train = registry.get("fw_train")
    if not fw_train:
        die("registry.json has no fw_train")
    train_key(fw_train)
    corroborate_capability_trains()

    # Pin every release asset URL to this train's tag (fw-v<train>) — see
    # release_download_base(): /latest/ is unsafe here because native-app
    # releases share the repo and become GitHub's "latest".
    release_base = release_download_base(fw_train)
    manifest_url = f"{release_base}/manifest-flash.json"

    flavors = {f["name"]: f for f in json.loads(read(REPO / "firmware/flavors.json"))}

    # The device manifests: which device each flasher product installs onto,
    # and that device's silicon. A product no manifest claims is refused —
    # the catalog must not offer hardware the rest of the tree cannot name.
    manifest_of = by_flasher_product(load_manifests(REPO))

    vision_detect = vision_detect_block()
    sense_reflexes = {f: sense_reflexes_block(f) for f in ("default", "wellbeing")}

    products_out = []
    chips_used = set()
    for p in PRODUCTS:
        manifest = manifest_of.get(p["id"])
        if manifest is None:
            die(f"{p['id']}: no devices/<slug>/device.json claims this product "
                f"(flasher.product or flasher.variants) — add it to the device it installs "
                f"onto, or drop the row")
        flavor = flavors.get(manifest["family"])
        if flavor is None or not (REPO / flavor["dir"]).is_dir():
            die(f"{p['id']}: devices/{manifest['slug']} family '{manifest['family']}' is not a "
                f"firmware/flavors.json product with a project directory")
        project = flavor["dir"]
        derived = board_for_env(project, p["env"])
        if derived != p["board"]:
            die(
                f"board drift for {p['id']}: table says '{p['board']}' but "
                f"{project} env '{p['env']}' builds for '{derived}'. "
                f"Update PRODUCTS in gen_flash.py (and the chip guard follows)."
            )
        # Chip + flash size: the manifest's, which the linter proves against
        # boards.json and the env's `board =`; board_tier() re-checks the chip
        # against the registry row below because the chip guard trusts it.
        chip = manifest["board"]["mcu"]
        if chip not in CHIP_INFO:
            die(f"{p['id']}: devices/{manifest['slug']} board.mcu '{chip}' has no CHIP_INFO "
                f"copy — extend CHIP_INFO")
        chips_used.add(chip)
        flash_mb = manifest["board"].get("flash_mb")
        if not flash_mb:
            die(f"{p['id']}: devices/{manifest['slug']} has no board.flash_mb — the flasher "
                f"names the module from chip + flash size, so it cannot be omitted here")
        fam_ids = [f["id"] for f in FAMILIES]
        if p.get("family") not in fam_ids:
            die(f"{p['id']}: family '{p.get('family')}' is not in FAMILIES")
        role = product_role(p["id"])
        door = train_gated_setup_door(project, p["env"], fw_train)
        hatch = HATCH_MOMENTS[hatch_kind(p["id"], p["provisioning"], door)]
        broker_tls, broker_tls_from = train_gated_broker_tls(project, p["env"], fw_train)
        entry = {
            "id": p["id"],
            "name": p["name"],
            "tagline": p["tagline"],
            "family": p["family"],
            "board_label": p["board_label"],
            "chip": chip,
            "flash_mb": flash_mb,
            "board": p["board"],
            "asset_stem": p["asset_stem"],
            "provisioning": p["provisioning"],
            "provisioning_note": provisioning_note(p["provisioning"], door),
            # Whether the PINNED train's image opens the Bluetooth setup door
            # (Improv Wi-Fi) — what the build compiles (has_setup_door), from
            # the first train whose release carries it (CAPABILITY_TRAINS).
            # Both flashers gate the "leave the WiFi blank, your iPhone hands
            # it over" note and the first-boot key listener on it.
            "setup_door": door,
            "wifi_nvs": wifi_scheme(project),
            "broker_nvs": reads_broker(project),
            # Whether a provisioned TLS mode is honored by the PINNED train's
            # image (the shared transport is compiled in, the env does not
            # build it out, and the release carries it — CAPABILITY_TRAINS):
            # both flashers offer the CA / fingerprint / lab modes only where
            # this is true, and say why where it is not (nightstand-c6's
            # plain-only build; broker_tls_from's not-yet-released train).
            "broker_tls": broker_tls,
            **({"broker_tls_from": broker_tls_from} if broker_tls_from else {}),
            "hatch": hatch,
            "serial_receipt": supports_serial_receipt(project),
            # The post-flash monitor's commands, from this product's firmware
            # (monitor_block): its chips and its box's placeholder on all
            # three benches.
            "monitor": monitor_block(project, p["env"]),
            "role": role,
            "prove": prove_block(role, p["id"], (manifest.get("lab") or {}).get("card")),
        }
        if p.get("pick_label"):
            entry["pick_label"] = p["pick_label"]
        # How you physically reach this board's flashing port (BOARD_ACCESS).
        # Absent for every family that just plugs in. A product-id key wins
        # over its family's: the classic-ESP32 boards share the `canary`
        # family with the XIAO, which needs no ceremony.
        # `key` is what the frontends deduplicate on when they render the
        # access cards once each. Family-keyed notes collapse across their
        # family (one card for all of Sense); product-keyed notes must NOT —
        # the ESP32-CAM and the WROOM DevKit are both `canary` family and
        # need opposite instructions, and dedup-by-family silently dropped
        # the second one.
        if p["id"] in BOARD_ACCESS:
            entry["access"] = {**BOARD_ACCESS[p["id"]], "key": p["id"]}
        elif p["family"] in BOARD_ACCESS:
            entry["access"] = {**BOARD_ACCESS[p["family"]], "key": p["family"]}
        # Support tier, DERIVED from the board registry — never typed here.
        # The flasher is where a claim meets a person with a board in hand,
        # so "CI builds this; nobody has booted it" has to travel with the
        # install button or it isn't really being said.
        tier = board_tier(p, manifest)
        if tier:
            entry["tier"] = tier
        # The dials that genuinely apply to this product — Vision's four NVS
        # numbers are flash-bakeable; Sense's reflexes are compile-time and
        # say so. Nothing here is decorative.
        if role == "vision":
            entry["detect"] = vision_detect
        elif role == "sense":
            entry["reflexes"] = sense_reflexes[
                "wellbeing" if "wellbeing" in p["id"] else "default"]
        fig = figure_block(p, project, manifest)
        if fig:
            entry["figure"] = fig
        products_out.append(entry)

    # Family coverage: every family has products; a family with a variant
    # choice carries its question and every member answers it (pick_label);
    # single-product families must NOT carry stray pick labels.
    for fam in FAMILIES:
        members = [q for q in products_out if q["family"] == fam["id"]]
        if not members:
            die(f"family '{fam['id']}' has no products — drop it or add one")
        if len(members) > 1:
            if not fam.get("pick"):
                die(f"family '{fam['id']}' has {len(members)} products but no pick question")
            for q in members:
                if not q.get("pick_label"):
                    die(f"{q['id']}: family '{fam['id']}' asks a question but this product has no pick_label")

    doc = {
        "$generated_by": "canary-local/tools/gen_flash.py — do not edit by hand",
        "$doc": "Browser flasher catalog. Live binaries come from manifest_url "
                "(the signed release); this file supplies the chip guard and the "
                "human copy, and is honest even before a release exists.",
        "fw_train": fw_train,
        "repo": REPO_SLUG,
        "release_download": release_base,
        "manifest_url": manifest_url,
        # The pinned Ed25519 release public key (from the firmware header) so
        # the flasher verifies image signatures against the same key the device
        # does. All-zero until the signing ceremony → flasher falls back to
        # checksum-only and says so.
        "release_pubkey": read_release_pubkey(),
        "flash_baud": 921600,
        "console_baud": 115200,
        "chips": {c: CHIP_INFO[c] for c in sorted(chips_used)},
        # The family layer (see FAMILIES): the picker's browse structure and
        # the variant questions. Emitted only after the coverage validation
        # below — a family with no products, or a multi-product family with
        # no question, refuses to generate.
        "families": FAMILIES,
        "products": products_out,
        # What a monitor shows when it cannot name the board's firmware: no
        # command chips, and a box that says why (monitor_block()).
        "monitor_unknown": {"kind": "unknown", "cmds": [],
                            "placeholder": MONITOR_PLACEHOLDERS["unknown"]},
        # The boards that SHOW — known and named by the flasher, previewed by
        # the real firmware compiled to WASM, honest about not being in the
        # release train yet. See displays_block().
        "displays": displays_block(),
        # Every dial and toggle, explained once (flash-core.js helpTopic).
        "settings_help": settings_help_block(
            vision_detect, sense_reflexes["default"], sense_reflexes["wellbeing"]),
        # The coach's lesson deck — waiting is optional learning (pickLesson).
        "lessons": LESSONS,
        # The settings/about panel's facts — parsed from LICENSE + vendor
        # provenance files, never typed (about_block()).
        "about": about_block(),
        # The Vision's camera module — a different chip (Himax HX6538 behind a
        # CH343 bridge), a different engine (ROM bootloader + XMODEM, mirrored
        # from Seeed's open-source flasher), the same posture: pinned asset,
        # SHA-256 before a byte is written, and you can't brick it (the burn
        # menu lives in ROM). Facts drift-gated against the device guide.
        "we2_module": we2_module_block(release_base),
        # The promise the whole tool is built to keep, shown in the UI and
        # grounded in docs/firmware_ota.md § the no-brick guarantees.
        "no_brick": {
            "headline": "You cannot brick your Canary from here.",
            "why": "The ESP32’s first-stage bootloader lives in mask ROM — it can’t "
                   "be erased or overwritten over USB. If a flash is interrupted or an "
                   "image is wrong, the board just drops back into download mode and you "
                   "flash again. Nothing you click here is one-way.",
            "points": [
                "Unplug mid-flash? No harm — reconnect and start over.",
                "Wrong image for the chip? The flasher won’t offer it, and the ROM "
                "would refuse it anyway.",
                "Want to go back? Take a one-click backup first and restore it any time.",
            ],
        },
        # Recovery ladder if the board won't connect — the same BOOT/RESET
        # gesture the flashing lesson teaches, surfaced right where it's needed.
        "recovery": [
            {
                "when": "The board doesn’t show up when you click Connect",
                "do": "Unplug and replug the USB-C cable — use a data cable, not a "
                      "charge-only one. Then click Connect again.",
            },
            {
                "when": "It connects but won’t sync / detect",
                "do": "Put it in download mode by hand: hold BOOT (B), tap RESET (R), "
                      "release BOOT — then click Connect.",
            },
            {
                "when": "You’re not on Chrome, Edge, or another Chromium browser",
                "do": "Web Serial only exists there. Use the guided PlatformIO / Arduino "
                      "path instead — same result, a few more steps.",
            },
        ],
    }

    validate_we2_guide()

    out = CANARY_LOCAL / "devices/flash.json"
    rendered = json.dumps(doc, indent=2, ensure_ascii=False) + "\n"
    if "--check" in sys.argv[1:]:
        current = out.read_text(encoding="utf-8") if out.exists() else ""
        if current != rendered:
            die(f"{out.relative_to(REPO)} is stale — run python3 canary-local/tools/gen_flash.py "
                f"and commit the result", code=1)
        print(f"{out.relative_to(REPO)} is up to date — {len(products_out)} products, "
              f"chips: {', '.join(sorted(chips_used))}")
        return
    out.write_text(rendered, encoding="utf-8")
    print(f"wrote {out.relative_to(REPO)} — {len(products_out)} products, "
          f"chips: {', '.join(sorted(chips_used))}")


GUIDE = REPO / "docs/hardware/grove_vision_ai_v2_guide.md"


WE2_CORE = CANARY_LOCAL / "assets/we2-core.js"


def we2_engine_fact(src: str, name: str) -> str:
    """Read a WE2 constant straight out of the engine so the catalog can't
    disagree with the code that does the burning. we2-core.js is the ONE
    place these live; the offline test (tests/we2.test.js) re-ties the two."""
    m = re.search(rf"\b{name}\s*:\s*(0x[0-9a-fA-F]+|\d+)", src)
    if not m:
        die(f"ERROR: WE2.{name} not found in {WE2_CORE.name} "
            "— the flasher engine moved; the catalog can't be built without it.")
    return m.group(1)


def we2_module_block(release_base: str) -> dict:
    # The burn address is the engine's, verbatim — never a second literal that
    # could drift from what we2-core.js actually writes to. Read once; read()
    # dies cleanly if the engine file is gone. int(..., 0) accepts a hex baud
    # literal too, so a future 0x… value in we2-core.js still parses.
    src = read(WE2_CORE)
    model_addr = we2_engine_fact(src, "MODEL_ADDR")
    baud = int(we2_engine_fact(src, "BAUD"), 0)
    usb_vid = we2_engine_fact(src, "USB_VID")
    usb_pid = we2_engine_fact(src, "USB_PID")
    return {
        "name": "Grove Vision AI V2 — the Vision’s camera module",
        "chip": "Himax HX6538 (WiseEye2) · Ethos-U55 NPU · CH343 USB-serial",
        "usb_vid": usb_vid,
        "usb_pid": usb_pid,
        "baud": baud,
        "model_addr": model_addr,
        "manifest_url": f"{release_base}/manifest-vision-model.json",
        "model": {
            "name": "Person Detection",
            "arch": "Swift-YOLO (tiny) · 192×192×3 RGB · compiled for the Ethos-U55",
            "license": "MIT — Seeed SSCMA model zoo, redistributable with attribution",
            "why_pinned": "One model, chosen and tested with the canary-vision firmware "
                          "train. No catalog to scroll, no wrong pick to make — and the "
                          "firmware’s runtime class-index setting absorbs any future swap.",
        },
        "port_note": "the MODULE’s USB-C port (the big carrier-PCB one, next to the Grove "
                     "connector) — not the XIAO’s. The XIAO port cannot reach the Himax flash.",
        "persistence": "The model lives in the module’s own 16 MB flash and persists across "
                       "power cycles and every future host reflash.",
        "no_brick": "The burn menu lives in the HX6538’s ROM bootloader — an interrupted "
                    "transfer just means reset and flash again. And a bricked module "
                    "bootloader is still recoverable through the host over I2C "
                    "(we2_iic_bootloader_recover — device guide §7).",
        "engine": "SecuraCV WE2 engine (assets/we2-core.js) — XMODEM/CRC-16 at 921600 over "
                  "WebSerial, the same wire protocol Seeed’s open-source flasher speaks, "
                  "clean-room implemented and pinned by tests/we2.test.js.",
        "docs": "docs/hardware/grove_vision_ai_v2_guide.md",
        # The live bench: how to get the camera preview working, start to
        # finish, plus the fixes for every way it usually goes sideways.
        # Threshold defaults come from the drift-gated vision lab data (the
        # SSCMA model-zoo YOLO defaults), never typed here.
        "bench": bench_block(),
    }


VISION_LAB_WIRE_KEYS = ("tscore_default", "tiou_default")


def bench_block() -> dict:
    wire = json.loads(read(VISION_LAB))["model_load"]["wire"]
    for k in VISION_LAB_WIRE_KEYS:
        if not isinstance(wire.get(k), int):
            die(f"vision.json model_load.wire.{k} missing — bench defaults would lie")
    return {
        "defaults": {"tscore": wire["tscore_default"], "tiou": wire["tiou_default"]},
        "steps": [
            "Plug the MODULE’s own USB-C port into this computer — the big port on "
            "the camera carrier board, next to the Grove connector. The XIAO’s port "
            "can’t reach the camera.",
            "Click Connect and pick “USB Single Serial” (the CH343). If the model "
            "isn’t on the module yet, burn it first — one click, verified.",
            "Press “Start live preview”. Frames appear within a second or two, with "
            "a box and a confidence score on everything the model finds.",
            "Aim and light it like the real spot: face the camera, two to four "
            "meters, light on you rather than behind you. Watch the meter climb.",
            "Tune if needed: Confidence (TSCORE) is the module’s reporting floor — "
            "raise it to shrug off weak phantoms, lower it to catch more. IoU (TIOU) "
            "merges overlapping boxes of the same object.",
            "Press Stop when done. Day-to-day aiming stays boxes-only over MQTT — "
            "the video stream exists only on this attended bench.",
        ],
        "troubleshooting": [
            {"when": "No port shows up in the picker",
             "fix": "Wrong port (the XIAO’s instead of the module’s), a charge-only "
                    "cable, or Linux missing the one udev rule — device guide §7. "
                    "Unplug, replug into the module’s port, use a data cable."},
            {"when": "Connected, but Start shows no frames",
             "fix": "The module may still be in its bootloader — power-cycle it "
                    "(unplug/replug), reconnect, start again. If it persists, the "
                    "module might run non-SSCMA firmware; reflash the model here."},
            {"when": "Frames, but never a box",
             "fix": "Check the model is burned (the header above says so), then step "
                    "back — Swift-YOLO wants the whole person in frame, not a face "
                    "filling it. Try more light, or lower Confidence a notch."},
            {"when": "The image is black or very dark",
             "fix": "Peel the lens film if it’s still on, add light in front of the "
                    "camera, and give the sensor a second to auto-expose."},
            {"when": "Boxes flicker or split in two",
             "fix": "Raise IoU (TIOU) slightly so overlapping candidates merge, or "
                    "raise Confidence so marginal duplicates drop."},
            {"when": "Scores feel low",
             "fix": "Confidence is a reporting floor, not a grade — a steady 60-80% "
                    "on a well-lit person is normal and plenty. Chase framing and "
                    "light before chasing 99%."},
        ],
    }


def validate_we2_guide() -> None:
    """Drift-gate the module facts against the device guide (the doc of record)."""
    try:
        guide = GUIDE.read_text(encoding="utf-8")
    except OSError:
        sys.exit("gen_flash.py: ERROR: device guide missing: " + str(GUIDE))
    for needle, label in [
        ('ATTRS{idVendor}=="1a86"', "CH343 USB vendor id"),
        ('ATTRS{idProduct}=="55d3"', "CH343 USB product id"),
        ("921600", "module serial baud"),
        ("HX6538", "module chip name"),
        ("16 MB", "module flash size"),
        ("we2_iic_bootloader_recover", "I2C bootloader recovery"),
        ("never the module's", "port rule"),
    ]:
        if needle not in guide:
            sys.exit(f"gen_flash.py: ERROR: we2_module fact drifted — {label} "
                     f"({needle!r}) not found in {GUIDE.name}")


if __name__ == "__main__":
    main()
