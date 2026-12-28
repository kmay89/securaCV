# CI validation

This repository favors invariant-preserving checks that validate buildability
without expanding data access paths.

## What runs — the gate families

There are ~50 workflows under [`.github/workflows/`](../.github/workflows/).
`python3 scripts/gates.py` says which of them a diff triggers, derived from their
path filters, and `--run` runs the scripted steps here.
This page indexes them by family and details one (container builds) below;
the per-gate detail for the rest lives next to each gate.

| Family | Workflows | What it gates |
|---|---|---|
| **Lint gates** | [`lint.yml`](../.github/workflows/lint.yml) | The repo-wide scripted checks (the workflow file is the full list): docs-map reachability (`scripts/lint_docs_index.py`), markdown link/anchor integrity across every tracked `.md` (`scripts/lint_md_links.py`), every `securacv.com` link in the tree against the addresses the website says it answers (`scripts/lint_site_links.py`, reading the carried `canary-local/devices/site_contract.json`), US spelling (`scripts/lint_spelling.py`), the fleet-not-bird-word rule (`scripts/lint_fleet_word.py`), tamper-evident and never the "-proof" form, on a device's own strings as much as in a doc (`scripts/lint_tamper_word.py`), no committed compiled binary (`scripts/lint_no_binaries.py`), dictionary sync (`scripts/lint_dictionary_sync.py`), agent-entrypoint drift (`scripts/gen_agent_entrypoints.py --check`), Apple Home doc drift (`scripts/gen_apple_home_docs.py --check`), the compliance maps and their generated tables (`scripts/lint_compliance_map.py`, `scripts/gen_compliance_tables.py --check`), no-impersonation, feature-flag hygiene, build-matrix sync, app-version sync, BOM schema, manifest-owned CAD knobs (`docs/hardware/enclosure/gen_cad_params.py --check`), the derived display env list (`firmware/scripts/flavor_envs.py --check-workflows`), the firmware SBOM (`scripts/gen_firmware_sbom.py --check --validate`), no committed benchmark number (`scripts/lint_bench_rows.py`), the `scripts/tests` suites (among them the security-docs claims gate and the hub plan's prose gate), and more. It is unfiltered, so a check whose input is prose anywhere in the tree runs here. The most-tripped ones are tabled in [`AGENTS.md`](../AGENTS.md) ("CI gates you will trip"). |
| **Kernel (Rust)** | `rust.yml`, `fuzz.yml`, `codeql.yml`, `sbom.yml`, `c2pa-interop.yml` | `cargo test`/`clippy`/`doc` across feature combinations, fuzz targets, static analysis, supply-chain SBOM. `c2pa-interop.yml` is weekly and never a required check: it builds the stock `c2patool` from source at a pinned release and holds what it displays for the C2PA profile fixture to a committed record (`scripts/c2pa_interop.py`; `docs/design/c2pa_export.md` §2.7). |
| **Firmware** | `firmware.yml`, `csi_module_disable_matrix.yml`, `ram_audit.yml` | Every flavor/env builds; the CSI module-disable matrix; RAM budget. |
| **Lab / emulator drift** | `canary-local.yml`, `emulator-dist-refresh.yml` | Firmware → WASM boots in a browser; the "Dist drift check" byte-compares the committed `canary-local/emulator/dist/` bundles, and the page-logic tests catch a stale `fw_version` stamp; the page-logic job also fails when a node or python3 test reads a file outside the workflow's path filter (`scripts/check_path_filter_reads.py`; python3 existence checks and shell reads are not recorded). The full stale-dist playbook is in [`GENERATED_FILES.md`](GENERATED_FILES.md); the short form is `canary-local/AGENTS.md`. |
| **Container images** | `container-images.yml`, `docker-sidecar.yml`, `addon-image.yml` | Detailed in the next section. |
| **Apps & release** | `desktop-*.yml`, `ios-*.yml`, `tvos*.yml`, `flasher-release.yml`, `firmware-release.yml`, `release-*.yml` | The build/publish pipelines. Operator's guide: [`RELEASE_BUTTONS.md`](RELEASE_BUTTONS.md); lessons: [`.github/RELEASE_LESSONS.md`](../.github/RELEASE_LESSONS.md); targets are declared in `.github/release-targets.yml`, not in workflow YAML. |
| **Freshness & guards** | `board-facts-freshness.yml`, `homeassistant-freshness.yml`, `homeassistant-mirror.yml`, `features-dashboard-guard.yml`, `release-latest-guard.yml`, `workflows-lint.yml` | Scheduled and structural checks that fail when generated or pinned facts drift from their sources; `homeassistant-mirror.yml` is the one that *pushes* — every main change under `custom_components/securacv/` becomes a PR in the HACS mirror (needs the `MIRROR_PAT` secret; without it the run stays green and raises one issue). |

## Container build validation

Container images are built and smoke-tested in CI — a green build is required
before changes to an image or the crate it packages can merge:

- **`witnessd` image** (root `Dockerfile`):
  `.github/workflows/container-images.yml` builds the image on every PR/push
  touching it and asserts every shipped binary loads with no missing shared
  libraries and that the healthcheck's `curl` is present.
- **Frigate sidecar** (`docker/sidecar/Dockerfile`):
  `.github/workflows/docker-sidecar.yml` lints the scripts, validates the
  compose files, runs a full end-to-end test against a live broker, and
  publishes to GHCR on main/tags.
- **Home Assistant add-on** (`privacy_witness_kernel/Dockerfile`):
  `.github/workflows/addon-image.yml` builds amd64 (+ aarch64 on main/tags,
  each natively on a runner of its own architecture — no QEMU), publishes to
  GHCR, and verifies every declared arch is anonymously pullable. The verify
  gate cross-probes with the workflow's own token so it can say *which* way
  an arch is uninstallable: a package nobody made public (exit 3), a tag the
  build never pushed (exit 4), or undetermined (exit 1).

To reproduce the witnessd build locally:

```bash
docker build --build-arg CARGO_FEATURES=rtsp-gstreamer -t witnessd:ci .
```

This confirms the deployable artifact can be built with RTSP support while
keeping the runtime surface limited to the Event API.
