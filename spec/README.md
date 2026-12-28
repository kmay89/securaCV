# Spec documents

Canonical specification documents (authoritative sources; do not duplicate without a pointer).

> **Read the maturity column before treating any document as a contract.** Several specs carry
> `_v0` filenames or `Draft v0.x` headers. They are *not* interchangeable: some are stable,
> implemented, CI-exercised contracts; others are drafts whose wire format may still change; a few
> are positioning notes or specifications for capabilities that are **not yet implemented**. Each
> document also declares its own `Status:` / `Intended Status:` in its header — the table below is
> the index-level summary of those.

## Maturity legend

| Maturity | Meaning |
|----------|---------|
| 🟢 **Stable** | Implemented in shipping code and exercised by tests/CI. Treat as a contract; changes are versioned. |
| 🟡 **Draft** | Specified (and sometimes scaffolded in firmware), but **not** a frozen, validated contract — the wire format / behavior may still change. |
| ⚪ **Spec-only / Positioning** | Not a wire contract: either a capability spec with no implementation yet, a positioning/orientation doc, or a design note. |

## Index

| Document | Declared status | Role | Maturity |
|----------|-----------------|------|----------|
| [`invariants.md`](invariants.md) | Draft v0.1 | Foundational | 🟢 Stable — enforced in the kernel |
| [`event_contract.md`](event_contract.md) | Draft v0.1 | Normative | 🟢 Stable — the core event vocabulary/format |
| [`evidence_envelope.md`](evidence_envelope.md) | v1 (proposed) | Normative | 🟢 Stable — versioned, self-verifying; dual Rust↔JS verifier |
| [`witness_api_v1.md`](witness_api_v1.md) | v1.0 | Normative | 🟡 Draft — the one `GET /api/v1/witness` page contract, two chain formats (`reference_v1`, `wap_v1`), one shared fixture (`fixtures/witness_page_v1.json`); canary-wap side host-tested, reference device-api Node-tested, the iPhone decoder compile-untested in this repo (the gated Apple CI is its compiler) |
| [`audit_projection_v1.md`](audit_projection_v1.md) | v1 | Normative | 🟡 Draft — the SIEM projection's FHIR R4-shaped AuditEvent NDJSON line and header format (`securacv-fhir-audit-projection:v1`), behind the off-by-default `audit-projection` feature; Rust and a stdlib-only Python reference model agree byte for byte on the goldens in `fixtures/audit_projection_v1/`; five `securacv-*` CodeSystems in `fhir/`; not a validated FHIR profile |
| [`c2pa_witness_profile_v1.md`](c2pa_witness_profile_v1.md) | v1 | Normative | 🟡 Draft — the C2PA witness-manifest profile (`securacv-c2pa-witness-profile:v1`) for export sidecars, behind the off-by-default `c2pa-export` feature: 24 numbered rules (revision 1 admits one optional RFC 3161 time stamp beside the signed content, checked by rule 24), written by `export_events --c2pa`, checked by `c2pa_profile` and `export_verify`, pinned by `fixtures/c2pa_witness_profile_v1/` with a stdlib-only re-check; revision 2 adds disclosed frames (an embedded manifest in a PNG from `break_glass unseal --c2pa-png`, feature `c2pa-media`, rules 25 to 29, pinned by `fixtures/c2pa_witness_profile_v1_frame/`), which no stock validator has read; one stock validator (`c2patool` 0.29.1, itself built on the `c2pa` crate) reads the fixture in a weekly, never-required job and no other has been run, and the C2PA text was not fetched |
| [`sensor_adapter_contract_v0.md`](sensor_adapter_contract_v0.md) | Draft v0.1 | Normative | 🟢 Stable — implemented by `src/adapter/` + `adapter_host` |
| [`break_glass.md`](break_glass.md) | — | Normative | 🟢 Stable — implemented by the `break_glass` CLI + kernel |
| [`threat_model.md`](threat_model.md) | Draft v0.1 | Informative but binding | 🟢 Stable — the security/privacy boundary |
| [`co_signing.md`](co_signing.md) | Draft v0.1 | Design note | ⚪ Design note — not yet a normative wire contract |
| [`quorum_unseal_v2.md`](quorum_unseal_v2.md) | Draft v0.1 | Design specification | ⚪ Spec-only — the quorum/unseal v2 target design (threshold custody, ceremony, anchoring spine, disclosure surface); §3.1 quorum-gated policy mutation, §3.2 WYSIWYS approval, §3.6 human-context fields (break-glass), §5 `court export` (event bundles) and per-file handoff sidecars, and the §4 per-device anchoring primitives (typed subjects, TSA identity from the token, two-TSA anchor policy, a clock-provenance record sealed per anchor, the OpenTimestamps leg) and the §5 C2PA witness-manifest profile v1 for export sidecars are implemented; §2 core (Pedersen VSS, `SHR1` share envelope, `MKC1` container) implemented with KATs, not wired; the rest is direction |
| [`witness_mesh_os_v0.md`](witness_mesh_os_v0.md) | Draft v0.1 | Positioning + pointers | ⚪ Positioning — capability map, defers to the normative specs |
| [`beacon_channel_v0.md`](beacon_channel_v0.md) | Draft v0.1 | Normative (intended) | 🟡 Draft — RF beacon channel (firmware scaffolding; bench status in `docs/audit/mesh_and_chirp_audit_v1.md`; **relay not built** — one radio hop today, `docs/FLEET_SEMANTICS.md` §6) |
| [`chirp_channel_v0.md`](chirp_channel_v0.md) | Draft v0.2 | Normative (intended) | 🟡 Draft — Chirp, the community witness channel: signed template alerts over ESP-NOW radio (§2.2), not sound (the speaker's audible chirp is `audible_chirp.h`'s); canary-wap reference host-tested, C-ABI API in `firmware/common/chirp/chirp_channel.h` (audit: `docs/audit/mesh_and_chirp_audit_v1.md`) |
| [`canary_free_signals_v0.md`](canary_free_signals_v0.md) | Draft v0.1 | Normative (intended) | 🟡 Draft — RF presence signals (mesh fallbacks: flag report F-08; CSI itself is documented in `docs/csi_wifi_sensing_research.md`) |
| [`canary_mesh_network_v0.md`](canary_mesh_network_v0.md) | Draft v0.4 | Normative (intended) | 🟡 Draft — ESP-NOW/BLE mesh (see F-08; **ESP-NOW only, relay not built** — `docs/FLEET_SEMANTICS.md` §6; §4.5 one wire registry for both firmware trees, **awaiting crypto review, not bench-verified**) |
| [`gossip_replication_v0.md`](gossip_replication_v0.md) | Draft v0.1 | Normative (intended) | 🟡 Draft — mesh gossip replication (see F-08) |
| [`household_keys_v0.md`](household_keys_v0.md) | Draft v0.1 | Normative (intended) | 🟡 Draft — household keys, the signed household-posture statement and the hub's attention rules; the hub side (checker, LAN API, attention engine, vectors) is host-tested, while the key satellite, the phone and watch clients and every witness-side consumer are **not built**, and nothing has been on a bench or had an external security review |
| [`beacon_cap_gateway_v0.md`](beacon_cap_gateway_v0.md) | Draft v0.1, **specification only** | Informational | ⚪ Spec-only — explicitly **not implemented** until a future release |

Machine-readable vocabularies (JSON, read by generators and lints, not prose):
[`witness_dictionary.json`](witness_dictionary.json), the event, failure, attestation, claim and
modality vocabularies `scripts/lint_dictionary_sync.py` holds every copy to; and
[`device_details_vocabulary.json`](device_details_vocabulary.json), the keys a Canary's answers
use, each with its class and the firmware sources that emit it, which
`scripts/gen_device_vocabulary.py` writes into the Home Assistant integration's diagnostics
redaction set.

External canonical source (not under `spec/`): [`kernel/architecture.md`](../kernel/architecture.md).

Per-module conformance specs (the "Hello, World" module templates) live under
[`spec/modules/`](modules/) — e.g. [`spec/modules/zone_crossing.md`](modules/zone_crossing.md),
a 🟡 template/example, not a shipped contract.

Legacy HTML exports have been removed; refer to the canonical Markdown sources above.
