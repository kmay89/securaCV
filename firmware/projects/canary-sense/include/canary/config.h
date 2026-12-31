#pragma once
#include <stdint.h>
#include <cstddef>

// Project-level composition header: pulls in the flavor configuration
// (configs/canary-sense/<flavor>/config.h via -I, CS_* macros) and derives
// the network/OTA/diagnostics constants the net stack consumes. Mirrors the
// role canary-vision's include/canary/config.h plays, so the two projects'
// net layers stay line-for-line comparable.
// Angle brackets on purpose: a quoted include would search this header's own
// directory first and hit THIS file (also named config.h); <config.h> skips
// the current-file directory and resolves via the -I paths straight to
// configs/canary-sense/<flavor>/config.h.
#include <config.h>

// -------------------- Fleet-link presence beacon (BLE) --------------------
// Advertise-only NimBLE presence beacon (src/net/fleet_beacon_adv.cpp) so a
// canary-display finds this witness directly over BLE — no broker, no shared
// WiFi. Default ON; guarded so CI can flip it OFF per board with
// -DFEATURE_FLEET_BEACON=0 if the OTA-slot size guard (0x1E0000) vetoes the
// added NimBLE stack. The whole module + its call sites compile out when 0.
#ifndef FEATURE_FLEET_BEACON
#define FEATURE_FLEET_BEACON 1
#endif

// -------------------- Fleet-link roster scanner (BLE) --------------------
// The RX twin of the beacon (src/net/fleet_roster_scan.cpp): a low-duty passive
// BLE scan that hears the OTHER Canaries' presence beacons + chirps and keeps a
// shared fleet roster (last-heartbeat + battery/health/chain), so every Canary
// — not just the display — tracks its siblings. Default ON; guarded so CI can
// flip it OFF per board with -DFEATURE_FLEET_ROSTER=0 if the OTA-slot size
// guard vetoes the added scan path. The module + its call sites compile out
// when 0. (The scanner shares NimBLE with the beacon; enabling it without the
// beacon is fine, but the pair is the intended configuration.)
#ifndef FEATURE_FLEET_ROSTER
#define FEATURE_FLEET_ROSTER 1
#endif

// -------------------- Improv Wi-Fi over BLE (phone-driven setup) ----------
// The open Improv Wi-Fi standard on the same NimBLE stack the beacon uses
// (common/network/improv_ble): a brand-new or recovery-stuck Sense offers
// its setup door over Bluetooth, the SecuraCV app (or Home Assistant's)
// hears it, and one tap hands it the home Wi-Fi — the SoftAP portal stays
// underneath as the break-glass path. The door is open only while NO
// credentials are stored, for IMPROV_FIRST_BOOT_WINDOW_MS after power-on
// (0 = tap-only), and for a minute after a BOOT tap (BOOT_BUTTON_PIN from
// the board's pins.h); a recovery portal never opens it. Default ON;
// -DFEATURE_IMPROV=0 compiles the module and its call sites out (the
// OTA-slot size guard's per-board veto).
#ifndef FEATURE_IMPROV
#define FEATURE_IMPROV 1
#endif
#ifndef IMPROV_FIRST_BOOT_WINDOW_MS
#define IMPROV_FIRST_BOOT_WINDOW_MS (30u * 60u * 1000u)
#endif

// -------------------- Identity --------------------
static constexpr const char* DEVICE_TYPE   = CS_DEVICE_TYPE;
static constexpr const char* DEVICE_ID     = CS_DEVICE_ID;  // first-boot seed only
static constexpr const char* MANUFACTURER  = CS_MANUFACTURER;
static constexpr const char* MODEL         = CS_MODEL;

// -------------------- Timing --------------------
static constexpr uint32_t HEARTBEAT_MS = CS_HEARTBEAT_MS;
static constexpr uint32_t WATCHDOG_TIMEOUT_SEC = CS_WATCHDOG_TIMEOUT_SEC;

// Ambient light (BH1750) sample cadence — lux feeds tamper corroboration
// ("lights-out + presence"), not a high-rate channel.
static constexpr uint32_t LUX_SAMPLE_MS = 5000;

// Health publish cadence (retained; carries the pubkey HA TOFU-pins on,
// plus heap/uptime/firmware). Also published on every broker reconnect.
static constexpr uint32_t HEALTH_PUBLISH_MS = 60000;

// -------------------- MQTT / HA --------------------
static constexpr const char* HA_DISCOVERY_PREFIX = CS_HA_DISCOVERY_PREFIX;
static constexpr size_t MQTT_BUFFER_BYTES        = CS_MQTT_BUFFER_BYTES;

// -------------------- WiFi robustness / power --------------------
// STA supervision (S3-tree parity): non-blocking reconnect with exponential
// backoff, then a reboot as the recovery of last resort. Same constants as
// canary-vision.
static constexpr uint32_t WIFI_BOOT_TIMEOUT_MS  = 30000;   // blocking boot connect
static constexpr uint32_t WIFI_RETRY_BASE_MS    = 2000;    // backoff base (doubles)
static constexpr uint32_t WIFI_RETRY_MAX_MS     = 30000;   // backoff cap
static constexpr uint32_t WIFI_OUTAGE_REBOOT_MS = 300000;  // 5 min outage -> reboot

// The setup network a phone joins: the product it names, and its channel.
static constexpr const char* SETUP_PRODUCT_NAME = "Canary Sense";
// No ESP-NOW band on this board, so the setup network takes plain channel 1.
static constexpr uint8_t SETUP_AP_CHANNEL = 1;

// Power policy. Modem sleep saves ~20 mA at some latency cost; off by
// default on a mains-powered witness. TX power in quarter-dBm (8..84);
// -1 keeps the radio default.
static constexpr bool   WIFI_POWER_SAVE    = false;
static constexpr int8_t WIFI_TX_POWER_QDBM = -1;

// -------------------- Heap health (diagnostics) --------------------
// Same thresholds as the ESP32-S3 tree's securacv_diagnostics heap monitor.
static constexpr uint32_t HEAP_WARN_BYTES      = 30000;
static constexpr uint32_t HEAP_CRITICAL_BYTES  = 15000;
static constexpr uint32_t HEAP_EMERGENCY_BYTES = 10000;
static constexpr uint32_t HEAP_HYSTERESIS      = 5000;

// -------------------- Software updates (signed pull-OTA) --------------------
// Shared engine at firmware/common/ota — same manifest format, signature
// scheme, and HA update-entity UX as canary, canary-wap, and canary-vision.
// Each flavor is a distinct OTA product with its own manifest (the wellbeing
// env overrides both via build flags): a presence-only manifest can never
// install a wellbeing image or vice versa — the engine refuses on product
// mismatch.
#ifndef SECURACV_OTA_PRODUCT
#define SECURACV_OTA_PRODUCT "securacv-canary-sense"
#endif
static constexpr const char* OTA_PRODUCT = SECURACV_OTA_PRODUCT;
#ifndef SECURACV_OTA_MANIFEST_URL
#define SECURACV_OTA_MANIFEST_URL \
  "https://github.com/kmay89/securaCV/releases/latest/download/manifest-canary-sense.json"
#endif
