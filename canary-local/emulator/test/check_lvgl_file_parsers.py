#!/usr/bin/env python3
"""check_lvgl_file_parsers.py — no file reaches LVGL: the library's half.

scripts/check_firmware_advisories.py records four LVGL advisories as reviewed
(the binary font loader, the GIF decoder, .bin image files read into RAM,
memory-mapped files). Their verdicts say that no file reaches LVGL on a
Canary display. This repository's half of that is a unit test
(LvglFileParserVerdicts in scripts/tests/test_check_firmware_advisories.py:
lv_conf.h's keys, the build flags, no source that opens a file). This script
is the library's half, read from a checkout of a release the display pins and
from the objects that release compiles to with the display's lv_conf.h
(glass_turn.sh builds them from LVGL 8.4, glass_turn_lvgl9.sh from 9.5, in
canary-local.yml):

  * the release reads each key lv_conf.h switches off by name
    (`#ifndef <KEY>` in src/lv_conf_internal.h, so the value in lv_conf.h is
    the one used and a misspelled key cannot pass for a setting);
  * no source under a `gif` or an `fsdrv` directory of the release compiles
    to an object with a symbol: the GIF decoder and every filesystem driver,
    the memory-mapped one included, are in no image. A C source is read from
    the objects handed in; any other (the Arduino drivers are C++) is
    compiled here with the same flags;
  * lv_fs_drv_register() is defined once and referenced by no compiled
    object, and named by no other source: nothing in the library registers a
    filesystem driver, so with no display source doing it either no file can
    be opened at all;
  * the binary font loader's entry point (lv_font_load() in LVGL 8,
    lv_binfont_create() in LVGL 9) is defined once and referenced by no other
    compiled object: only an application's call runs the loader.

Exit 0 when all of it holds, 1 naming each fact that does not, 2 when the
checkout or the objects cannot be read.

  python3 check_lvgl_file_parsers.py <lvgl-checkout> <object-dir> --flags "<cc flags>"
  python3 check_lvgl_file_parsers.py --self-test     # proves each fact can fail

<object-dir> holds one object per C source, named as the two scripts name
them (the path under the checkout with `/` and `.` turned to `_`, plus
`.o`). --self-test compiles a stand-in checkout in a temporary directory,
requires that it passes with every parser off, and that each of a set of
drifts (the GIF decoder on, a driver on, a C++ driver on, library code that
registers a driver or calls the loader, a key the release does not read, a
release with no gif sources, a loader that is gone) fails naming its fact.
"""

from __future__ import annotations

import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.normpath(os.path.join(HERE, "..", "..", ".."))
LV_CONF = os.path.join(REPO, "firmware", "projects", "canary-display", "include", "lv_conf.h")

# The keys lv_conf.h switches off by name, and the first major that reads each.
KEYS = {"LV_USE_GIF": 8, "LV_BIN_DECODER_RAM_LOAD": 9, "LV_USE_FS_MEMFS": 9}
# A directory of the release whose sources must compile to nothing, with the
# fewest sources it holds in either release (so a renamed directory fails
# instead of passing on nothing).
PARSER_DIRS = {"gif": 1, "fsdrv": 3}
REGISTER = "lv_fs_drv_register"
LOADER = {8: "lv_font_load", 9: "lv_binfont_create"}
C_EXT = ".c"
OTHER_EXT = (".cpp", ".cc", ".cxx", ".S", ".s")


class Missing(Exception):
    """The checkout or the objects cannot be read (exit 2)."""


def read(path: str) -> str:
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError as e:
        raise Missing(f"cannot read {path}: {e.strerror}") from e


def release(lvgl: str) -> tuple[int, str]:
    """(major, 'M.m.p'): lv_version.h in LVGL 9, lvgl.h in LVGL 8."""
    for name in ("lv_version.h", "lvgl.h"):
        path = os.path.join(lvgl, name)
        if not os.path.isfile(path):
            continue
        parts = [re.search(r"#define\s+LVGL_VERSION_" + p + r"\s+(\d+)", read(path))
                 for p in ("MAJOR", "MINOR", "PATCH")]
        if all(parts):
            return int(parts[0].group(1)), ".".join(m.group(1) for m in parts)
    raise Missing(f"{lvgl} names no LVGL_VERSION_MAJOR/MINOR/PATCH (lv_version.h, lvgl.h)")


def conf_keys(lv_conf_path: str) -> dict[str, str]:
    """Every `#define KEY value` of a KEYS name in lv_conf.h."""
    text = re.sub(r"/\*.*?\*/", " ", read(lv_conf_path), flags=re.S)
    found = {}
    for m in re.finditer(r"^[ \t]*#[ \t]*define[ \t]+(\w+)[ \t]+(\S+)", text, flags=re.M):
        if m.group(1) in KEYS:
            found[m.group(1)] = m.group(2)
    return found


def object_name(rel: str) -> str:
    return rel.replace("/", "_").replace(".", "_") + ".o"


def symbols(obj: str) -> tuple[set[str], set[str]]:
    """(defined, undefined) symbol names of one object."""
    try:
        out = subprocess.run(["nm", "-P", obj], check=True, capture_output=True, text=True).stdout
    except (OSError, subprocess.CalledProcessError) as e:
        raise Missing(f"nm cannot read {obj}: {getattr(e, 'stderr', '') or e}") from e
    defined, undefined = set(), set()
    for line in out.splitlines():
        fields = line.split()
        if len(fields) < 2:
            continue
        (undefined if fields[1] in ("U", "w", "v") else defined).add(fields[0])
    return defined, undefined


def compile_here(src: str, flags: list[str], tmp: str) -> str:
    """Compile a non-C source of the release with the build's flags."""
    cxx = not src.endswith((".S", ".s"))
    cmd = ["g++" if cxx else "gcc"]
    cmd += [("-std=gnu++17" if cxx else f) if f.startswith("-std=") else f for f in flags]
    obj = os.path.join(tmp, object_name(os.path.basename(src)) + f".{len(os.listdir(tmp))}.o")
    done = subprocess.run(cmd + ["-c", src, "-o", obj], capture_output=True, text=True)
    if done.returncode != 0:
        raise Missing(f"cannot compile {src} with the build's flags:\n{done.stderr.strip()}")
    return obj


def check(lvgl: str, objdir: str, flags: list[str], lv_conf_path: str = LV_CONF) -> tuple[list[str], str]:
    """(every fact that does not hold, one line each; a summary when all do)."""
    problems: list[str] = []
    major, version = release(lvgl)
    if major not in LOADER:
        raise Missing(f"{lvgl} is LVGL {version}; this reads LVGL 8 and 9 (name the loader of {major})")

    # The release reads the keys lv_conf.h sets, and lv_conf.h sets them to 0.
    internal = read(os.path.join(lvgl, "src", "lv_conf_internal.h"))
    conf = conf_keys(lv_conf_path)
    for key, since in KEYS.items():
        if conf.get(key) != "0":
            problems.append(f"{key}: lv_conf.h sets it to {conf.get(key, 'nothing')!r}, not 0")
        if major >= since and not re.search(r"^[ \t]*#[ \t]*ifndef[ \t]+" + key + r"[ \t]*$",
                                            internal, flags=re.M):
            problems.append(f"{key}: LVGL {version}'s lv_conf_internal.h has no `#ifndef {key}`, so "
                            f"the release does not read the key lv_conf.h switches off")

    src_root = os.path.join(lvgl, "src")
    c_sources, other_sources = [], []
    for base, _dirs, files in os.walk(src_root):
        for name in files:
            rel = os.path.relpath(os.path.join(base, name), lvgl).replace(os.sep, "/")
            if name.endswith(C_EXT):
                c_sources.append(rel)
            elif name.endswith(OTHER_EXT):
                other_sources.append(rel)
    if not c_sources:
        raise Missing(f"{src_root} holds no C source")

    def parser_dir(rel: str) -> str | None:
        return next((d for d in rel.split("/")[:-1] if d in PARSER_DIRS), None)

    defined_by: dict[str, list[str]] = {}
    referenced_by: dict[str, list[str]] = {}
    counts = dict.fromkeys(PARSER_DIRS, 0)
    tmp = tempfile.mkdtemp(prefix="lvgl_file_parsers_")
    try:
        compiled = [(rel, os.path.join(objdir, object_name(rel))) for rel in sorted(c_sources)]
        for rel in sorted(other_sources):
            if parser_dir(rel):
                compiled.append((rel, compile_here(os.path.join(lvgl, rel), flags, tmp)))
            elif re.search(r"\b" + REGISTER + r"\b", read(os.path.join(lvgl, rel))):
                problems.append(f"{REGISTER}: {rel} names it, and this does not compile that source")
        for rel, obj in compiled:
            if not os.path.isfile(obj):
                raise Missing(f"no object for {rel} in {objdir} (expected {os.path.basename(obj)})")
            defined, undefined = symbols(obj)
            where = parser_dir(rel)
            if where:
                counts[where] += 1
                if defined:
                    problems.append(f"{where}: {rel} compiles to code with this lv_conf.h "
                                    f"({', '.join(sorted(defined)[:4])}"
                                    f"{', ...' if len(defined) > 4 else ''})")
            for name in (REGISTER, LOADER[major]):
                if name in defined:
                    defined_by.setdefault(name, []).append(rel)
                if name in undefined:
                    referenced_by.setdefault(name, []).append(rel)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    for where, least in PARSER_DIRS.items():
        if counts[where] < least:
            problems.append(f"{where}: LVGL {version} has {counts[where]} source(s) under a `{where}` "
                            f"directory, fewer than {least}: the release moved them; find where")
    for name, what in ((REGISTER, "registers a filesystem driver"),
                       (LOADER[major], "calls the binary font loader")):
        makers = defined_by.get(name, [])
        if len(makers) != 1:
            problems.append(f"{name}: defined by {len(makers)} object(s) {makers}, not one: the "
                            f"release renamed or moved it; re-read what {what}")
        for rel in referenced_by.get(name, []):
            problems.append(f"{name}: {rel} {what} with this lv_conf.h")

    summary = (f"LVGL {version} with {objdir}: {counts['gif']} gif and {counts['fsdrv']} "
               f"filesystem-driver sources compile to nothing, nothing registers a driver and "
               f"nothing calls {LOADER[major]}()")
    return problems, summary


# ── --self-test ──────────────────────────────────────────────────────────

_STAND_IN = {
    "lv_version.h": ("#define LVGL_VERSION_MAJOR 9\n#define LVGL_VERSION_MINOR 5\n"
                     "#define LVGL_VERSION_PATCH 0\n"),
    "lvgl.h": '#include "lv_version.h"\n#include "src/lv_conf_internal.h"\n',
    "src/lv_conf_internal.h": (
        '#include "lv_conf.h"\n'
        + "".join(f"#ifndef {k}\n    #define {k} 0\n#endif\n"
                  for k in (*KEYS, "LV_USE_FS_STDIO", "LV_USE_FS_ARDUINO_SD", "LV_USE_XML"))),
    "src/misc/lv_fs.c": ('#include "../../lvgl.h"\nvoid lv_fs_drv_register(void * drv) { (void)drv; }\n'
                         "int lv_fs_open(const char * path) { return path == 0; }\n"),
    "src/font/lv_binfont_loader.c": ('#include "../../lvgl.h"\nint lv_fs_open(const char * path);\n'
                                     "void * lv_binfont_create(const char * path) "
                                     "{ return lv_fs_open(path) ? 0 : (void *)path; }\n"),
    "src/libs/gif/gifdec.c": ('#include "../../../lvgl.h"\n#if LV_USE_GIF\n'
                              "int gd_open_gif(const char * path) { return path != 0; }\n#endif\n"),
    "src/libs/gif/lv_gif.c": ('#include "../../../lvgl.h"\n#if LV_USE_GIF\n'
                              "int gd_open_gif(const char * path);\n"
                              "int lv_gif_set_src(const char * path) { return gd_open_gif(path); }\n"
                              "#endif\n"),
    "src/libs/fsdrv/lv_fs_stdio.c": ('#include "../../../lvgl.h"\n#if LV_USE_FS_STDIO\n'
                                     "void lv_fs_drv_register(void * drv);\n"
                                     "void lv_fs_stdio_init(void) { lv_fs_drv_register(0); }\n#endif\n"),
    "src/libs/fsdrv/lv_fs_memfs.c": ('#include "../../../lvgl.h"\n#if LV_USE_FS_MEMFS\n'
                                     "void lv_fs_drv_register(void * drv);\n"
                                     "void lv_fs_memfs_init(void) { lv_fs_drv_register(0); }\n#endif\n"),
    "src/libs/fsdrv/lv_fs_posix.c": '#include "../../../lvgl.h"\n',
    "src/libs/fsdrv/lv_fs_arduino_sd.cpp": ('#include "../../../lvgl.h"\n#if LV_USE_FS_ARDUINO_SD\n'
                                            'extern "C" void lv_fs_drv_register(void * drv);\n'
                                            'extern "C" void lv_fs_arduino_sd_init(void) '
                                            "{ lv_fs_drv_register(0); }\n#endif\n"),
    "src/others/xml/lv_xml.c": ('#include "../../../lvgl.h"\n#if LV_USE_XML\n'
                                "void * lv_binfont_create(const char * path);\n"
                                'void * lv_xml_font(void) { return lv_binfont_create("A:f.bin"); }\n'
                                "#endif\n"),
}
_CONF_OFF = "".join(f"#define {k} 0\n" for k in KEYS)


def _build(root: str, conf: str, extra: dict[str, str] | None = None,
           drop: tuple[str, ...] = ()) -> tuple[str, str, list[str], str]:
    """Write the stand-in release and its lv_conf.h, compile its C sources as
    the scripts do, and return (checkout, objdir, flags, lv_conf path)."""
    lvgl, objs, inc = (os.path.join(root, d) for d in ("lvgl", "objs", "include"))
    files = {k: v for k, v in {**_STAND_IN, **(extra or {})}.items() if k not in drop}
    for rel, text in files.items():
        path = os.path.join(lvgl, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)
    os.makedirs(objs)
    os.makedirs(inc)
    lv_conf = os.path.join(inc, "lv_conf.h")
    with open(lv_conf, "w", encoding="utf-8") as f:
        f.write(conf)
    flags = ["-std=gnu11", "-O1", "-w", "-I", inc, "-I", lvgl]
    for rel in files:
        if rel.endswith(C_EXT):
            subprocess.run(["gcc", *flags, "-c", os.path.join(lvgl, rel), "-o",
                            os.path.join(objs, object_name(rel))], check=True)
    return lvgl, objs, flags, lv_conf


def self_test() -> int:
    on = "#define {} 1\n".format
    caller = ('#include "../../lvgl.h"\nvoid * lv_binfont_create(const char * path);\n'
              'void * lv_theme_font(void) { return lv_binfont_create("A:f.bin"); }\n')
    registrar = ('#include "../../lvgl.h"\nvoid lv_fs_drv_register(void * drv);\n'
                 "void lv_core_fs(void) { lv_fs_drv_register(0); }\n")
    internal = _STAND_IN["src/lv_conf_internal.h"]
    # (what drifted, lv_conf.h, sources added or replaced, sources dropped, the fact it must name)
    drifts = [
        ("the GIF decoder on", _CONF_OFF.replace("LV_USE_GIF 0", "LV_USE_GIF 1"), {}, (), "gif:"),
        ("the memory-mapped driver on",
         _CONF_OFF.replace("LV_USE_FS_MEMFS 0", "LV_USE_FS_MEMFS 1"), {}, (), "fsdrv:"),
        ("a driver lv_conf.h never named on", _CONF_OFF + on("LV_USE_FS_STDIO"), {}, (),
         f"{REGISTER}: src/libs/fsdrv/lv_fs_stdio.c"),
        ("a C++ driver on", _CONF_OFF + on("LV_USE_FS_ARDUINO_SD"), {}, (),
         "fsdrv: src/libs/fsdrv/lv_fs_arduino_sd.cpp"),
        ("library code that registers a driver", _CONF_OFF, {"src/core/lv_core_fs.c": registrar}, (),
         f"{REGISTER}: src/core/lv_core_fs.c"),
        ("a C++ source outside fsdrv that names the registration", _CONF_OFF,
         {"src/drivers/lv_drv.cpp": "// lv_fs_drv_register(&drv);\n"}, (),
         f"{REGISTER}: src/drivers/lv_drv.cpp"),
        ("library code that calls the loader", _CONF_OFF, {"src/themes/lv_theme_font.c": caller}, (),
         "lv_binfont_create: src/themes/lv_theme_font.c"),
        ("an optional module that calls the loader, on", _CONF_OFF + on("LV_USE_XML"), {}, (),
         "lv_binfont_create: src/others/xml/lv_xml.c"),
        ("a key the release does not read", _CONF_OFF,
         {"src/lv_conf_internal.h": internal.replace("#ifndef LV_BIN_DECODER_RAM_LOAD",
                                                     "#ifndef LV_BIN_DECODER_LOAD_TO_RAM")}, (),
         "LV_BIN_DECODER_RAM_LOAD: LVGL 9.5.0's lv_conf_internal.h has no"),
        ("a key lv_conf.h no longer sets", _CONF_OFF.replace("#define LV_USE_FS_MEMFS 0\n", ""), {}, (),
         "LV_USE_FS_MEMFS: lv_conf.h sets it to 'nothing'"),
        ("a release with no gif sources", _CONF_OFF, {},
         ("src/libs/gif/gifdec.c", "src/libs/gif/lv_gif.c"), "gif: LVGL 9.5.0 has 0 source(s)"),
        ("a loader that is gone", _CONF_OFF, {}, ("src/font/lv_binfont_loader.c",),
         "lv_binfont_create: defined by 0 object(s)"),
    ]
    failures = 0
    with tempfile.TemporaryDirectory() as root:
        clean = _build(os.path.join(root, "clean"), _CONF_OFF)
        problems, _ = check(*clean)
        if problems:
            failures += 1
            print("  self-test FAIL: the stand-in release with every parser off does not pass:\n    "
                  + "\n    ".join(problems))
        for n, (what, conf, extra, drop, names) in enumerate(drifts):
            got, _ = check(*_build(os.path.join(root, f"drift{n}"), conf, extra, drop))
            if not any(p.startswith(names) for p in got):
                failures += 1
                print(f"  self-test FAIL: {what} passed (or was not named `{names}`): {got}")
        # LVGL 8 names its loader lv_font_load and reads only LV_USE_GIF.
        v8 = {"lv_version.h": "", "lvgl.h": ("#define LVGL_VERSION_MAJOR 8\n#define LVGL_VERSION_MINOR 4\n"
                                             "#define LVGL_VERSION_PATCH 0\n"
                                             '#include "src/lv_conf_internal.h"\n'),
              "src/lv_conf_internal.h": ('#include "lv_conf.h"\n#ifndef LV_USE_GIF\n'
                                         "    #define LV_USE_GIF 0\n#endif\n"
                                         "#ifndef LV_USE_FS_STDIO\n    #define LV_USE_FS_STDIO 0\n#endif\n"),
              "src/font/lv_font_loader.c": ('#include "../../lvgl.h"\nint lv_fs_open(const char * path);\n'
                                            "void * lv_font_load(const char * path) "
                                            "{ return lv_fs_open(path) ? 0 : (void *)path; }\n")}
        gone = ("src/font/lv_binfont_loader.c", "src/others/xml/lv_xml.c",
                "src/libs/fsdrv/lv_fs_arduino_sd.cpp")
        problems, summary = check(*_build(os.path.join(root, "v8"), _CONF_OFF, v8, gone))
        if problems or "lv_font_load()" not in summary or "LVGL 8.4.0" not in summary:
            failures += 1
            print(f"  self-test FAIL: the LVGL 8 stand-in does not pass as 8.4.0: {problems} {summary}")
        # The same release and flags with no objects: unreadable, never a pass
        # and never a finding about the library.
        try:
            check(clean[0], os.path.join(root, "nowhere"), clean[2], clean[3])
        except Missing as e:
            if "no object for" not in str(e):
                failures += 1
                print(f"  self-test FAIL: a missing object directory was reported as: {e}")
        else:
            failures += 1
            print("  self-test FAIL: a missing object directory passed")
    if failures:
        print(f"check_lvgl_file_parsers self-test: {failures} FAILED")
        return 1
    print(f"check_lvgl_file_parsers self-test: the stand-in releases pass with every parser off, "
          f"{len(drifts)} drifts and a missing object directory fail")
    return 0


def main(argv: list[str]) -> int:
    if argv[1:] == ["--self-test"]:
        return self_test()
    if len(argv) != 5 or argv[3] != "--flags":
        print(__doc__.split("\n\n")[0], file=sys.stderr)
        print('usage: check_lvgl_file_parsers.py <lvgl-checkout> <object-dir> --flags "<cc flags>"'
              " | --self-test", file=sys.stderr)
        return 2
    try:
        problems, summary = check(argv[1], argv[2], shlex.split(argv[4]))
    except Missing as e:
        print(f"check_lvgl_file_parsers: {e}", file=sys.stderr)
        return 2
    if problems:
        print("check_lvgl_file_parsers: a file can reach LVGL, or this can no longer tell "
              "(scripts/check_firmware_advisories.py's LVGL verdicts rest on each line):")
        for p in problems:
            print(f"  {p}")
        return 1
    print(f"check_lvgl_file_parsers: {summary}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
