#!/usr/bin/env bash
set -euo pipefail
#
# Source rules for the CSI library and the event log built on it: the canary's
# lib/securacv_csi stays a thin adapter, the event-log line has one builder and
# one owner file, and the four order checks at the end hold. Each rule says
# below what it holds and why.
#
# The canary-wap sketch's copies of the library are sketch_copies.py's job.
#
# Run from the repo root:
#   firmware/scripts/check_csi_rules.sh

CANONICAL="firmware/common/csi/src"
STAGED="firmware/projects/canary-wap/arduino/canary_wap"

if [ ! -d "$CANONICAL" ]; then
    echo "::error::Canonical CSI source dir not found: $CANONICAL"
    exit 1
fi

drift=0

# ── One CSI HAL: the canary product's lib/securacv_csi is an adapter ──
# firmware/canary/lib/securacv_csi/src/securacv_csi.cpp used to be a second
# copy of csi_hal.cpp + csi_features.cpp (~1150 lines), kept equal to the
# canonical by hand — the September 2026 pass did exactly that (roadmap 22).
# It is now a thin csi:: adapter over csi_hal::, and the canonical two files
# are compiled into the canary build by platformio.ini's build_src_filter.
# Five guards keep it that way:
#
#   1. Body divergence, name-based. No function the canonical HAL or
#      extractor DEFINES may also be defined in the adapter, unless
#      securacv_csi.h declares that name (init/start/stop/... exist in both
#      the csi:: and csi_hal:: namespaces by design). This reads
#      definition-shaped lines with grep — it does not parse C++ — so a
#      body hidden behind a macro or a lambda, or a copy of a body under a
#      NEW name, gets past it. The line budget (3) is the backstop for the
#      renamed copy; a copy under the canonical name also fails to link in
#      firmware/tests_host/test_csi_hal_adapter.cpp, which links the adapter
#      beside the canonical objects on the host; and for a second callback
#      registration the backstop is the canary CI build itself (two
#      esp_wifi_set_csi_rx_cb registrations crash at boot).
#   2. The adapter may not call the esp_wifi CSI driver itself — the one
#      registration in the image is csi_hal.cpp's.
#   3. A line budget. The adapter was $ADAPTER_LINES_AT_WRITING lines when
#      this guard was written; past $ADAPTER_LINE_BUDGET it fails, so a body
#      cannot creep back one helper at a time.
#   4. securacv_csi.h must include csi_types.h and must not re-declare its
#      contract (csi_features_t / csi_config_t / csi_stats_t / csi_cap_t or
#      the CSI_* constants). One typedef in the build is what lets main.cpp
#      and the module bridge share the struct without a cast dance.
#   5. platformio.ini must name csi_hal.cpp and csi_features.cpp in its
#      build_src_filter — the adapter links against nothing otherwise, and
#      the failure would be an undefined reference long after compile.

ADAPTER_DIR="firmware/canary/lib/securacv_csi/src"
ADAPTER_CPP="$ADAPTER_DIR/securacv_csi.cpp"
ADAPTER_H="$ADAPTER_DIR/securacv_csi.h"
ADAPTER_LINES_AT_WRITING=76
ADAPTER_LINE_BUDGET=120
CANARY_INI="firmware/canary/platformio.ini"

# Names of the functions a C++ file DEFINES (not merely declares): lines of
# the form `[qualifiers] type name(args...` that are not prototypes (`);`),
# control statements, assignments, member calls or preprocessor lines.
# Matches the flat one-definition-per-line style both files use — see the
# limits above.
defined_function_names() {
    sed -E 's/^[[:space:]]+//' "$@" \
    | grep -vE '^(//|/\*|\*|#|\})' \
    | grep -E '^[A-Za-z_][A-Za-z0-9_:<>,*& ]*[ *&][A-Za-z_][A-Za-z0-9_]*[[:space:]]*\(' \
    | grep -vE '\)[[:space:]]*(const)?[[:space:]]*;[[:space:]]*$' \
    | grep -vE '^(return|else|if|for|while|switch|case|do|goto|using|typedef|extern|namespace)\b' \
    | sed -E 's/^([^(=]*[ *&])([A-Za-z_][A-Za-z0-9_]*)[[:space:]]*\(.*$/\2/' \
    | grep -E '^[A-Za-z_][A-Za-z0-9_]*$' \
    | sort -u
}

# Names a header DECLARES (prototype lines ending in `);`).
declared_function_names() {
    sed -E 's/^[[:space:]]+//' "$@" \
    | grep -E '^[A-Za-z_][A-Za-z0-9_:<>,*& ]*[ *&][A-Za-z_][A-Za-z0-9_]*[[:space:]]*\(.*\)[[:space:]]*;[[:space:]]*$' \
    | sed -E 's/^([^(=]*[ *&])([A-Za-z_][A-Za-z0-9_]*)[[:space:]]*\(.*$/\2/' \
    | grep -E '^[A-Za-z_][A-Za-z0-9_]*$' \
    | sort -u
}

if [ -f "$ADAPTER_CPP" ]; then
    # 1. Body divergence.
    canonical_defs=$(defined_function_names "$CANONICAL/csi_hal.cpp" "$CANONICAL/csi_features.cpp")
    adapter_defs=$(defined_function_names "$ADAPTER_CPP")
    header_decls=$(declared_function_names "$ADAPTER_H")
    shared=$(comm -12 <(echo "$canonical_defs") <(echo "$adapter_defs"))
    offending=$(comm -23 <(echo "$shared") <(echo "$header_decls") | sed '/^$/d')
    if [ -n "$offending" ]; then
        echo "::error::$ADAPTER_CPP defines functions the canonical CSI HAL/extractor also defines:"
        echo "$offending" | sed 's/^/           /'
        echo "         The adapter delegates to csi_hal:: — it must not carry a copy of a body."
        drift=1
    fi

    # 2. No direct driver calls in the adapter.
    if sed -E 's/^[[:space:]]+//' "$ADAPTER_CPP" | grep -vE '^(//|/\*|\*)' \
         | grep -nE 'esp_wifi_set_csi[a-z_]*[[:space:]]*\(' ; then
        echo "::error::$ADAPTER_CPP calls the esp_wifi CSI driver directly."
        echo "         The only registration in the image is csi_hal.cpp's; a second one crashes at boot."
        drift=1
    fi

    # 3. Line budget.
    adapter_lines=$(wc -l < "$ADAPTER_CPP")
    if [ "$adapter_lines" -gt "$ADAPTER_LINE_BUDGET" ]; then
        echo "::error::$ADAPTER_CPP is $adapter_lines lines; the adapter budget is $ADAPTER_LINE_BUDGET."
        echo "         New CSI behavior belongs in $CANONICAL (both products get it), not in the adapter."
        drift=1
    fi

    # 4. The header consumes the canonical contract instead of restating it.
    if ! grep -qE '^[[:space:]]*#[[:space:]]*include[[:space:]]+["<]csi_types\.h[">]' "$ADAPTER_H"; then
        echo "::error::$ADAPTER_H must #include csi_types.h — it is the one csi_features_t in the build."
        drift=1
    fi
    if grep -nE '^[[:space:]]*\}[[:space:]]*(csi_features_t|csi_config_t|csi_stats_t|csi_cap_t)[[:space:]]*;|^[[:space:]]*#[[:space:]]*define[[:space:]]+(CSI_FEATURE_DIM|CSI_MAX_SUBCARRIERS|CSI_WINDOW_MS|CSI_RSSI_NOISE_FLOOR_DBM|CSI_CONFIG_DEFAULT)\b' "$ADAPTER_H"; then
        echo "::error::$ADAPTER_H re-declares part of the csi_types.h contract (above)."
        drift=1
    fi

    # 5. The canary build compiles the canonical HAL.
    for src in csi_hal.cpp csi_features.cpp; do
        if ! grep -qE "^[[:space:]]*\+<\.\./\.\./common/csi/src/$src>" "$CANARY_INI"; then
            echo "::error::$CANARY_INI build_src_filter does not name ../../common/csi/src/$src."
            echo "         The adapter in $ADAPTER_DIR delegates to it; without it the link fails."
            drift=1
        fi
    done
fi

# ── The SD event log's line format: one builder ──
# Both trees write /EVENTS/today.ndjson and a tool reads either card, so the
# line is built in exactly one place, csi_event_log_line.h (and its staged
# copy): a second snprintf of the record would drift the moment one side
# changed (backlog F37 moved the canary-wap's own copy there).
EVLINE_FMT='\{\\"id\\":%lu,\\"first\\":'
evline_hits=$(grep -rlE "$EVLINE_FMT" firmware --include='*.h' --include='*.cpp' --include='*.ino' \
    | grep -v '/tests_host/' | sort)
evline_want=$(printf '%s\n' "$CANONICAL/csi_event_log_line.h" "$STAGED/csi_event_log_line.h" | sort)
if [ "$evline_hits" != "$evline_want" ]; then
    echo "::error::The event-log line format is built outside csi_event_log_line.h:"
    echo "$evline_hits" | sed 's/^/           /'
    echo "         Call csi_event_log_line::marshal() instead of restating the format."
    drift=1
fi

# ── The event log's owner file: one name, honored by both trees ──
# A canary base binds its /EVENTS log to its witness key with an owner file
# (csi_event_log_line.h kOwnerPath), and replays the log signed with that
# key. The canary-wap writes no owner file, so it must leave a card that has
# one alone. Otherwise its rows land in a canary's log, which the canary
# then signs as its own, and it replays the canary's history as its own.
owner_hits=$(grep -rlF '"/EVENTS/owner"' firmware --include='*.h' --include='*.cpp' --include='*.ino' \
    | grep -v '/tests_host/' | sort)
if [ "$owner_hits" != "$evline_want" ]; then
    echo "::error::The event log's owner path is spelled outside csi_event_log_line.h:"
    echo "$owner_hits" | sed 's/^/           /'
    echo "         Name csi_event_log_line::kOwnerPath instead."
    drift=1
fi
if ! grep -qF 'SD.exists(csi_event_log_line::kOwnerPath)' "$STAGED/csi_event_log.cpp"; then
    echo "::error::$STAGED/csi_event_log.cpp must leave a canary's card alone:"
    echo "         sd_path_ready() refuses the card when SD.exists(csi_event_log_line::kOwnerPath)."
    drift=1
fi

# ── One event-id space on the canary-wap (backlog F46) ──
# The canary's glue is held by check_event_egress_order.py (rule 4). On the
# canary-wap the id floor is restored at boot as boot_floor(<floor>,
# <delivery ceiling>), so it never sits below the one id space and is held
# above csi.evsent. Its events egress (csi_event_egress.cpp, backlog F78)
# runs csi_event_backfill.h's Planner, whose begin() restores the watermark
# with restore() (a ceiling the allocator did not follow is no record) and
# whose walk never sends or credits a card line at or above the allocator's
# next id; check_wap_event_egress.py (rule 5, below) holds the egress to
# handing it that floor and that bound. test_csi_event_backfill.cpp runs the
# planner and test_wap_event_egress.cpp the egress on the host. The two rows
# are read by csi_settings_nvs.cpp's read_event_id_floor_rows() (sweep F150:
# the boot's first read of the namespace, made quietly on a first boot after
# an NVS erase), which test_wap_module_boot.cpp runs.
WAP_INTEG="$STAGED/csi_integration.cpp"
if ! grep -qF 'csi_event_set_event_id_floor(csi_event_id_floor::boot_floor(persisted, delivered));' "$WAP_INTEG" \
   || ! grep -qF 'read_event_id_floor_rows(NVS_KEY_EVENT_ID, csi_mqtt::NVS_KEY_DELIVERED, &persisted, &delivered)' "$WAP_INTEG" \
   || ! grep -qF '*ceiling = (uint32_t)prefs.getULong(ceiling_key, 0);' "$STAGED/csi_settings_nvs.cpp"; then
    echo "::error::$WAP_INTEG must restore the event-id floor as"
    echo "         csi_event_id_floor::boot_floor(persisted, delivered), the delivery ceiling read"
    echo "         from csi_mqtt::NVS_KEY_DELIVERED (backlog F46) by read_event_id_floor_rows()"
    echo "         (csi_settings_nvs.cpp, sweep F150)."
    drift=1
fi

# ── The SD event log backfill's glue (backlog F37) ──
# test_csi_event_backfill.cpp runs the planner against a model. The model
# refuses a live publish while the MQTT offline queue holds records, and
# publishes the tamper bridge before it commits the row; it also hands the
# planner the allocator's id floor and drops the backlog on a broker change.
# Those are the firmware's job (securacv_mqtt.cpp, csi_event_egress.cpp),
# and this check holds the source to them. It also holds the canary's CSI
# boot (rule 8, sweep F93): setup() restores the floor, then the bridge
# registers the modules and runs their boot init once, before the first
# tick (test_csi_module_boot.cpp boots the bridge; main.cpp is CI's to
# compile). Each run it also mutates the source in memory, to prove the
# check bites.
if ! python3 firmware/scripts/check_event_egress_order.py; then
    drift=1
fi

# ── The canary-wap's event egress (backlog F78) ──
# test_wap_event_egress.cpp drives the egress against the real SD event log
# and CSI library, and models what it cannot compile: the commit hook in
# csi_integration.cpp (it only enqueues), the boot order (the egress begins
# after the id floor), the loop task's pump in csi_mqtt.cpp (and nothing
# from the esp_mqtt task). This check holds those sources to the model, and
# the egress to its order rules (live rows wait behind the card and RAM
# backlog, the tamper bridge goes first). Its boot-order rule also holds the
# modules' boot init (sweep F93: once, after register_v1_modules(), before
# the first tick), which test_wap_module_boot.cpp models. It mutates the
# sources in memory each run to prove it bites.
if ! python3 firmware/scripts/check_wap_event_egress.py; then
    drift=1
fi

# ── The chokepoint's commit order (backlog F46) ──
# Every committed csi_event takes its id at commit from csi_event.cpp's one
# allocator, and the id and the commit hooks run under one recursive commit
# lock, so ids reach the hooks in order from the loop task and the NimBLE
# host task alike (test_csi_event_id_space.cpp covers one task; the host
# build compiles the locks out). This check holds the source to that shape,
# and the bundler to committing through it, outside its slot lock. It
# mutates the source in memory each run to prove it bites.
if ! python3 firmware/scripts/check_csi_commit_order.py; then
    drift=1
fi

# ── The canary's bundle tick (sweep F81) ──
# The canary closes CSI bundles on time with csi_bundler_tick(), which its
# main loop runs through securacv_csi_modules_tick() once per pass, outside
# the CSI power and degrade gates; the bridge's feed closes nothing.
# test_csi_modules_integration.cpp plays a stand-in for that loop (no host
# suite compiles main.cpp), so this check holds main.cpp's call to that
# shape. It mutates the source in memory each run to prove it bites.
if ! python3 firmware/scripts/check_csi_bundle_tick.py; then
    drift=1
fi

if [ "$drift" -ne 0 ]; then
    echo ""
    echo "Each error above is a rule about the source: fix the code it names."
    exit 1
fi

echo "The canary CSI adapter is thin; the event-log line has one builder and one owner file; the event egress keeps its order on both devices; the CSI modules run their boot init once, after the floor and before the first tick, on both devices; the chokepoint commits in id order; the canary ticks its bundles."
