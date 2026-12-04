# CI ground rules

The `.github/workflows/` tree is code, and it has invariants. They are
**machine-enforced**: `workflows-lint.yml` runs actionlint (syntax, shell,
expressions) *and* `.github/scripts/ci_policy_check.py` (this policy) on
every PR that touches CI. A new workflow that skips a rule fails its own
introducing PR — the rules below can't rot by forgetting.

## The rules

| # | Rule | Why |
|---|------|-----|
| R1 | Every workflow declares `permissions` (top-level or per-job) | Least-privilege `GITHUB_TOKEN`, always explicit — a workflow that needs `write` says so where reviewers see it |
| R2 | Every job sets `timeout-minutes` | A hung job otherwise burns the 360-minute default. Pick ~2–3× the healthy runtime — the timeout is a circuit breaker, not a race |
| R3 | Push/PR workflows declare a `concurrency` group. **Tests:** `group: <name>-${{ github.ref }}-${{ github.event_name == 'pull_request' && 'pr' \|\| github.sha }}` + `cancel-in-progress: ${{ github.event_name == 'pull_request' }}` — PR runs collapse per branch, every main commit gets its own group. **Publishers** (releases, GHCR, Pages, label sync, the HACS mirror push): `group: <name>-${{ github.ref }}` + `cancel-in-progress: false` (or a condition that excludes the publish path), listed in `ci-policy.yml → main_queue_ok` — publishes queue in order and are never killed mid-upload. Never a bare `cancel-in-progress: true` on anything that runs on a branch push | Two failure modes, both silent. A bare `true` cancels **main**: a burst of merges kills each build before it reports, and main's state goes unknown while merely looking busy (firmware.yml, 2026-07-24). And `false` only protects the *running* run: GitHub keeps one **pending** run per group and a third arrival evicts the one waiting, so with a shared per-ref group a main commit can go unverified while looking merely queued. Per-commit groups close that gap; a queued *publish* being superseded by a newer publish is fine, which is why publishers stay per-ref. A canceled build reads the same as an unfinished one. Exemptions: `ci-policy.yml → publish_cancel_ok` / `branch_cancel_ok` / `main_queue_ok`, each with a reason |
| R4 | Action refs are pinned to a tag or SHA — never `@main`/`@master`, never docker `:latest` | A mutable ref can change under a release run; third-party actions with secrets access get SHAs |
| R5 | `pull_request` workflows are path-filtered | Unrelated PRs shouldn't pay for your workflow. Repo-wide checks that are unfiltered *on purpose* are listed in `ci-policy.yml → unfiltered_ok`, each with a reason |
| R6 | `push` and `pull_request` path lists are identical | Copy-paste drift between the two silently makes main verify different things than PRs |
| R7 | A paths filter includes the workflow's own file | Editing a workflow must run it — the classic "merged a broken workflow that never triggered" gap |
| R8 | Third-party actions (any owner outside `actions/` and `github/`) are pinned to a full commit SHA with a `# <version>` comment | A tag is a mutable ref in someone else's hands — a compromised or careless owner can move it under a run that holds secrets. SHA pins make the supply chain content-addressed; Dependabot bumps the pin and comment together. Exemptions: `ci-policy.yml → third_party_tag_ok`, each with a reason |
| R9 | A job that runs Python — `python3`, `pip`, `ruff`, `mypy`, `pytest`, directly or through a script — has an `actions/setup-python` step, normally `python-version-file: pyproject.toml`, placed right after checkout | The runner image's `python3` is whatever `ubuntu-latest` ships this month and it moves under you (24.04 went to 3.12 while `pyproject.toml` targets 3.11), and packages that merely happen to be preinstalled there (PyYAML) are not on the setup-python interpreter — so a job `pip install`s what it imports. `pyproject.toml`'s `requires-python` is the ONE interpreter range for the repo's tooling (a floor and a ceiling: the versions the tests have actually run on — setup-python picks the newest release inside it, so an open floor would drift to whatever CPython shipped last month): move it there and every job follows. A job that needs a specific interpreter (PlatformIO, the Vela compiler) may pin `python-version` explicitly and says why in a comment. The checker sees commands in `run:` blocks, and refuses an explicit `python-version` with no reason comment on its line or above it inside the same step (a `${{ }}` expression is exempt: the reason lives where the value is chosen); a Python call hidden inside a shell script is on the reviewer, and so is whether the comment is a real reason. Exemptions: `ci-policy.yml → system_python_ok` (`<workflow>.yml:<job>`) |
| R10 | Toolchain setup is a composite action under `.github/actions/` — PlatformIO (`setup-platformio`), the Arduino CLI + ESP32 core (`setup-arduino-esp32`), the Emscripten SDK (`setup-emsdk`), libseccomp (`setup-libseccomp`), the WASI sysroot for the Lab's wasm32-wasi core builds (`setup-wasi-sysroot`, its clang version an input), the AppImage bundler's tools and runtime for the two desktop apps' Linux release builds (`pin-appimage-tools`, each sha256-pinned in its `pins.txt`, run before and verified after every Linux `tauri-action` step), and the freshness workflows' open-or-comment issue (`issue-dedup`). A job passes its pins and cache key as inputs; it never `pip install`s PlatformIO or fetches emsdk in a `run:` block | The same setup used to be typed into four PlatformIO jobs, two emsdk jobs and nine cargo jobs, and copies drift: a fix (an interpreter pin, a cache path, the emsdk activation-every-run rule) lands in one and not the others, and the emulator refresh workflow's whole promise — byte-identical output to the CI rebuild — depends on the two being the same steps. The checker catches the easy half (an inline PlatformIO install or emsdk fetch); a new toolchain hand-rolled somewhere else is on the reviewer. A composite action that runs Python carries its own `actions/setup-python` step (R9 counts it for the calling job). Exemptions: `ci-policy.yml → inline_toolchain_ok` |
| R11 | No workflow names the floating `ubuntu-latest` runner label, in any case or as the head of a larger-runner label (`ubuntu-latest-8-cores`), anywhere outside a job's steps: `runs-on` in any form, a matrix value it reads, an input default or option, a reusable call's `with:`, any other job or workflow key. A job pins the image it was tested on (`ubuntu-24.04`) with a reason comment. Comments and `run:` scripts are free (a step cannot choose its runner) | The label moves to a new Ubuntu image under every job at once (26.04 from 2026-10-19), so an image move would change every job unreviewed; pinned, moving images is a deliberate change a reviewer sees (sweep CI11). Checked on the repo's own workflow files, in the checker's `main()`. Exemptions: `ci-policy.yml → ubuntu_latest_ok` (workflow file names), temporary, each naming the open change that owns the file, and it should be empty; a listed file that no longer names the label fails until its entry is deleted, since a stale exemption would let the label back in unseen (sweep CI18) |
| R12 | A workflow triggered by `workflow_run` with a `branches:` filter checks where the triggering run came from, in the `if:` of every job that can start on its own: `github.event.workflow_run.event == 'push'`, or `github.event.workflow_run.head_repository.full_name == github.repository`. A job that only `needs:` another is skipped with it, unless its `if:` calls a status function that runs regardless | The filter matches the triggering run's head branch **name**, and a pull request from a fork's branch called `main` carries it: a stranger's PR could start the staging deploy (`backoffice-deploy.yml`) and a macOS build (`ios-selfheal.yml`). Checked by `check_workflow_run_origin`; cases in `.github/scripts/test_ci_policy_workflow_run.py` |
| R13 | A job that restores a cargo build cache holding this repository's own crates runs `.github/scripts/touch-own-crates.sh` as the very next step. Two caches hold them: a `Swatinem/rust-cache` whose `workspaces:` directory builds a crate it takes by `path` from outside that directory (the Flasher and the Lab take `hub-core`, `hub-io` and `flash-engine` that way; the action drops the builds of the crates inside the directory before it saves and keeps the rest, or keeps all of them when told `cache-workspace-crates: true`), and an `actions/cache` that lists a `target` directory or a path inside one (`fuzz.yml`) | Cargo judges a path crate by file times: its build is fresh while no source is newer than it. A cache another run saved after this job's checkout holds builds newer than these sources, whatever tree they were built from, so cargo compiles nothing and links that run's code. On 2026-11-25 a pull request's `cargo test` failed that way against main's `hub-io`, compiled 13 seconds after the pull request's checkout and restored a minute later (RELEASE_LESSONS 2026-12-04). The same race can pass a crate that does not compile, and a release build is not exempt. The script gives every tracked `*.rs` and `Cargo.toml` the time of the moment it runs, so no restored build can be newer; it costs nothing a run did not already pay, since a checkout is newer than any cache saved before it. "The very next step" is checked instead of "before the first cargo command" because a release builds through an action, where no `run:` names cargo. Which crates a directory takes from outside is read from the manifests, and a `${{ matrix.<key> }}` in the directory is expanded over the job's matrix; a directory or manifest the checker cannot read binds the rule. Checked by `check_own_crate_caches`; cases in `.github/scripts/test_ci_policy_check.py`, the script's own in `test_touch_own_crates.py` |

Exemptions live in `.github/ci-policy.yml`, never in the checker — each
one carries a comment saying why. Run the checker locally with
`python3 .github/scripts/ci_policy_check.py` (needs `pyyaml`).

**What a path filter must cover (R5, R6).** A check whose input is prose,
or files anywhere in the tree, belongs in `lint.yml` (unfiltered,
`ci-policy.yml → unfiltered_ok`). A test in a filtered workflow lists every
file it reads outside the workflow's own trees in both path lists (R6) —
otherwise an edit to that file alone runs nothing, and the red lands on the
next unrelated PR. The first half is on the reviewer. The second is
machine-checked for three jobs so far, canary-local.yml's logic tests,
viewer.yml's `viewer` (the offline viewer, the Home Assistant cards and the
break-glass console, whose steps read the witness dictionary and the
break-glass page) and viewer.yml's `selftest-ui` (the WAP sketch's page
suites, whose `recovery_kit.test.js` reads two iPhone app files), through
`scripts/path_filter_reads/`. In each armed test step (five in
canary-local's job and in `selftest-ui`, seven in `viewer`, whose
`gen_timeline_parity.mjs --check` and `build.mjs --check` are recorded
but are not `node --test` suites, so its gate reports five suites) every node
process records the repo paths it opens, stats, lists or only
checks for existence, and every python3 process the paths it opens and
lists: CPython raises no
audit event for a stat or an exists check, so a python3 existence check is
not seen. The step after them, `scripts/check_path_filter_reads.py`, fails
on any recorded path outside the `pull_request` list, naming the test, the
file, the test's line (a static ES `import` has none) and the line to add. It
also fails on a suite that left no record of its own. Arming another
workflow is the same env block on its test steps and the same step after
them (the checker's docstring). Not recorded: reads by shell tools and git
(the Witness Wall step's `cmp`), children started with a replaced
environment or python3 -I / -E / -S, canary-local's drift-step generators,
which read further (`gen_flash.py` reads `firmware/canary/**`), and every
other filtered workflow.

## Speed & cost conventions

- **Arduino/ESP32 builds** go through the shared composite action
  `.github/actions/setup-arduino-esp32` — it caches the >1 GB ESP32
  toolchain (one cache entry per pinned core; a row that floats names
  its major with `core-line` and rotates weekly, so it follows the line
  it ships on and never crosses to the next major unasked) and installs
  libraries fresh
  (small on purpose, so lib changes never fragment the toolchain cache).
  It restores before the install and saves right after it, so each key
  holds its own core even when one job installs three, and an exclusive
  row clears the packager tree before its restore, never after it
  (RELEASE_LESSONS 2026-11-04 (b)). A profile build's own core lives under
  `~/.arduino15/internal/`, which that cache leaves out: `firmware.yml`'s
  display leg caches it under a sketch.yaml-keyed entry of its own. Every path-filtered workflow that runs
  it lists `.github/actions/setup-arduino-esp32/**` in its filters.
  Never hand-roll `arduino-cli core install` in a workflow.
- **PlatformIO** jobs go through `.github/actions/setup-platformio`
  (interpreter, `~/.platformio` cache, one `pip install`); the caller
  passes the cache key — keyed on the relevant `platformio.ini` set (see
  firmware.yml) — and, on a signing path, exact version pins as inputs.
- **The Emscripten SDK** comes from `.github/actions/setup-emsdk` (pinned
  version in the cache key, activated on every run); **libseccomp** from
  `.github/actions/setup-libseccomp`; **the WASI sysroot** (Ubuntu's
  wasi-libc, libc++, libc++abi and compiler-rt for wasm32, for one clang
  version) from `.github/actions/setup-wasi-sysroot`; a scheduled workflow
  that must tell a human something opens or refreshes ONE issue through
  `.github/actions/issue-dedup`. Rule R10 above.
- **Rust** jobs use `Swatinem/rust-cache@v2`. Where the cached crate takes
  another of ours by `path` from outside its own directory, the step after
  the cache runs `.github/scripts/touch-own-crates.sh` (rule R13 above): the
  action keeps that crate's build, and cargo would otherwise trust a build
  newer than this checkout over the checkout. Cargo *tools* built from
  source (`cargo install <tool>`) cache the built binary. A pinned tool keys
  the cache on its version: `sbom.yml` installs cargo-cyclonedx with
  `--version "$CARGO_CYCLONEDX_VERSION" --locked` and caches it under
  `cargo-cyclonedx-<version>-<os>`, so the key moves only when the version
  does. The version comes first because actions/cache falls back to a prefix
  match on a key it misses, and a key that ended in `0.5.1` would match
  `0.5.10`'s. A cold cache rebuilds the same release: GitHub drops an entry
  unused for 7 days, and an entry a pull request saved is not visible to
  main. A tool that takes crates.io latest keys it on the ISO week, so
  "latest" never goes stale longer than that: `audit.yml`'s cargo-audit and
  cargo-deny (`cargo install <tool> --locked`, key `<tool>-<os>-<week>`).
  `fuzz.yml`'s cargo-fuzz follows neither: it takes latest, cached with the
  fuzz build under a key on `Cargo.toml` and `fuzz/Cargo.toml`, so its
  "latest" moves only when one of those does.
- **Node** jobs installing from a lockfile use `setup-node`'s
  `cache: npm` with an explicit `cache-dependency-path`. A job that runs
  node at all (`node --test`, a `.mjs` generator, `npx`) sets it up with
  `actions/setup-node@v7` — the image's node moves with the image, like
  its `python3` — on `node-version: "22"` (the major the page and host
  tests run) unless a comment says why. One job is on `20` with no
  reason written down yet: `sbom.yml` (`generate-sbom`). It is the known
  exception until someone moves it or writes the reason next to the pin.
  (The two app releases, `desktop-release.yml` and
  `desktop-flasher-release.yml`, moved to `22` on 2026-10-09, so a shipped
  bundle is built on the Node its PR checks ran.) Not machine-checked yet;
  the reviewer holds it.
- **One-off big downloads** (Emscripten SDK, Playwright Chromium) get an
  `actions/cache` entry — pinned-version keys for pinned tools, weekly
  keys for floating ones (see canary-local.yml).
- **Expensive matrix legs skip PRs when a cheaper leg gives the signal**
  (e.g. addon-image builds amd64-only on PRs; the aarch64 build runs on
  main/tags where the multi-arch push happens).
- **Multi-arch images build each arch natively** — `runs-on:
  ${{ matrix.runner }}` with `ubuntu-24.04-arm` for arm64, never QEMU on an
  x86 runner. A Rust build under emulation is an order of magnitude slower:
  the add-on's aarch64 leg hit its 90-minute timeout on six consecutive main
  runs before it moved to the native runner.
- Main pushes are **never canceled, and never evicted from a queue** — full
  signal per main commit is a repo convention; only superseded PR runs get
  canceled, and test workflows give each main commit its own concurrency
  group (R3) so a burst of merges cannot drop one.
- **Python jobs bring their own interpreter** (R9): `actions/setup-python@v7`
  with `python-version-file: pyproject.toml` right after checkout, then
  `pip install` whatever the job imports beyond the stdlib. Nothing runs on
  the runner image's `python3`.

## Adding a new workflow — checklist

1. `permissions:` block (usually `contents: read`).
2. `concurrency:` — a test: `group: <name>-${{ github.ref }}-${{
   github.event_name == 'pull_request' && 'pr' || github.sha }}` and
   `cancel-in-progress: ${{ github.event_name == 'pull_request' }}`; a
   publisher: `group: <name>-${{ github.ref }}`, `cancel-in-progress:
   false`, plus a `main_queue_ok` entry saying why order matters.
3. `timeout-minutes` on every job.
4. Path-filter `push`/`pull_request` identically, and include
   `.github/workflows/<your-file>.yml` in the filter — and every file a
   test in it reads outside those paths (above).
5. Pin `actions/`/`github/` actions to a major tag; pin every other
   action to its 40-hex commit SHA with a `# <version>` comment
   (resolve with `git ls-remote … 'refs/tags/<tag>^{}'`).
6. Runs Python? `actions/setup-python@v7` with `python-version-file:
   pyproject.toml` right after checkout, and `pip install` what it imports.
7. Reuse the caching patterns above instead of inventing new ones.

8. Provisioning a toolchain? Use (or extend) the composite action that owns
   it (R10) instead of pasting its steps.

The policy check tells you about 1–6 and the easy half of 8 on the PR if
you forget; 7, and the files-a-test-reads half of 4, are on the reviewer.
