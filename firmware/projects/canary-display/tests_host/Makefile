# Host-side unit tests for canary-display modules that have no ESP32/NimBLE
# dependency — the pure wire-format + fleet-model logic behind the direct BLE
# "fleet link" (fleet_beacon.h on the WAP builds the identical layout these
# parse). The canonical include tree (include/) supplies the canary/... paths.
#
# Run:
#   make            # build + run both
#   make clean

CXX      ?= g++
CXXFLAGS ?= -std=c++17 -O2 -Wall -Wextra
INC       = -I ../include

# $(call run_marked,<suite>) runs ./<suite> and holds it to the check
# firmware.yml's old inline steps made: a non-zero exit fails, and so does
# output without the suite's "ALL ... PASSED" line, so a suite that returns 0
# before its last check cannot pass silently. Its output passes through
# tee as the suite writes it, instead of being held until it exits, and
# its exit status comes back through a file, because make's /bin/sh has
# no pipefail. It echoes only the suite's command line, like
# the plain `./suite` lines.
run_marked = @echo "./$(1)"; t=$$(mktemp) || exit 1; \
  { ./$(1); echo $$? > "$$t.rc"; } | tee "$$t"; s=$$(cat "$$t.rc"); \
  grep -q "ALL .* PASSED" "$$t"; m=$$?; rm -f "$$t" "$$t.rc"; \
  [ "$$s" = 0 ] || { echo "$(1): exit $$s" >&2; exit 1; }; \
  [ $$m -eq 0 ] || { echo "$(1): no 'ALL .* PASSED' line in its output" >&2; exit 1; }

# Fleet-link presence beacon parser (canary/net/beacon_parse.h): fp4 hex
# encode, status decode (flags/battery/health/LE chain), and rejection of
# short/oversize/wrong-company/wrong-type/wrong-version blobs.
BEACON_PARSE_BIN = test_beacon_parse
BEACON_PARSE_SRC = test_beacon_parse.cpp

# FleetModel::on_beacon ingest: suffix-match vs pseudo-create, seen_via_ble +
# liveness, stored battery/health/chain, badge-untouched, tamper 60 s dedupe.
# Links the model's non-template piece (classify_event/sev_name).
MODEL_BIN     = test_fleet_beacon_model
MODEL_SOURCES = test_fleet_beacon_model.cpp ../src/fleet/fleet_model.cpp

# Canary Cards firmware builder (canary/fleet/fleet_cards.h): the type-aware
# widget layer the glass renders for canary-sense + canary-pool witnesses.
# Pinned to the schema (docs/standard/CANARY_CARDS.md) and to parity with the
# JS reference renderer (canary-local/assets/canary-cards.js). Pure logic, no
# LVGL. Links fleet_model.cpp too so the pool section can drift-lock its
# threshold events against the real classify_event().
CARDS_BIN     = test_fleet_cards
CARDS_SOURCES = test_fleet_cards.cpp ../src/fleet/fleet_cards.cpp ../src/fleet/fleet_model.cpp

# Mode registry (canary/mode/mode_registry.h): boot-gear resolution (NVS token
# + legacy devmode migration), the capability gate, and the per-mode policy
# invariants (fail-safe to Fleet; every non-fleet gear has an exit + banner).
MODE_BIN = test_mode_registry
MODE_SRC = test_mode_registry.cpp

# Demo storyline (canary/mode/demo_script.h): links the REAL fleet_model.cpp so
# every scripted beat's severity is drift-locked to classify_event(), plus the
# loop-stepping (fires-once-per-lap, wrap-safe) invariants.
DEMO_BIN     = test_demo_script
DEMO_SOURCES = test_demo_script.cpp ../src/fleet/fleet_model.cpp

# Arcade QA core (canary/mode/arcade_logic.h): the seeded every-zone-once
# shuffle (factory-replayable), in-cell target placement, and the pass/fail
# verdict (dead zone / slow zone / stray tap all fail the panel).
ARCADE_BIN = test_arcade_logic
ARCADE_SRC = test_arcade_logic.cpp

# Mic decision core (canary/io/mic_logic.h — the 4.3C): the listening gate
# (off by default, unset pins hard-block, indicator == driver bit) and the
# alarm-cadence detector (smoke T3 / CO T4 need two on-grammar cycles;
# doorbells/speech/stale streaks never alarm).
MIC_BIN = test_mic_logic
MIC_SRC = test_mic_logic.cpp

# Canary Voice acoustic core (canary/hal/voice_score.h): the pure score +
# audio math behind the sound engine — palette completeness, pentatonic
# membership, the frozen IEC alarm grammar, the rise/fall contours, envelope
# de-click, glissando/warble bounds, and the volume model (monotone, night
# silencing, the Tier-1 always-audible floor).
VOICE_BIN = test_voice_score
VOICE_SRC = test_voice_score.cpp

# Acoustic clearance (canary/hal/voice_score.h): no signature reproduces a
# regulated life-safety cadence (ISO 8201 T3 fire / T4 CO) — a status chirp
# must never be confusable with a real alarm — plus the originality invariants
# that back docs/hardware/display_sound_clearance.md.
CLEAR_BIN = test_voice_clearance
CLEAR_SRC = test_voice_clearance.cpp

# PCF8563/PCF85063A RTC core (canary/io/rtc_pcf.h): epoch<->civil inversion vs
# libc, the 7-byte BCD register round-trip, VL/OS "unreliable" rejection, and
# the per-chip seconds-register base (0x02 vs 0x04) — the guard against a
# mis-based read feeding shifted garbage into a signed timestamp. The second TU
# compiles the core WITH RTC_CHIP_PCF85063 to prove the base flips to 0x04.
RTC_BIN = test_rtc_pcf
RTC_SRC = test_rtc_pcf.cpp
RTC85063_BIN = test_rtc_pcf85063
RTC85063_SRC = test_rtc_pcf85063.cpp

# Bedside models (canary/care/lantern.h, canary/care/ambient_life.h,
# canary/io/boot_button.h): the Nightstand 7 wave's pure logic — the honest
# night light (window timeout, the attention veto that takes the glass back
# and does NOT resume, the opt-in auto schedule), the rationed organic
# check-ins (cadence bounds, the idle/lit gate, per-device determinism), and
# the BOOT-button short/double/long grammar.
BEDSIDE_BIN = test_bedside_models
BEDSIDE_SRC = test_bedside_models.cpp

# Nightlight companion visits (canary/care/nightlight.h): the allowed gate
# (a visit can't begin over an alarm and ends the moment one arrives), the
# hour->theater mapping, night = still + sparse (Moonwatch only), the
# clockless fallback, determinism, and the no-severity-words caption rule.
NIGHTLIGHT_BIN = test_nightlight
NIGHTLIGHT_SRC = test_nightlight.cpp

# Gravity-settled orientation (canary/io/orientation.h): settled-only
# commits (shakes/carries have no opinion), flat/diagonal keep the last
# orientation, dwell + cooldown, all four orientations.
ORIENT_BIN = test_orientation
ORIENT_SRC = test_orientation.cpp

# AMOLED 2.41 PWR key (canary/io/pwr_key.h): the resting level is learned,
# never assumed, so a key whose line rests LOW cannot power a working glass
# off; a mislearn costs a dead key for STUCK_MS, never a power-off.
PWRKEY_BIN = test_pwr_key
PWRKEY_SRC = test_pwr_key.cpp

# Display settings geometry (canary/glass_settings.h): the 7"/dash orientation
# helpers (logical dims, the touch un-rotation round-tripped against the turn
# the glass draws — LVGL 9's lv_display_rotate_area and LVGL 8's
# draw_buf_rotate, quoted, which agree — the LVGL 9 pointer feed inverted
# against LVGL's own indev rotation) and the rendered brightness scrim
# (clamp + the monotone opacity curve), and the Orientation page's saved/worn
# rule (canary/ui/orientation_page.h, F245: the check, the root row and the
# footer follow the turn worn). Pure inline logic — no LVGL, no board.
DISPSET_BIN = test_display_settings
DISPSET_SRC = test_display_settings.cpp
DISPSET_HDR = ../include/canary/glass_settings.h \
  ../include/canary/ui/orientation_page.h

.PHONY: all run clean
all: run

$(BEACON_PARSE_BIN): $(BEACON_PARSE_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(BEACON_PARSE_SRC)

$(MODEL_BIN): $(MODEL_SOURCES)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(MODEL_SOURCES)

$(CARDS_BIN): $(CARDS_SOURCES)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(CARDS_SOURCES)

$(MODE_BIN): $(MODE_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(MODE_SRC)

$(DEMO_BIN): $(DEMO_SOURCES)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(DEMO_SOURCES)

$(ARCADE_BIN): $(ARCADE_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(ARCADE_SRC)

$(MIC_BIN): $(MIC_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(MIC_SRC)

$(VOICE_BIN): $(VOICE_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(VOICE_SRC)

$(CLEAR_BIN): $(CLEAR_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(CLEAR_SRC)

$(RTC_BIN): $(RTC_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(RTC_SRC)

$(RTC85063_BIN): $(RTC85063_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(RTC85063_SRC)

$(BEDSIDE_BIN): $(BEDSIDE_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(BEDSIDE_SRC)

$(NIGHTLIGHT_BIN): $(NIGHTLIGHT_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(NIGHTLIGHT_SRC)

$(ORIENT_BIN): $(ORIENT_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(ORIENT_SRC)

$(PWRKEY_BIN): $(PWRKEY_SRC) ../include/canary/io/pwr_key.h
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(PWRKEY_SRC)

$(DISPSET_BIN): $(DISPSET_SRC) $(DISPSET_HDR)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(DISPSET_SRC)

# Clock-face ring (canary/ui/clock_styles.h): the shared 12-hour conversion
# (0 -> 12 AM, 12 -> 12 PM), wrap-safe style stepping, the segment-geometry
# table, and the glyph-range guard on every caption. Pure header, no LVGL.
CLOCKSTYLE_BIN = test_clock_styles
CLOCKSTYLE_SRC = test_clock_styles.cpp

$(CLOCKSTYLE_BIN): $(CLOCKSTYLE_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(CLOCKSTYLE_SRC)

# The first-meet story (canary/care/greeting.h): the beat arc and its dwell,
# the first-meet-only rule, the abort when trouble arrives mid-story, and the
# copy itself -- including the mechanical check that no beat ever words an
# alarm (the Voice rule) or leaves plain ASCII.
GREET_BIN = test_greeting
GREET_SRC = test_greeting.cpp

$(GREET_BIN): $(GREET_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(GREET_SRC)

# The motion engine's pure half (canary/ui/motion_core.h): the capability
# model against the real board rows, tier derivation, easing curves, the
# frame-time governor's degrade/recover hysteresis, and the weather-scene
# particle math (determinism, bounds, budgets). Pure header, no LVGL.
MOTION_BIN = test_motion
MOTION_SRC = test_motion.cpp

$(MOTION_BIN): $(MOTION_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(MOTION_SRC)

# The glass help QR's verdict (canary/ui/help_verdict.h): worst-first
# precedence (verify failure > hub down > quiet witness > bare Help Desk),
# the overflow-refusal compose, and the website #s- anchor charset contract.
# Pure header, no LVGL.
HELPV_BIN = test_help_verdict
HELPV_SRC = test_help_verdict.cpp

$(HELPV_BIN): $(HELPV_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(HELPV_SRC)

# Round Frame geometry engine (canary/ui/round_frame_core.h): the chord-at-
# latitude math every fitted watch label rides, equator-centered row stacks,
# the inscribed QR square, and the polar helpers. Pure integers, no LVGL.
ROUNDFRAME_BIN = test_round_frame_core
ROUNDFRAME_SRC = test_round_frame_core.cpp

$(ROUNDFRAME_BIN): $(ROUNDFRAME_SRC)
	$(CXX) $(CXXFLAGS) $(INC) -o $@ $(ROUNDFRAME_SRC)

# The engine's C++11 contract — built with -std=gnu++11 ON PURPOSE (the
# Arduino core-2.0.17 rows compile the flat sketch at that standard, where
# a constexpr body is a single return statement). A cleanup that reintroduces
# loops into the header's constexpr functions passes every C++17 build and
# fails only in Arduino CI; this target fails first, locally, and says why.
ROUNDFRAME11_BIN = test_round_frame_cpp11
ROUNDFRAME11_SRC = test_round_frame_cpp11.cpp

$(ROUNDFRAME11_BIN): $(ROUNDFRAME11_SRC)
	$(CXX) -std=gnu++11 -O2 -Wall -Wextra $(INC) -o $@ $(ROUNDFRAME11_SRC)

# The first-boot Join scene's stack (canary/ui/onboard_layout.h): on every
# display env's panel (the ini -> each board's pins.h) with both type ladders
# (parsed from character.cpp), the title, QR card and caption lines never
# cross or leave the glass — F43, the dash's "or join ... password" line drawn
# inside the QR card — and what those rows say is never cut to an ellipsis
# for any network name or key the unit can mint (F45), measured with LVGL's
# own glyph metrics (montserrat_metrics.h, generated by
# firmware/scripts/gen_montserrat_metrics.py). Reads the tree through FW_DIR;
# built at gnu++11 like the Round Frame contract, since the core-2.0.17
# sketch compiles the header there.
ONBOARD_BIN = test_onboard_layout
ONBOARD_SRC = test_onboard_layout.cpp

$(ONBOARD_BIN): $(ONBOARD_SRC) onboard_test_env.h ../include/canary/ui/onboard_layout.h \
	  ../include/canary/ui/splash_layout.h montserrat_metrics.h \
	  ../../../common/network/wifi_join_policy.h ../../../common/network/provision_core.h
	$(CXX) -std=gnu++11 -O2 -Wall -Wextra $(INC) -I ../../../common \
	  '-DFW_DIR="$(abspath ../../..)"' -o $@ $(ONBOARD_SRC)

# The LAN write policy (canary/net/settings_policy.h): the /api/set keys the
# display refuses from the network for every caller — the standalone-weather
# opt-in (wx_direct, the glass's one opt-in outbound path) and its coarse
# location (wx_loc) — so a host on the home WiFi cannot flip zero-phone-home.
# Pins every egress/location key true, every ordinary knob false, unknown and
# near-miss keys false, the lookup's table-constant return, and the served
# table == the predicate. Pure header, no Arduino.
POLICY_BIN = test_settings_policy
POLICY_SRC = test_settings_policy.cpp

$(POLICY_BIN): $(POLICY_SRC)
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(POLICY_SRC)

run:$(BEACON_PARSE_BIN) $(MODEL_BIN) $(CARDS_BIN) $(MODE_BIN) $(DEMO_BIN) $(ARCADE_BIN) $(MIC_BIN) $(VOICE_BIN) $(CLEAR_BIN) $(RTC_BIN) $(RTC85063_BIN) $(BEDSIDE_BIN) $(NIGHTLIGHT_BIN) $(ORIENT_BIN) $(PWRKEY_BIN) $(DISPSET_BIN) $(CLOCKSTYLE_BIN) $(GREET_BIN) $(HELPV_BIN) $(MOTION_BIN) $(ROUNDFRAME_BIN) $(ROUNDFRAME11_BIN) $(ONBOARD_BIN) $(POLICY_BIN)
	./$(BEACON_PARSE_BIN)
	./$(MODEL_BIN)
	./$(CARDS_BIN)
	$(call run_marked,$(MODE_BIN))
	$(call run_marked,$(DEMO_BIN))
	$(call run_marked,$(ARCADE_BIN))
	$(call run_marked,$(MIC_BIN))
	$(call run_marked,$(VOICE_BIN))
	$(call run_marked,$(CLEAR_BIN))
	$(call run_marked,$(RTC_BIN))
	$(call run_marked,$(RTC85063_BIN))
	./$(BEDSIDE_BIN)
	./$(NIGHTLIGHT_BIN)
	./$(ORIENT_BIN)
	$(call run_marked,$(PWRKEY_BIN))
	./$(DISPSET_BIN)
	./$(CLOCKSTYLE_BIN)
	./$(GREET_BIN)
	./$(HELPV_BIN)
	./$(MOTION_BIN)
	./$(ROUNDFRAME_BIN)
	./$(ROUNDFRAME11_BIN)
	./$(ONBOARD_BIN)
	$(call run_marked,$(POLICY_BIN))

clean:
	rm -f $(BEACON_PARSE_BIN) $(MODEL_BIN) $(CARDS_BIN) $(MODE_BIN) $(DEMO_BIN) $(ARCADE_BIN) $(MIC_BIN) $(VOICE_BIN) $(CLEAR_BIN) $(RTC_BIN) $(RTC85063_BIN) $(BEDSIDE_BIN) $(NIGHTLIGHT_BIN) $(ORIENT_BIN) $(PWRKEY_BIN) $(DISPSET_BIN) $(CLOCKSTYLE_BIN) $(GREET_BIN) $(HELPV_BIN) $(MOTION_BIN) $(ROUNDFRAME_BIN) $(ROUNDFRAME11_BIN) $(ONBOARD_BIN) $(POLICY_BIN)

# The brand canary's seat (src/ui/canary_mark.cpp, F64): the bird is drawn
# where its host aligned it — the host's anchor plus its offset — whether its
# first on-stage mood comes before LVGL's first layout pass or after it, under
# every anchor, and across canary_mark_rebase()'s re-seats (the onboarding's
# scenes). Compiles the REAL canary_mark.cpp against fake_lvgl/lvgl.h, LVGL
# 8's position rules and nothing else; the pinned boxes are the ones the real
# LVGL 8.4 drew in a native harness. Hooked into `run` and `clean` by
# prerequisite.
MARKSEAT_BIN = test_canary_mark_seat
MARKSEAT_SRC = test_canary_mark_seat.cpp

$(MARKSEAT_BIN): $(MARKSEAT_SRC) ../src/ui/canary_mark.cpp ../include/canary/ui/canary_mark.h \
	  fake_lvgl/lvgl.h fake_lvgl/Arduino.h fake_lvgl/esp_random.h lv_txt_wrap.h
	$(CXX) $(CXXFLAGS) -Werror -I fake_lvgl $(INC) -I ../../../configs/canary-display/watch \
	  -o $@ $(MARKSEAT_SRC) ../src/ui/canary_mark.cpp

.PHONY: run-mark-seat clean-mark-seat
run-mark-seat: $(MARKSEAT_BIN)
	$(call run_marked,$(MARKSEAT_BIN))
clean-mark-seat:
	rm -f $(MARKSEAT_BIN)

run: run-mark-seat
clean: clean-mark-seat

# The nightlight's tumble wears its Startle (F242): the REAL
# src/ui/nightlight_ui.cpp and canary_mark.cpp against fake_lvgl/lvgl.h, with
# the nightlight's config and pin map and the real color engine and plumage
# behind the lamp, turned the way main.cpp's apply path turns it (the face
# rebuilt, the tumble, then the first update). Every turn on both glass shapes
# hops with its Startle once the bird has its first mood; asleep, inside the
# mark's ration, after the tumble and on a face built without a turn it does
# not. Hooked into `run` and `clean` by prerequisite.
NLTUMBLE_BIN = test_nightlight_tumble
NLTUMBLE_SRC = test_nightlight_tumble.cpp ../src/ui/nightlight_ui.cpp ../src/ui/canary_mark.cpp \
  ../src/fleet/fleet_model.cpp ../../../common/color/color_engine.cpp \
  ../../../common/color/look_engine.cpp ../../../common/color/plumage.cpp

$(NLTUMBLE_BIN): $(NLTUMBLE_SRC) ../include/canary/ui/nightlight_ui.h ../include/canary/ui/canary_mark.h \
	  fake_lvgl/lvgl.h fake_lvgl/esp_random.h lv_txt_wrap.h
	$(CXX) $(CXXFLAGS) -Werror -I fake_lvgl $(INC) -I ../../../configs/canary-display/nightlight \
	  -I ../../../boards/waveshare-esp32c3-lcd147/pins -I ../../../common \
	  -o $@ $(NLTUMBLE_SRC)

.PHONY: run-nl-tumble clean-nl-tumble
run-nl-tumble: $(NLTUMBLE_BIN)
	$(call run_marked,$(NLTUMBLE_BIN))
clean-nl-tumble:
	rm -f $(NLTUMBLE_BIN)

run: run-nl-tumble
clean: clean-nl-tumble

# What the onboarding scenes DRAW (F64, F65, F66, F84): the REAL
# src/ui/onboard_ui.cpp, round_frame.cpp and canary_mark.cpp against
# fake_lvgl/lvgl.h, driven through every scene the way provision.cpp drives
# them, on every display env with both type ladders, QR or not, and on the
# panels main.cpp turns before provision_run() (F156, F157). Every
# label reads whole (its text no wider than the label, in the font it
# carries, measured with LVGL's own glyph data), nothing overlaps, and the
# labels, the QR card and the bird's breath are clear of the halo's stroke,
# which is small_join()'s (wide_ring()'s on wide glass); the bird draws at
# onboard_layout.h's seat (bird_seat). test_onboard_layout holds the rules,
# this holds the glass to them. Three builds, because round, rectangular
# small and wide glass are the config's call: the watch's (the round
# watch), the nightstand's (the 172/180x320 portrait glass, the touch169,
# the AMOLED) and the dash's (the 800x480 dash, dash7 and nightstand7).
# Hooked into `run` and `clean` by prerequisite.
SCENES_SRC = test_onboard_scenes.cpp ../src/ui/onboard_ui.cpp \
  ../src/ui/round_frame.cpp ../src/ui/canary_mark.cpp
SCENES_DEPS = $(SCENES_SRC) onboard_test_env.h montserrat_metrics.h \
  fake_lvgl/lvgl.h fake_lvgl/Arduino.h fake_lvgl/esp_random.h lv_txt_wrap.h \
  ../include/canary/ui/onboard_layout.h ../include/canary/ui/onboard_ui.h \
  ../include/canary/ui/round_frame.h ../include/canary/ui/canary_mark.h \
  ../../../common/network/wifi_join_policy.h ../../../common/network/provision_core.h
# -Wno-unused-function: round_frame.cpp's panel_w() is unused in the round
# build (the firmware's own, not this test's).
SCENES_FLAGS = $(CXXFLAGS) -Werror -Wno-unused-function -I fake_lvgl $(INC) \
  -I ../../../common '-DFW_DIR="$(abspath ../../..)"'

test_onboard_scenes_round: $(SCENES_DEPS)
	$(CXX) $(SCENES_FLAGS) -I ../../../configs/canary-display/watch -o $@ $(SCENES_SRC)
test_onboard_scenes_rect: $(SCENES_DEPS)
	$(CXX) $(SCENES_FLAGS) -I ../../../configs/canary-display/nightstand -o $@ $(SCENES_SRC)
test_onboard_scenes_wide: $(SCENES_DEPS)
	$(CXX) $(SCENES_FLAGS) -I ../../../configs/canary-display/dash -o $@ $(SCENES_SRC)

.PHONY: run-onboard-scenes clean-onboard-scenes
run-onboard-scenes: test_onboard_scenes_round test_onboard_scenes_rect test_onboard_scenes_wide
	$(call run_marked,test_onboard_scenes_round)
	$(call run_marked,test_onboard_scenes_rect)
	$(call run_marked,test_onboard_scenes_wide)
clean-onboard-scenes:
	rm -f test_onboard_scenes_round test_onboard_scenes_rect test_onboard_scenes_wide

run: run-onboard-scenes
clean: clean-onboard-scenes

# Sweep CI3, one host-test list: the five suites below were built only by
# their own inline g++ steps in firmware.yml's "Mesh + Scout Host Tests" job,
# so `make` here never ran them and the two lists could drift. Each rule keeps
# its step's -Werror and its "ALL ... PASSED" check (run_marked, above);
# scripts/tests/test_host_test_lists.py fails a suite that is back on a
# workflow's list only. Pure cores, no board. Hooked into `run` and `clean`
# by prerequisite so it adds no hunk to their lists.

# The RS485/Modbus master's framing and CRC-16/MODBUS (canary/io/modbus_rtu.h),
# so every byte on the 4.3B A/B terminal is host-verified without a board.
# Anchored on the cataloged CRC-16/MODBUS check value 0x4B37 plus build/parse
# roundtrips, exception decoding, and CRC/addr/func/capacity rejection cases.
MODBUS_BIN = test_modbus_rtu
MODBUS_SRC = test_modbus_rtu.cpp

# The CAN 2.0 frame model (canary/io/can_frame.h): id-width/DLC validity,
# SocketCAN-style acceptance filtering, and the ASCII log formatter. The TWAI
# transport itself (src/io/can_bus.cpp) is driven by test_fieldbus_glue below
# and compile-checked by the canary-display-dash-can PlatformIO env.
CAN_BIN = test_can_frame
CAN_SRC = test_can_frame.cpp

# The isolated DI/DO promotion's two testable decisions
# (canary/io/field_io_logic.h): input debounce (reject contact bounce and bus
# glitches) and the bounded siren controller (drive only while a real unacked
# alert stands, capped so it can't blare forever). The runtime that reads the
# CH422G and reports UNSIGNED local contact events is compile-checked by the
# canary-display-dash-b env (HAS_ISOLATED_IO).
FIELDIO_BIN = test_field_io
FIELDIO_SRC = test_field_io.cpp

# Router-independent peer presence (canary/net/espnow_peer_logic.h): the
# decode that turns a raw ESP-NOW payload into a fleet-link beacon (fp4 +
# status) reuses the shared, host-tested beacon wire contract
# (canary/net/beacon_parse.h), so an ESP-NOW frame and a BLE advert from one
# canary resolve to one witness, and foreign traffic and noise are rejected
# before the fleet. The esp_now transport is compile-checked by the
# canary-display-dash-espnow env.
ESPNOW_BIN = test_espnow_peer
ESPNOW_SRC = test_espnow_peer.cpp

# The First Light pair demo's pure core (canary/pair/pair_demo.h):
# adopt-first-heard + the lock (the card can never silently switch cameras),
# the detection-edge rule mirrored from the sender's beacon payload, the
# fleet-aligned staleness read, the 5 s HoldGate open gesture, and the
# boxed-pair auto-open rule (unprovisioned + router-free band ONLY: a working
# bedside clock never swaps its face). The LVGL/NVS shell is compile-checked
# by the canary-display-nightlight-c3 env.
PAIRDEMO_BIN = test_pair_demo
PAIRDEMO_SRC = test_pair_demo.cpp

IO_CORE_BINS = $(MODBUS_BIN) $(CAN_BIN) $(FIELDIO_BIN) $(ESPNOW_BIN) $(PAIRDEMO_BIN)

$(MODBUS_BIN): $(MODBUS_SRC) ../include/canary/io/modbus_rtu.h
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(MODBUS_SRC)

$(CAN_BIN): $(CAN_SRC) ../include/canary/io/can_frame.h
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(CAN_SRC)

$(FIELDIO_BIN): $(FIELDIO_SRC) ../include/canary/io/field_io_logic.h
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(FIELDIO_SRC)

$(ESPNOW_BIN): $(ESPNOW_SRC) ../include/canary/net/espnow_peer_logic.h
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(ESPNOW_SRC)

$(PAIRDEMO_BIN): $(PAIRDEMO_SRC) ../include/canary/pair/pair_demo.h
	$(CXX) $(CXXFLAGS) -Werror $(INC) -o $@ $(PAIRDEMO_SRC)

.PHONY: run-io-cores clean-io-cores
run-io-cores: $(IO_CORE_BINS)
	$(call run_marked,$(MODBUS_BIN))
	$(call run_marked,$(CAN_BIN))
	$(call run_marked,$(FIELDIO_BIN))
	$(call run_marked,$(ESPNOW_BIN))
	$(call run_marked,$(PAIRDEMO_BIN))
clean-io-cores:
	rm -f $(IO_CORE_BINS)

run: run-io-cores
clean: clean-io-cores

# The fieldbus stations and their transports (F253): the REAL
# src/playground/playground.cpp, src/io/rs485.cpp and src/io/can_bus.cpp
# against fake_fieldbus/ (a recording Serial1 with the HardwareSerial members
# both Arduino cores declare, a scripted ESP-IDF TWAI driver, a fake clock, an
# empty I2C bus), the 4.3B pins and the dash config. Three builds, one per env
# that compiles the playground: _inline is the canary-display-playground env
# (dash-b and dash-modes compile the same stations), where the stations bring
# up their own thin transport; _rs485 is canary-display-dash-rs485
# (FEATURE_DEVMODE + FEATURE_RS485), where the RS-485 station reads through
# canary::io::rs485_*; _can is canary-display-dash-can (FEATURE_DEVMODE +
# FEATURE_CAN), where the CAN station sends and drains through canary::io::can_*.
# Every build is held to the same wire trace (request bytes, UART and TWAI
# configuration, reply window, test frame, drain, PG1 lines); the driver builds
# also check the station went through the driver and drive the driver API
# directly. Hooked into `run` and `clean` by prerequisite. Which env each build
# stands for is checked, not just stated: scripts/tests/test_display_fieldbus_envs.py
# reads this plan (`make -n -B`) and canary-display.ini and requires each build's
# feature flags, config dir and pins board to be an env's, and every env that
# turns a driver on to have a build with exactly its own.
FIELDBUS_SRC = test_fieldbus_glue.cpp ../src/playground/playground.cpp \
  ../src/io/rs485.cpp ../src/io/can_bus.cpp
FIELDBUS_DEPS = $(FIELDBUS_SRC) fake_fieldbus/Arduino.h fake_fieldbus/Wire.h \
  fake_fieldbus/lvgl.h fake_fieldbus/driver/twai.h \
  ../include/canary/io/rs485.h ../include/canary/io/can_bus.h \
  ../include/canary/io/modbus_rtu.h ../include/canary/io/can_frame.h \
  ../include/canary/playground/playground.h ../include/canary/log.h \
  ../../../boards/waveshare-esp32s3-lcd43b/pins/pins.h \
  ../../../configs/canary-display/dash/config.h
FIELDBUS_FLAGS = $(CXXFLAGS) -Werror -I fake_fieldbus $(INC) -I ../../../common \
  -I ../../../configs/canary-display/dash \
  -I ../../../boards/waveshare-esp32s3-lcd43b/pins

test_fieldbus_glue_inline: $(FIELDBUS_DEPS)
	$(CXX) $(FIELDBUS_FLAGS) -DFEATURE_PLAYGROUND=1 -o $@ $(FIELDBUS_SRC)
test_fieldbus_glue_rs485: $(FIELDBUS_DEPS)
	$(CXX) $(FIELDBUS_FLAGS) -DFEATURE_DEVMODE=1 -DFEATURE_RS485=1 -o $@ $(FIELDBUS_SRC)
test_fieldbus_glue_can: $(FIELDBUS_DEPS)
	$(CXX) $(FIELDBUS_FLAGS) -DFEATURE_DEVMODE=1 -DFEATURE_CAN=1 -o $@ $(FIELDBUS_SRC)

.PHONY: run-fieldbus-glue clean-fieldbus-glue
run-fieldbus-glue: test_fieldbus_glue_inline test_fieldbus_glue_rs485 test_fieldbus_glue_can
	$(call run_marked,test_fieldbus_glue_inline)
	$(call run_marked,test_fieldbus_glue_rs485)
	$(call run_marked,test_fieldbus_glue_can)
clean-fieldbus-glue:
	rm -f test_fieldbus_glue_inline test_fieldbus_glue_rs485 test_fieldbus_glue_can

run: run-fieldbus-glue
clean: clean-fieldbus-glue

# The Dev Playground glass's RS485 words (F317): the REAL
# src/playground/playground_ui.cpp against fake_lvgl/ with LVGL's own
# Montserrat metrics (montserrat_metrics.h), the 4.3B pins and the dash
# config, as the canary-display-playground env compiles it. The row and tile
# must draw playground.h's rs485_row_words() / rs485_tile_words() (which
# test_fieldbus_glue holds to every probe outcome) and fit the panels LVGL
# clips them to; the driver calls the UI makes are stubbed in the test.
PG_GLASS_SRC = test_playground_glass.cpp ../src/playground/playground_ui.cpp
PG_GLASS_DEPS = $(PG_GLASS_SRC) fake_lvgl/lvgl.h fake_lvgl/Arduino.h lv_txt_wrap.h \
  montserrat_metrics.h ../include/canary/playground/playground.h \
  ../include/canary/playground/playground_ui.h \
  ../../../boards/waveshare-esp32s3-lcd43b/pins/pins.h \
  ../../../configs/canary-display/dash/config.h

test_playground_glass: $(PG_GLASS_DEPS)
	$(CXX) $(CXXFLAGS) -Werror -I fake_lvgl $(INC) -I ../../../configs/canary-display/dash \
	  -I ../../../boards/waveshare-esp32s3-lcd43b/pins -DFEATURE_PLAYGROUND=1 -o $@ $(PG_GLASS_SRC)

.PHONY: run-playground-glass clean-playground-glass
run-playground-glass: test_playground_glass
	$(call run_marked,test_playground_glass)
clean-playground-glass:
	rm -f test_playground_glass

run: run-playground-glass
clean: clean-playground-glass

# The boot splash's seats (canary/ui/splash_layout.h, F88): on every canvas
# the splash runs on (each display env's panel, and the panel turned for the
# two flavors main.cpp rotates before splash_play), the bird's whole box over
# its breath and highest hop stays on the canvas, only the seats that needed
# it move (the landscape nightlight's first meeting), and where the bird
# moved the speech bubble hangs under it, its tallest form (the script's
# lines wrapped the way LVGL 8.4 wraps a label, held to the heights a native
# harness drew) on the canvas and clear of the bird; the bubble is as wide
# as bubble_w() gives each canvas (F160); where the bubble stays centered,
# the first meeting's bird sits clear of its tallest form and the tail on
# it wherever the canvas holds that seat's hop (F159, for every tallest a
# canvas could measure). The test is C++17
# (story_scripts.h's inline variables); the header alone is held to gnu++11
# first, since the core-2.0.17 sketch compiles it there. Hooked into `run`
# and `clean` by prerequisite.
SPLASH_BIN = test_splash_layout
SPLASH_SRC = test_splash_layout.cpp

$(SPLASH_BIN): $(SPLASH_SRC) splash_test_env.h lv_txt_wrap.h onboard_test_env.h \
	  ../include/canary/ui/splash_layout.h montserrat_metrics.h ../../../common/story/story.h ../../../common/story/story_scripts.h
	echo '#include "canary/ui/splash_layout.h"' | \
	  $(CXX) -std=gnu++11 -Wall -Wextra -Werror $(INC) -fsyntax-only -x c++ -
	$(CXX) $(CXXFLAGS) -Werror $(INC) -I ../../../common \
	  '-DFW_DIR="$(abspath ../../..)"' -o $@ $(SPLASH_SRC)

.PHONY: run-splash-layout clean-splash-layout
run-splash-layout: $(SPLASH_BIN)
	$(call run_marked,$(SPLASH_BIN))
clean-splash-layout:
	rm -f $(SPLASH_BIN)

run: run-splash-layout
clean: clean-splash-layout

# Where the boot splash DRAWS the bird and the speech bubble (F88): the REAL
# src/ui/splash.cpp and canary_mark.cpp against fake_lvgl/lvgl.h, with the
# Arduino clock, Preferences and the pseudonym faked beside it, playing the
# first meeting (the whole script) and hello again on every canvas of the
# build's glass with both type ladders. The bird breathes down to exactly
# the seat splash_layout.h names and hops under kHopReach, on the canvas;
# the bubble sits where seat() says (hung under a moved bird, centered
# otherwise) in whatever height its typed line wraps to, on the canvas, its
# sides too (F160), and clear of a moved bird, with its tail object on its
# top edge at every refresh (F158), square and turned about its center
# (F185), and the bird clear of the tail's reach wherever seat() says so
# (F159); its tallest is test_splash_layout's measure. Three
# builds, because the glass family is the config's call: the watch's (the
# round watch), the nightstand's (every CD_FLAVOR_NIGHTSTAND canvas,
# the nightlight's turned one included) and the dash's (the wide glass).
# Hooked into `run` and `clean` by prerequisite.
SPLASH_SCENES_SRC = test_splash_scenes.cpp ../src/ui/splash.cpp ../src/ui/canary_mark.cpp
SPLASH_SCENES_DEPS = $(SPLASH_SCENES_SRC) splash_test_env.h onboard_test_env.h \
  lv_txt_wrap.h montserrat_metrics.h fake_lvgl/lvgl.h fake_lvgl/Arduino.h \
  fake_lvgl/Preferences.h fake_lvgl/esp_random.h fake_lvgl/identity/device_pseudonym.h \
  ../include/canary/ui/splash_layout.h ../include/canary/ui/splash.h \
  ../include/canary/ui/canary_mark.h ../include/canary/ui/round_frame_core.h \
  ../../../common/story/story.h ../../../common/story/story_scripts.h
# fake_lvgl comes before ../../../common: its identity/device_pseudonym.h
# stands in for the NVS-backed one.
SPLASH_SCENES_FLAGS = $(CXXFLAGS) -Werror -I fake_lvgl $(INC) -I ../../../common \
  '-DFW_DIR="$(abspath ../../..)"'

test_splash_scenes_round: $(SPLASH_SCENES_DEPS)
	$(CXX) $(SPLASH_SCENES_FLAGS) -I ../../../configs/canary-display/watch -o $@ $(SPLASH_SCENES_SRC)
test_splash_scenes_rect: $(SPLASH_SCENES_DEPS)
	$(CXX) $(SPLASH_SCENES_FLAGS) -I ../../../configs/canary-display/nightstand -o $@ $(SPLASH_SCENES_SRC)
test_splash_scenes_wide: $(SPLASH_SCENES_DEPS)
	$(CXX) $(SPLASH_SCENES_FLAGS) -I ../../../configs/canary-display/dash -o $@ $(SPLASH_SCENES_SRC)

.PHONY: run-splash-scenes clean-splash-scenes
run-splash-scenes: test_splash_scenes_round test_splash_scenes_rect test_splash_scenes_wide
	$(call run_marked,test_splash_scenes_round)
	$(call run_marked,test_splash_scenes_rect)
	$(call run_marked,test_splash_scenes_wide)
clean-splash-scenes:
	rm -f test_splash_scenes_round test_splash_scenes_rect test_splash_scenes_wide

run: run-splash-scenes
clean: clean-splash-scenes

# The dash glass's LVGL 9 flush (F205): the REAL src/ui/lvgl_port.cpp, dash
# config, LVGL 9 branch, against fake_lvgl9/lvgl.h — LVGL 9.5's display
# layer, its rotation arithmetic quoted from lvgl v9.5.0 — and a recording
# Arduino_GFX over the panel's native 800x480 framebuffer. The test plays
# LVGL's partial render mode (logical bands into the registered draw buffer,
# the registered flush callback) and reads back which logical pixel the glass
# shows at every native pixel, at every quarter turn: the face turned the way
# lv_display_rotate_area() turns it, nothing off the panel, nothing left
# unpainted, a raw touch at any pixel (rotation_map_touch, as display_dash.cpp
# maps the GT911) landing on the pixel drawn there, the turn buffer's size and
# tier (PSRAM first; internal RAM only when the draw buffer fell back there,
# every request scripted and recorded), and a glass with no turn buffer
# staying landscape, its face too (dash_face.h, the choice main.cpp makes;
# F223), and its Orientation page checking the turn worn and saying why
# (orientation_page.h, what settings_ui.cpp draws; F245). Hooked into `run`
# and `clean` by prerequisite.
PORTTURN_BIN = test_lvgl_port_turn
PORTTURN_SRC = test_lvgl_port_turn.cpp ../src/ui/lvgl_port.cpp

$(PORTTURN_BIN): $(PORTTURN_SRC) fake_lvgl9/lvgl.h fake_lvgl9/Arduino.h \
	  fake_lvgl9/Arduino_GFX_Library.h fake_lvgl9/esp_heap_caps.h \
	  ../include/canary/glass_settings.h ../include/canary/ui/lvgl_port.h \
	  ../include/canary/ui/dash_face.h ../include/canary/ui/orientation_page.h \
	  ../include/canary/hal/display.h ../include/canary/log.h
	$(CXX) $(CXXFLAGS) -Werror -I fake_lvgl9 $(INC) -I ../../../configs/canary-display/dash \
	  -I ../../../boards/waveshare-esp32s3-lcd43/pins -o $@ $(PORTTURN_SRC)

.PHONY: run-lvgl-port-turn clean-lvgl-port-turn
run-lvgl-port-turn: $(PORTTURN_BIN)
	$(call run_marked,$(PORTTURN_BIN))
clean-lvgl-port-turn:
	rm -f $(PORTTURN_BIN)

run: run-lvgl-port-turn
clean: clean-lvgl-port-turn

# The OTA glue of the display (its src/net/ota_mgr.cpp) and of Sense, Sentinel
# and Vision (their one common/node/ota_mgr.cpp), which need the Arduino stack: copy_json_safe(), the
# release summary published to Home Assistant's update entity, and
# ota_boot_validate(), the boot probe of a freshly installed image — cut
# verbatim out of both files by firmware/tests_host/
# cut_functions.awk and driven over a stand-in radio, clock and engine. The
# summary is cut between characters, never inside a multibyte one (half a
# UTF-8 sequence made Home Assistant refuse the retained update payload); the
# probe runs once, from loop(), at the first pass with the station link up or
# 90 s after the first pass at the latest (it ran in setup() after the single
# bounded boot join, where one missed association rolled a good image back).
# The test also reads each main.cpp (paths passed in) for the one call of
# ota_boot_validate(): in loop(), ahead of the health tick. Hooked into `run`
# and `clean` by prerequisite.
OTACUT_BIN      = test_ota_mgr_cut
OTACUT_AWK      = ../../../tests_host/cut_functions.awk
OTACUT_SIGS     = void copy_json_safe(char* dst, size_t cap, const char* src) {|void ota_boot_validate() {
OTACUT_PRODUCTS = display sense sentinel vision
OTACUT_INCS     = test_ota_mgr_cut_display.inc test_ota_mgr_cut_node.inc

test_ota_mgr_cut_display.inc: ../../canary-display/src/net/ota_mgr.cpp
test_ota_mgr_cut_node.inc: ../../../common/node/ota_mgr.cpp
$(OTACUT_INCS): $(OTACUT_AWK) Makefile
	awk -v 'sigs=$(OTACUT_SIGS)' -f $(OTACUT_AWK) $(filter %/ota_mgr.cpp,$^) > $@.tmp && mv $@.tmp $@

$(OTACUT_BIN): test_ota_mgr_cut.cpp $(OTACUT_INCS) ../../../common/ota/src/securacv_ota.h \
	  $(foreach p,$(OTACUT_PRODUCTS),../../canary-$(p)/src/main.cpp)
	$(CXX) $(CXXFLAGS) -Werror -DSECURACV_OTA_HOST_BUILD -I ../../../common/ota/src \
	  '-DOTACUT_INC_DISPLAY="test_ota_mgr_cut_display.inc"' \
	  '-DOTACUT_INC_NODE="test_ota_mgr_cut_node.inc"' \
	  '-DOTACUT_MAIN_DISPLAY="$(abspath ../../canary-display/src/main.cpp)"' \
	  '-DOTACUT_MAIN_SENSE="$(abspath ../../canary-sense/src/main.cpp)"' \
	  '-DOTACUT_MAIN_SENTINEL="$(abspath ../../canary-sentinel/src/main.cpp)"' \
	  '-DOTACUT_MAIN_VISION="$(abspath ../../canary-vision/src/main.cpp)"' \
	  -o $@ test_ota_mgr_cut.cpp

.PHONY: run-ota-mgr-cut clean-ota-mgr-cut
run-ota-mgr-cut: $(OTACUT_BIN)
	$(call run_marked,$(OTACUT_BIN))
clean-ota-mgr-cut:
	rm -f $(OTACUT_BIN) $(OTACUT_INCS)

run: run-ota-mgr-cut
clean: clean-ota-mgr-cut

# Canary Vision fleet-beacon payload builder (audit A2-07): the real
# canary-vision/src/net/fleet_beacon_payload.cpp over stand-ins for the
# witness, diagnostics, STA link, setup door and stored detection settings.
# The live detection (ALERT flag, class, confidence) rides the cleartext
# beacon only while the owner's opt-in (detect_config.h beacon_detect) is on,
# and opted out a detection edge never moves the generation. Here beside the
# Vision's OTA cut because this is the suite CI runs. Hooked into `run` and
# `clean` by prerequisite.
VBEACON_BIN = test_vision_beacon_payload
VBEACON_SRC = test_vision_beacon_payload.cpp ../../canary-vision/src/net/fleet_beacon_payload.cpp
VBEACON_HDR = ../../canary-vision/include/canary/detect_config.h \
  ../../canary-vision/include/canary/net/fleet_beacon_payload.h \
  ../../../common/fleet_link/fleet_beacon.h

$(VBEACON_BIN): $(VBEACON_SRC) $(VBEACON_HDR)
	$(CXX) $(CXXFLAGS) -Werror -I ../../canary-vision/include -I ../../../common/node \
	  -I ../../../configs/canary-vision/default -I ../../../common \
	  -I ../../../common/fleet_link -o $@ $(VBEACON_SRC)

.PHONY: run-vision-beacon-payload clean-vision-beacon-payload
run-vision-beacon-payload: $(VBEACON_BIN)
	$(call run_marked,$(VBEACON_BIN))
clean-vision-beacon-payload:
	rm -f $(VBEACON_BIN)

run: run-vision-beacon-payload
clean: clean-vision-beacon-payload

# The display LAN API's Host guard (audit A2-12), read from
# src/net/glass_web.cpp: every handler that serves the home network's name,
# the log ring, the OTA status or the per-witness rows refuses a foreign Host
# (a DNS-rebinding page) before it sends a byte. glass_web.cpp needs the
# Arduino WebServer, so this reads the source rather than running it.
# Hooked into `run` and `clean` by prerequisite.
HOSTGUARD_BIN = test_glass_web_host_guard

$(HOSTGUARD_BIN): test_glass_web_host_guard.cpp ../src/net/glass_web.cpp
	$(CXX) $(CXXFLAGS) -Werror \
	  '-DGLASS_WEB_CPP="$(abspath ../src/net/glass_web.cpp)"' \
	  -o $@ test_glass_web_host_guard.cpp

.PHONY: run-glass-web-host-guard clean-glass-web-host-guard
run-glass-web-host-guard: $(HOSTGUARD_BIN)
	$(call run_marked,$(HOSTGUARD_BIN))
clean-glass-web-host-guard:
	rm -f $(HOSTGUARD_BIN)

run: run-glass-web-host-guard
clean: clean-glass-web-host-guard
