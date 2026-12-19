#!/usr/bin/env python3
"""Pins scripts/check_firmware_advisories.py — the firmware's third-party
versions against their upstreams' published repository advisories (A2-20).

What is pinned and why:
  • GitHub's `vulnerable_version_range` grammar (`>= a, < b`, `<= a`, `= a`,
    a `v` prefix, 2.8 == 2.8.0, a pioarduino `55.03.38-1`), and a range it
    cannot read is None, never "not affected";
  • coverage cannot pass vacuously: a third-party component with no exact
    version, or a name with no upstream repository, is a gap that fails;
    only an Arduino core on the action's "latest" that CI-only rows build
    is listed as not checked, and the same core on a release row is a gap;
  • the comparison: an affected version fails, a patched one passes, a
    withdrawn advisory is skipped, a REVIEWED one is skipped, an advisory
    with no range or an unreadable one is "unread" and fails;
  • main(): exit 0 clean, 1 on a match or a gap, 2 when an upstream cannot
    be read; --coverage makes no request; the job token is sent when set;
  • the API client follows the `Link: rel="next"` pages;
  • the committed SBOM: every third-party name maps to an upstream, and the
    only gaps are the floating lib_deps of FLOATING_PRODUCTS;
  • RELEASE_WORKFLOWS equals gen_firmware_sbom.py's, and audit.yml runs the
    check weekly with the job's own token and no secret;
  • every REVIEWED key is a well-formed GHSA id and every verdict names a
    file or a version, and a repository file it names exists;
  • the verdicts that rest on the 3.3.11 core's prebuilt sdkconfig keep their
    footing: no .ini rebuilds the IDF (custom_sdkconfig, board_espidf.*,
    custom_component*, boards_dir, a project boards/ JSON with an espidf key,
    framework = arduino, espidf on a core-3 env), and every core-3 env and
    sketch.yaml profile is an ESP32-S3 or an ESP32-C6;
  • the verdicts for LVGL's four file-parser advisories keep theirs: the SBOM
    pins LVGL at the two releases they were read at, every lv_conf.h in the
    tree is the display's (the three named parsers off, no filesystem driver
    on), no build input names one of those keys or points LVGL at another
    lv_conf, no source calls an LVGL entry point that takes a file, and both
    native LVGL scripts run the checker that holds the library's half.

No test makes a network request. Discovered by lint.yml's
`unittest discover -s scripts/tests`.
"""
from __future__ import annotations

import importlib.util
import io
import json
import os
import re
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

REPO = Path(__file__).resolve().parents[2]


def _load(name: str, rel: str):
    spec = importlib.util.spec_from_file_location(name, REPO / rel)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)  # type: ignore[union-attr]
    return mod


ca = _load("check_firmware_advisories", "scripts/check_firmware_advisories.py")

# Every product's lib_deps are exact pins (firmware/canary/platformio.ini
# included), so the committed SBOM may have no coverage gap at all. A product
# named here would be allowed to float; keep the set empty.
FLOATING_PRODUCTS: set[str] = set()


def _lib(name: str, version: str | None, group: str = "upstream", **props) -> dict:
    c = {"bom-ref": f"lib:{group}/{name}@{version or '^1'}", "type": "library",
         "group": group, "name": name,
         "properties": [{"name": k, "value": v} for k, v in sorted(props.items())]}
    if version:
        c["version"] = version
    return c


def _adv(ghsa: str, rng: str | None, patched: str = "9.9.9", **extra) -> dict:
    vulns = [] if rng == "NONE" else [{"package": {"ecosystem": "other", "name": "x"},
                                      "vulnerable_version_range": rng,
                                      "patched_versions": patched}]
    return dict({"ghsa_id": ghsa, "severity": "high", "summary": "s",
                 "withdrawn_at": None, "vulnerabilities": vulns}, **extra)


class Ranges(unittest.TestCase):
    def test_versions(self):
        self.assertEqual(ca.version_key("2.8"), ca.version_key("2.8.0"))
        self.assertEqual(ca.version_key("v5.5.4"), (5, 5, 4))
        self.assertEqual(ca.version_key("55.03.38-1"), (55, 3, 38, 1))
        for bad in ("", "5.1-rc1", "latest", "^7.0.0"):
            self.assertIsNone(ca.version_key(bad), bad)

    def test_the_github_range_grammar(self):
        cases = [
            (">= 1.0.0, < 1.4.3", "1.4.2", True), (">= 1.0.0, < 1.4.3", "1.4.3", False),
            (">= 1.0.0, < 1.4.3", "0.9.9", False), ("<= 2.5.1", "2.5.2", False),
            ("<= 2.5.1", "2.5.1", True), ("= 7.4.3", "7.4.3", True), ("7.4.3", "7.4.4", False),
            ("< 2.8", "2.8.0", False), ("< v5.5.4", "5.5.3", True), ("> 0.4", "0.4.0", False),
            ("== 55.03.38-1", "55.03.38-1", True), ("<55.03.38-2", "55.03.38-1", True),
        ]
        for rng, ver, hit in cases:
            parsed = ca.parse_range(rng)
            self.assertIsNotNone(parsed, rng)
            self.assertEqual(ca.in_range(ca.version_key(ver), parsed), hit, (rng, ver))

    def test_an_unreadable_range_is_none_not_unaffected(self):
        for rng in (None, "", "all versions", ">= 5.1-rc1", "~> 2.0", "< 2.0 || > 3.0"):
            self.assertIsNone(ca.parse_range(rng), rng)


class Coverage(unittest.TestCase):
    def test_first_party_is_not_compared_and_third_party_needs_an_exact_version(self):
        doc = {"components": [
            {"bom-ref": "common:ota", "group": "securacv", "name": "ota"},
            _lib("ArduinoJson", "7.4.3", "bblanchon"),
            _lib("PubSubClient", None, "knolleary", **{"securacv:version_spec": "^2.8",
                                                       "securacv:envs": "canary:release_ha"}),
            _lib("SomethingNew", "1.0.0", "someone"),
        ]}
        checked, gaps, skipped = ca.coverage(doc)
        self.assertEqual([c["name"] for c in checked], ["ArduinoJson"])
        self.assertEqual(skipped, [])
        self.assertEqual(len(gaps), 2, gaps)
        self.assertIn("has no exact version (spec ^2.8, used by canary:release_ha)", gaps[0])
        self.assertIn("no upstream repository for 'SomethingNew'", gaps[1])

    def test_only_a_ci_only_latest_core_is_left_unchecked(self):
        def core(paths: str) -> dict:
            return {"bom-ref": "framework:arduino-esp32@latest", "group": "espressif",
                    "name": "arduino-esp32", "type": "framework",
                    "properties": [{"name": "securacv:build_paths", "value": paths}]}
        _, gaps, skipped = ca.coverage({"components": [core(
            "arduino-cli (firmware.yml:build-arduino-cli)")]})
        self.assertEqual((len(gaps), len(skipped)), (0, 1))
        for release in ca.RELEASE_WORKFLOWS:
            _, gaps, skipped = ca.coverage({"components": [core(
                f"arduino-cli (firmware.yml:build-arduino-cli); arduino-cli ({release}:job)")]})
            self.assertEqual((len(gaps), len(skipped)), (1, 0), release)
        # a version-less core reached by anything but an arduino-cli row
        _, gaps, _ = ca.coverage({"components": [core("platformio (platform_core3)")]})
        self.assertEqual(len(gaps), 1)


class Compare(unittest.TestCase):
    comps = [_lib("NimBLE-Arduino", "2.5.2", "h2zero")]
    repo = "h2zero/NimBLE-Arduino"

    def _run(self, *advisories):
        return ca.compare(self.comps, {self.repo: list(advisories)})

    def test_an_affected_version_is_reported_and_a_patched_one_is_not(self):
        affected, unread = self._run(_adv("GHSA-aaaa", ">= 2.0.0, < 2.5.3", "2.5.3"))
        self.assertEqual(unread, [])
        self.assertEqual(len(affected), 1)
        self.assertIn("2.5.2 is in h2zero/NimBLE-Arduino GHSA-aaaa", affected[0])
        self.assertIn("patched: 2.5.3", affected[0])
        self.assertEqual(self._run(_adv("GHSA-bbbb", "< 2.5.2")), ([], []))

    def test_withdrawn_and_reviewed_advisories_are_skipped(self):
        self.assertEqual(self._run(_adv("GHSA-cccc", "<= 2.5.2",
                                        withdrawn_at="2026-01-01T00:00:00Z")), ([], []))
        with mock.patch.dict(ca.REVIEWED, {"GHSA-dddd": "BLE mesh only; not linked"}):
            self.assertEqual(self._run(_adv("GHSA-dddd", "<= 2.5.2")), ([], []))

    def test_an_advisory_without_a_readable_range_is_unread_and_fails(self):
        affected, unread = self._run(_adv("GHSA-eeee", "NONE"), _adv("GHSA-ffff", "all versions"))
        self.assertEqual(affected, [])
        self.assertEqual(len(unread), 2, unread)
        self.assertIn("names no affected range", unread[0])
        self.assertIn("'all versions' is not machine-readable", unread[1])


def _doc_file(tmp: str, components: list[dict]) -> Path:
    path = Path(tmp) / "sbom.json"
    path.write_text(json.dumps({"components": components}), encoding="utf-8")
    return path


class Main(unittest.TestCase):
    def _main(self, components, fetch, *extra, env=None):
        with tempfile.TemporaryDirectory() as tmp:
            path = _doc_file(tmp, components)
            out = io.StringIO()
            with mock.patch.dict("os.environ", env or {}, clear=True), redirect_stdout(out):
                rc = ca.main(["--sbom", str(path), *extra], fetch=fetch)
        return rc, out.getvalue()

    def test_exit_codes(self):
        comps = [_lib("ArduinoJson", "7.4.3", "bblanchon")]
        rc, out = self._main(comps, lambda repo, token: [])
        self.assertEqual(rc, 0, out)
        self.assertIn("1 third-party component(s) at an exact version, 1 upstream repo(s)", out)
        self.assertIn("Not covered:", out)
        rc, out = self._main(comps, lambda repo, token: [_adv("GHSA-1", "< 7.5.0")])
        self.assertEqual(rc, 1, out)
        self.assertIn("::error::affected:", out)

        def down(repo, token):
            raise OSError("proxy refused")
        rc, out = self._main(comps, down)
        self.assertEqual(rc, 2, out)
        self.assertIn("could not read the advisories of bblanchon/ArduinoJson", out)
        # a gap fails even when every advisory is clean
        rc, out = self._main(comps + [_lib("Crypto", None, "rweather")], lambda r, t: [])
        self.assertEqual(rc, 1, out)

    def test_coverage_mode_makes_no_request(self):
        def boom(repo, token):
            raise AssertionError("--coverage must not query")
        rc, _ = self._main([_lib("ArduinoJson", "7.4.3", "bblanchon")], boom, "--coverage")
        self.assertEqual(rc, 0)
        rc, _ = self._main([_lib("Crypto", None, "rweather")], boom, "--coverage")
        self.assertEqual(rc, 1)

    def test_the_job_token_is_sent_when_the_environment_has_one(self):
        seen = []
        self._main([_lib("ArduinoJson", "7.4.3", "bblanchon")],
                   lambda repo, token: seen.append(token) or [], env={"GH_TOKEN": "t0k"})
        self._main([_lib("ArduinoJson", "7.4.3", "bblanchon")],
                   lambda repo, token: seen.append(token) or [])
        self.assertEqual(seen, ["t0k", None])


class Client(unittest.TestCase):
    def test_pages_are_followed_and_the_token_is_a_bearer_header(self):
        pages = [([{"ghsa_id": "GHSA-1"}], '<https://api.github.com/next?after=x>; rel="next"'),
                 ([{"ghsa_id": "GHSA-2"}], "")]
        requests = []

        class Resp:
            def __init__(self, body, link):
                self.body, self.headers = body, {"Link": link}

            def read(self):
                return json.dumps(self.body).encode()

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def fake_urlopen(req, timeout):
            requests.append(req)
            return Resp(*pages[len(requests) - 1])

        with mock.patch.object(ca.urllib.request, "urlopen", fake_urlopen):
            got = ca.fetch_advisories("h2zero/NimBLE-Arduino", "tok")
        self.assertEqual([a["ghsa_id"] for a in got], ["GHSA-1", "GHSA-2"])
        self.assertEqual(requests[0].full_url,
                         "https://api.github.com/repos/h2zero/NimBLE-Arduino/"
                         "security-advisories?state=published&per_page=100")
        self.assertEqual(requests[1].full_url, "https://api.github.com/next?after=x")
        self.assertEqual(requests[0].get_header("Authorization"), "Bearer tok")


class TheTree(unittest.TestCase):
    def test_every_third_party_name_in_the_committed_sbom_has_an_upstream(self):
        doc = json.loads(ca.SBOM.read_text(encoding="utf-8"))
        names = {c["name"] for c in ca.third_party(doc)}
        self.assertTrue({"NimBLE-Arduino", "ArduinoJson", "PubSubClient", "Crypto", "lvgl",
                         "esp-idf", "arduino-esp32"} <= names, names)
        self.assertEqual(names - set(ca.UPSTREAM), set())

    def test_the_committed_sbom_gaps_are_only_the_floating_products(self):
        doc = json.loads(ca.SBOM.read_text(encoding="utf-8"))
        checked, gaps, skipped = ca.coverage(doc)
        self.assertTrue(checked)
        # firmware.yml's PR row floats on the 3.x line (`core-line`), so its
        # core has no version to compare and is the one component not checked.
        self.assertEqual([s.split(":")[0] + ":" + s.split(":")[1] for s in skipped],
                         ["framework:arduino-esp32@3.x"])
        by_ref = {c["bom-ref"]: c for c in doc["components"]}
        for gap in gaps:
            ref = gap.split(" has no exact version")[0]
            self.assertIn(ref, by_ref, gap)
            envs = next(p["value"] for p in by_ref[ref]["properties"]
                        if p["name"] == "securacv:envs")
            self.assertEqual({e.split(":")[0] for e in envs.split(",")} - FLOATING_PRODUCTS,
                             set(), gap)

    def test_release_workflows_match_the_generator(self):
        gs = _load("gen_firmware_sbom_for_advisories", "scripts/gen_firmware_sbom.py")
        self.assertEqual(ca.RELEASE_WORKFLOWS, gs.RELEASE_WORKFLOWS)

    def test_audit_yml_runs_it_weekly_with_no_secret(self):
        import yaml
        text = (REPO / ".github/workflows/audit.yml").read_text(encoding="utf-8")
        wf = yaml.safe_load(text)
        on = wf.get("on", wf.get(True))
        self.assertIn("schedule", on)
        self.assertIn("scripts/check_firmware_advisories.py", on["pull_request"]["paths"])
        job = wf["jobs"]["firmware-advisories"]
        runs = [s for s in job["steps"] if "check_firmware_advisories.py" in str(s.get("run"))]
        self.assertEqual(len(runs), 1)
        self.assertEqual(runs[0]["run"].strip(), "python3 scripts/check_firmware_advisories.py")
        self.assertEqual(runs[0]["env"], {"GH_TOKEN": "${{ github.token }}"})
        self.assertNotIn("secrets.", text)


class Reviewed(unittest.TestCase):
    """A REVIEWED entry silences an advisory for every pinned version, so it
    must name what it was reviewed against: a well-formed GHSA id (the OSV
    schema's alphabet), and a verdict that cites a file or a version. A file
    in this repository that a verdict cites must exist, so a rename or a
    deletion reopens the review instead of leaving a dead citation."""

    GHSA = re.compile(r"GHSA(?:-[23456789cfghjmpqrvwx]{4}){3}")
    PATH = re.compile(r"[\w.-]+(?:/[\w.-]+)+\.\w+")
    VERSION = re.compile(r"\b\d+\.\d+\.\d+\b")
    OURS = ("firmware/", "scripts/", "src/", "spec/", "docs/", "sbom/", ".github/",
            "canary-local/")

    def test_every_key_is_a_ghsa_id_and_every_verdict_names_a_file_or_a_version(self):
        self.assertTrue(ca.REVIEWED)
        for ghsa, why in ca.REVIEWED.items():
            self.assertTrue(self.GHSA.fullmatch(ghsa), ghsa)
            self.assertNotIn(ghsa, why, "a verdict says why, not which")
            paths, versions = self.PATH.findall(why), self.VERSION.findall(why)
            self.assertTrue(paths or versions, f"{ghsa} names no file and no version")
            for path in paths:
                if path.startswith(self.OURS):
                    self.assertTrue((REPO / path).exists(), f"{ghsa} cites {path}")

    def test_the_check_rejects_a_malformed_id(self):
        for bad in ("GHSA-aaaa", "GHSA-8cmm-3887-r32", "ghsa-8cmm-3887-r32j",
                    "GHSA-8cmm-3887-r32j ", "CVE-2026-42854", "GHSA-8cmm-3887-r3bj"):
            self.assertIsNone(self.GHSA.fullmatch(bad), bad)


class PrebuiltSdkconfigVerdicts(unittest.TestCase):
    """The REVIEWED verdicts for the ESP-IDF 5.5.5 advisories rest on the
    sdkconfig the 3.3.11 core ships prebuilt for the ESP32-S3 and the
    ESP32-C6 (DNS cache of one address, no ESP-TEE, NimBLE host, no
    Bluedroid). They hold only while no env rebuilds the IDF with its own
    sdkconfig and every core-3 build is one of those two chips; a change to
    either fails here, which reopens those reviews."""

    VERDICTS = ("GHSA-ch63-jxm5-vmvf", "GHSA-49x8-xqjg-2pjg",
                "GHSA-rjvf-fxv5-x87j", "GHSA-xcpr-5mqp-9qvv")
    CHIPS = ("esp32s3", "esp32c6")

    @staticmethod
    def _chip(text: str) -> str:
        return re.sub(r"[-_]", "", text.lower())

    def test_the_verdicts_are_reviewed(self):
        for ghsa in self.VERDICTS:
            self.assertIn(ghsa, ca.REVIEWED)

    # pioarduino 55.03.311 recompiles the IDF for an env's custom_sdkconfig,
    # for an espidf.custom_sdkconfig in the board manifest (which an env's
    # board_espidf.* key, or a board JSON from boards_dir or the project's own
    # boards/, puts there) and for custom_component_* keys; `framework =
    # arduino, espidf` builds the whole IDF. Any of them would replace the
    # prebuilt sdkconfig the verdicts were read against.
    REBUILD_KEY = re.compile(
        r"\s*(?:custom_sdkconfig|board_espidf\.[\w.]+|custom_component\w*|boards_dir)\s*=")

    def test_no_env_rebuilds_the_idf_with_its_own_sdkconfig(self):
        inis = [p for p in (REPO / "firmware").rglob("*.ini") if ".pio" not in p.parts]
        self.assertTrue(inis)
        for ini in inis:
            for n, line in enumerate(ini.read_text(encoding="utf-8").splitlines(), 1):
                code = re.split(r"\s;|^;", line, maxsplit=1)[0]
                self.assertIsNone(self.REBUILD_KEY.match(code),
                                  f"{ini.relative_to(REPO)}:{n}")
        for ini in (REPO / "firmware").rglob("platformio.ini"):
            for board in (ini.parent / "boards").glob("*.json"):
                self.assertNotIn("espidf", json.loads(board.read_text(encoding="utf-8")),
                                 f"{board.relative_to(REPO)}")

    def test_the_rebuild_guard_sees_every_trigger(self):
        for line in ("custom_sdkconfig = CONFIG_LWIP_DNS_MAX_HOST_IP=2",
                     "board_espidf.custom_sdkconfig = CONFIG_SECURE_ENABLE_TEE=y",
                     "custom_component_add = espressif/esp_tee",
                     "boards_dir = boards"):
            self.assertIsNotNone(self.REBUILD_KEY.match(line), line)
        self.assertIsNone(self.REBUILD_KEY.match("board_build.partitions = min_spiffs.csv"))

    def test_every_core3_build_is_an_esp32s3_or_an_esp32c6(self):
        gs = _load("gen_firmware_sbom", "scripts/gen_firmware_sbom.py")
        import configparser
        plat = configparser.ConfigParser(interpolation=None)
        plat.read(REPO / "firmware" / "envs" / "platformio" / "platforms.ini", encoding="utf-8")
        core3 = plat["platform_core3"]["platform"].strip()
        seen = 0
        for ini in sorted((REPO / "firmware").rglob("platformio.ini")):
            if ".pio" in ini.parts:
                continue
            cfg = gs.PioConfig(ini.parent)
            for name in cfg.envs():
                env = cfg.env(name)
                if env.get("platform", "").strip() != core3:
                    continue
                seen += 1
                self.assertNotIn("espidf", env.get("framework", ""),
                                 f"{ini.relative_to(REPO)} env:{name} builds the IDF itself")
                chip = self._chip(env.get("board_build.mcu") or env.get("board", ""))
                self.assertTrue(any(c in chip for c in self.CHIPS),
                                f"{ini.relative_to(REPO)} env:{name} builds core 3 for {chip!r}")
        self.assertGreater(seen, 0, "no env resolved to [platform_core3]")
        import yaml
        for sketch in sorted((REPO / "firmware").rglob("sketch.yaml")):
            for name, prof in (yaml.safe_load(sketch.read_text(encoding="utf-8"))
                               .get("profiles") or {}).items():
                cores = [p.get("platform", "") for p in prof.get("platforms") or []]
                if any(c.startswith("esp32:esp32 (3.") for c in cores):
                    chip = self._chip(prof["fqbn"].split(":")[2])
                    self.assertTrue(any(c in chip for c in self.CHIPS),
                                    f"{sketch.relative_to(REPO)} profile {name} is {chip!r}")


class LvglFileParserVerdicts(unittest.TestCase):
    """The REVIEWED verdicts for LVGL's four file-parser advisories (the binary
    font loader, the GIF decoder, .bin image files read into RAM,
    memory-mapped files) rest on one claim: no file reaches LVGL on a Canary
    display. This is this repository's half of it, read at the two pinned
    releases: whatever builds with LVGL builds with the display's lv_conf.h,
    which switches the three named parsers off and turns on no filesystem
    driver; no build input names one of those keys or points LVGL at another
    lv_conf; and no source calls an LVGL entry point that takes a file. A
    moved pin, a flipped key, a new flag or a first such call fails here,
    which reopens those reviews. The library's half (with that lv_conf.h the
    parsers compile to nothing, and nothing in LVGL registers a driver or
    calls the font loader) is check_lvgl_file_parsers.py, which both native
    LVGL scripts run against the fetched releases in canary-local.yml."""

    VERDICTS = ("GHSA-ppfh-jjp4-qwpr", "GHSA-727h-pcmp-4wh2",
                "GHSA-7v3h-5xf7-w737", "GHSA-j4m6-rm4m-6j95")
    PINS = {"8.4.0", "9.5.0"}
    OFF = ("LV_USE_GIF", "LV_BIN_DECODER_RAM_LOAD", "LV_USE_FS_MEMFS")
    LV_CONF = "firmware/projects/canary-display/include/lv_conf.h"
    CHECKER = "canary-local/emulator/test/check_lvgl_file_parsers.py"
    SCRIPTS = {"canary-local/emulator/test/glass_turn.sh": 1,         # LVGL 8.4
               "canary-local/emulator/test/glass_turn_lvgl9.sh": 2}   # 9.5, roomy and lean

    # Where a C or C++ source, an lv_conf.h or a build input can live. The two
    # skipped directories are the gitignored LVGL checkouts the native scripts
    # fetch: the library's own sources are the checker's to read, not ours.
    ROOTS = ("firmware", "canary-local", ".github/workflows")
    FETCHED = ("canary-local/emulator/third_party", "canary-local/emulator/test/third_party")
    SKIPPED = {".git", ".pio", "node_modules"}
    SOURCES = (".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".ino", ".inl")
    BUILD_INPUTS = (".ini", ".yaml", ".yml", ".sh", ".py", ".json", ".mk", ".cmake", ".txt")

    # An LVGL entry point that takes a file: the font loader of each major, the
    # GIF widget, and the filesystem API (opening a file, or registering the
    # driver that could).
    FILE_CALL = re.compile(r"\blv_(?:font_load|binfont_\w+|gif_\w+|fs_\w+)\s*\(")
    # A key the verdicts rest on, or one that takes lv_conf.h away from LVGL.
    # (`-DLV_USE_GIF` has no word boundary before the key, hence the lookbehinds.)
    KEY = re.compile(r"(?:(?<=-D)|(?<![A-Za-z0-9_]))(?:LV_USE_GIF|LV_BIN_DECODER_RAM_LOAD|"
                     r"LV_USE_FS_\w+|LV_CONF_SKIP|LV_CONF_PATH)\b")
    DEFINE = re.compile(r"^[ \t]*#[ \t]*define[ \t]+(\w+)(?:[ \t]+(\S+))?", re.M)

    @classmethod
    def _files(cls, suffixes: tuple[str, ...]):
        for root in cls.ROOTS:
            for base, dirs, files in os.walk(REPO / root):
                rel = Path(base).relative_to(REPO).as_posix()
                dirs[:] = sorted(d for d in dirs if d not in cls.SKIPPED
                                 and f"{rel}/{d}" not in cls.FETCHED)
                for name in sorted(files):
                    if name.endswith(suffixes) or name in ("Makefile", "CMakeLists.txt"):
                        yield Path(base) / name

    @staticmethod
    def _text(path: Path) -> str:
        return path.read_text(encoding="utf-8", errors="replace")

    def test_the_verdicts_are_reviewed(self):
        for ghsa in self.VERDICTS:
            self.assertIn(ghsa, ca.REVIEWED)

    def test_lvgl_is_pinned_at_the_releases_the_verdicts_were_read_at(self):
        doc = json.loads(ca.SBOM.read_text(encoding="utf-8"))
        pins = {c.get("version") for c in doc["components"] if c["name"] == "lvgl"}
        self.assertEqual(pins, self.PINS,
                         "an LVGL pin moved: re-read the four verdicts at the new release (9.6.1 "
                         "carries the fixes), then update PINS or remove the entries")

    def test_every_lv_conf_is_the_displays_with_the_parsers_off(self):
        confs = [p for p in self._files((".h",)) if re.fullmatch(r"lv_conf\w*\.h", p.name)]
        self.assertIn(REPO / self.LV_CONF, confs)
        setters = []
        for conf in confs:
            rel = conf.relative_to(REPO).as_posix()
            text = self._text(conf)
            defines = self.DEFINE.findall(re.sub(r"/\*.*?\*/", " ", text, flags=re.S))
            for name, value in defines:
                if self.KEY.fullmatch(name):
                    self.assertEqual(value, "0", f"{rel} sets {name} to {value or 'defined'}")
            if set(self.OFF) <= {name for name, _ in defines}:
                setters.append(rel)
            else:
                # Not a configuration of its own: the display's, with one key changed.
                self.assertRegex(text, r'#include\s+"(?:\.\./)*' + re.escape(self.LV_CONF) + '"',
                                 f"{rel} neither switches the three parsers off nor includes "
                                 f"the display's lv_conf.h")
        self.assertIn(self.LV_CONF, setters)

    def test_no_build_input_names_a_key_the_verdicts_rest_on(self):
        seen = 0
        for path in self._files(self.BUILD_INPUTS):
            rel = path.relative_to(REPO).as_posix()
            if rel == self.CHECKER:
                continue
            seen += 1
            hit = self.KEY.search(self._text(path))
            if hit:
                self.fail(f"{rel} names {hit.group(0)}: lv_conf.h is where LVGL's file parsers "
                          f"are switched, and off")
        self.assertGreater(seen, 50)

    def test_no_source_hands_lvgl_a_file(self):
        seen = 0
        for path in self._files(self.SOURCES):
            seen += 1
            text = self._text(path)
            hit = self.FILE_CALL.search(text)
            if hit:
                line = text.count("\n", 0, hit.start()) + 1
                self.fail(f"{path.relative_to(REPO).as_posix()}:{line} names {hit.group(0)}: a "
                          f"file is about to reach LVGL, which reopens the four verdicts")
        self.assertGreater(seen, 1000)

    def test_the_guards_see_what_they_are_for(self):
        for line in ('lv_font_t* f = lv_font_load("S:/face.bin");',
                     "font = lv_binfont_create(path);",
                     "lv_binfont_create_from_buffer (buf, len);",
                     "lv_obj_t* g = lv_gif_create(parent);",
                     "lv_gif_set_src(g, &clip);",
                     "lv_fs_drv_register(&drv);",
                     "if (lv_fs_open(&f, path, LV_FS_MODE_RD) != LV_FS_RES_OK) return;"):
            self.assertIsNotNone(self.FILE_CALL.search(line), line)
        for line in ("lv_obj_t* qr = lv_qrcode_create(parent);",
                     "lv_obj_set_style_text_font(l, &lv_font_montserrat_14, 0);",
                     "lv_font_t const* lv_font_default(void);",
                     "lv_fs_res_t res;  // a type is not a call",
                     "my_lv_fs_open(&f);"):
            self.assertIsNone(self.FILE_CALL.search(line), line)
        for text in ("    -DLV_USE_GIF=1", "-D LV_USE_FS_STDIO=1", "build_flags = -DLV_CONF_SKIP",
                     '-DLV_CONF_PATH="alt/lv_conf.h"', "#define LV_BIN_DECODER_RAM_LOAD 1",
                     'env.Append(CPPDEFINES=[("LV_USE_FS_ARDUINO_SD", 1)])'):
            self.assertIsNotNone(self.KEY.search(text), text)
        for text in ("    -DLV_CONF_INCLUDE_SIMPLE", "-DLV_USE_QRCODE=1", "LV_USE_FSX", "MY_LV_USE_GIF_X"):
            self.assertIsNone(self.KEY.search(text), text)

    def test_both_native_lvgl_scripts_run_the_checker(self):
        checker = _load("check_lvgl_file_parsers", self.CHECKER)
        self.assertEqual(set(checker.KEYS), set(self.OFF))
        self.assertEqual(Path(checker.LV_CONF), REPO / self.LV_CONF)
        workflow = self._text(REPO / ".github/workflows/canary-local.yml")
        run = re.compile(r'^python3 "\$HERE/check_lvgl_file_parsers\.py" "\$LVGL" "\$OUT/[\w/]+" '
                         r'--flags "\$LVGL_FLAGS"$', re.M)
        for script, configs in self.SCRIPTS.items():
            text = self._text(REPO / script)
            self.assertEqual(len(run.findall(text)), configs, script)
            self.assertIn('python3 "$HERE/check_lvgl_file_parsers.py" --self-test\n', text, script)
            self.assertRegex(workflow, r"(?m)^\s+run: bash " + re.escape(script) + r"$")


if __name__ == "__main__":
    unittest.main()
