# Release & packaging lessons — every app target

Read this before touching **any** app build/release workflow: the SecuraCV
Flasher, the Lab, and the mobile/TV targets (**iPhone, iPad, tvOS, Mac**).
It applies to every `*-release.yml` and the "Update everything" launcher. Each entry is
a real failure we paid for once — the point is to never pay for it twice, on
any platform.

> **For AI agents:** this file is the canonical home for build/release lessons.
> `.github/AGENTS.md` points here, and an agent greps this file for its target
> rather than reading all of it.
> When a release/packaging bug is fixed, **append a dated entry here** in the
> same shape (symptom → cause → fix → applies-to), and generalize it to the
> other app targets rather than fixing only the one that broke.

## 2026-12-28 (b) — Two test suites wrote made-up reports onto the run's page, and every job was green

- **Symptom:** run with `GITHUB_STEP_SUMMARY` set, as every runner step is, `scripts/tests/test_c2pa_interop.py` appended a block reading "observed with: `c2patool 0.0.1` (confirmed: false) … anchored: **Trusted**" and `.github/scripts/test_dev_channel.py` appended ten "Dev channel (fw-dev-latest)" reports, one of them "fw-dev-latest now carries fw-v2.4.18's ota and flash manifests (6 file(s))". No such tool ran and no such release exists. Every test passed, so nothing was red. Seen by pointing the variable at a scratch file, not read off a run's page.
- **Cause:** each script's `main()` appends its report to `$GITHUB_STEP_SUMMARY` when the variable is set, and a test that calls `main()` in-process inherits the runner's environment, where the variable names the summary of the step running the tests. Each suite had one test that dealt with the variable (one removed it, one pointed it at its own file) and others that called `main()` without doing either.
- **Fix:** both modules take the variable out of the environment in `setUpModule` and put it back in `tearDownModule`, and the one test of the report sets it itself. The two steps that run the suites (`lint.yml`'s `scripts/tests` step, `workflows-lint.yml`'s `.github/scripts` step) now end with `.github/scripts/step_summary_untouched.py`, which fails when the step's own summary file is not empty; it is a Python line because a shell test of `"$GITHUB_STEP_SUMMARY"` names a runner variable, which makes `scripts/gates.py` list both suites as steps it cannot run (`test_gates.py` holds that). Both whole suites were then run with `GITHUB_STEP_SUMMARY`, `GITHUB_OUTPUT` and `GITHUB_ENV` pointed at scratch files: nothing is written to any of the three.
- **Applies to:** any script that writes `$GITHUB_STEP_SUMMARY`, `$GITHUB_OUTPUT` or `$GITHUB_ENV` and has a test that runs it with the runner's environment, in-process or as a subprocess without an `env` of its own. The other summary writers today are `canary-local/tools/mirror_release.py` (its tests do not reach the write) and `firmware/scripts/check_manifest_completeness.py` (no test). The guard covers the two `discover` steps only: a suite that another step runs has none, and a step that writes a summary on purpose cannot end with it.

## 2026-12-28 — A snapshot pull request opened by hand was green for two days, and the automation's next run took its checks away

- **Symptom:** #2114, opened by hand on 2026-12-26 from `bot/homeassistant-freshness` (the weekly Hub snapshot; this repository does not let Actions open pull requests, so the run files an issue with a compare link), was green on its head. On 2026-12-28 at 14:42 UTC it had a new head and no checks: seven `pull_request` runs created by `github-actions[bot]`, each at `action_required` with no job started. No person had pushed.
- **Cause:** the weekly run rebuilds its branch and force-pushes it whenever its refreshed snapshot differs from main's (`git push -f origin "$BRANCH"`, with `secrets.FRESHNESS_PAT || github.token`), and the secret is not set. A push made with the default token to a branch that has an open pull request is the approval gate of entry (u) (2026-07-31): the runs are created and parked until a person approves them. `bom-pricing.yml` pushes `bot/bom-pricing` the same way every night. So a pull request opened from either branch keeps its checks only until the next scheduled run, and entry (u)'s remedy, a push from a contributor's own token, does not last on a branch the next run force-pushes over.
- **Fix:** the automation's commit carried unchanged on a contributor branch as its own pull request (#2116: every check ran and passed, merged), and #2114 closed with a note that names it. The agent approved no run: approving a parked run is a person's decision. The seven parked runs were never approved and now read `failure`, still with no job.
- **Applies to:** both snapshot workflows, and any pull request opened by hand from a branch a workflow pushes. Merge it before that workflow's next scheduled run (a day for the BOM snapshot, a week for the Hub's), or open it from a contributor branch that carries the automation's commit. The workflows' own comments say a `FRESHNESS_PAT` secret lets the run open its pull request and have checks report on it; that path has not been exercised here. And "no checks on the head" two days after a green run is this gate, not slow CI, which is the reading entry (u) already warns about.

## 2026-12-26 (b) — A test failed one run in three thousand, and the cause was a lock its fork had inherited

- **Symptom:** on 2026-12-12 a repeat of the kernel's `module_runtime` tests lost one run in about 3,000 to "sandbox: child did not reply within 45s; killed", each time in `sandbox_blocks_changing_the_parents_limits_and_scheduling`. Nothing else in the run was wrong, and the next run passed.
- **Cause:** `run_in_sandbox` forks without exec. The child is a copy of the one thread that forked, and of every lock as it stood at that instant: a lock another thread held stays held in the child, where no thread is left to release it. glibc resets its own locks in the child (the allocator's, for one). Rust's standard library resets none of its own. The test started a `std::thread` inside the child, to show that the filter still lets a thread through, and a Rust thread takes a process-wide lock as it starts and as it ends (the table behind the stack-overflow handler). libtest runs each test on a thread of its own, so threads start and end all through a run; when the fork landed while one of them held that lock, the child's new thread waited on it until the parent's deadline. Three loops of the test binary at once, 12 test threads each, lost 6 runs in 4,641, and a gdb dump of each hung child shows the same frames: `thread_start`, `stack_overflow::Handler::new`, `thread_info::set_current_info`, `Mutex::lock`.
- **Fix:** the test starts its thread through `pthread_create`, which is what the filter's `clone` rule has to let through and takes none of the standard library's locks. The child switches the `log` macros off (the logger writes to a std stream under that stream's lock, the same hazard, and the Frigate adapter's parse closure logs inside the call) and catches a panic instead of unwinding into the caller's frames. 18,000 runs under the same filter afterward lost none. `run_in_sandbox`'s doc comment lists the three locks known to stop a child (a thread's start and end, the std streams, the panic hook's) and says the list is not closed. Whether the filter should refuse threads, or the sandbox stop forking without exec, is backlog A154.
- **Applies to:** every fork without exec from a process that has more than one thread, and a test binary is always such a process: the sandbox and its callers (`src/module_runtime/`, `src/adapter/`), any test that forks, a `pre_exec` closure on `std::process::Command`. Between the fork and an exec or `_exit`, call nothing that takes a lock another thread can hold: start no Rust thread, print and log nothing, build no lazy static. And for any failure that comes once in thousands of runs: the rate is the width of a window something falls into, and a re-run says nothing about the window. A loop that runs the test until it hangs and then dumps the hung processes (the `/proc` files and a gdb backtrace of every thread) named the lock on its first hang.

## 2026-12-26 — The lane pinned one release of the thing under test, and installed whatever was newest under it

- **Symptom:** both cells of `python.yml`'s "real Home Assistant" lane failed at fixture setup, all 168 tests in each, on Dependabot's ruff and mypy bump (#2103): `AttributeError: <module 'habluetooth.util'> does not have the attribute 'recover_adapter'`, raised where the plugin's Bluetooth fixture patches it. The diff had touched two linters. The lane runs only when its paths change, so main's last run, a week old, was green.
- **Cause:** `requirements_test_ha.txt` pins the pytest plugin and the plugin pins one Home Assistant release with `==`; the lane's comments called that the core the lane runs on. It fixed the core and its direct requirements. `home-assistant-bluetooth` asks for `habluetooth>=4.0`, and `pip install -r` resolved that to 10.0.1, three majors past the 7.1.2 the pinned core was built with. Home Assistant carries a release's pins in `homeassistant/package_constraints.txt` inside its own wheel and applies them itself whenever it installs an integration's requirements; a plain `pip install` of the wheel never reads the file. Ten installed packages were off those pins the day the lane broke, and it had been green on such trees since it was written.
- **Fix:** `scripts/ha_lane_install.py` installs the plugin alone, then the core it names alone, then everything with `-c` the constraints file from that core's wheel, and fails if a package the file pins is installed at another version. One path serves both cells and the local install; `scripts/tests/test_ha_lane_install.py` holds it and refuses any other install of the lane in the workflow. The file is not a lock of the whole tree: what it states as a range or does not name still resolves by range, as in any install of that core.
- **Applies to:** every lane that pins a release of a framework and builds the tree under it with a bare resolver (pip without constraints, npm without a lockfile, cargo without `--locked`): the pin names the top of the tree, and the rest moves with the calendar. Ask where the framework keeps its own pins and install under those. And a path-filtered workflow with no schedule meets such a break on the next unrelated pull request that touches its paths: read the red check's log before the diff.

## 2026-12-19 (c) — A test held two lockfiles to one release, and the updater proposed them one at a time

- **Symptom:** Dependabot's `mdns-sd` 0.23.0 for the Flasher (#2090) failed "mDNS browse: the Lab's fleet_scan is the Flasher's, in lockstep" (expected 0.23.0, the Lab still locked 0.22.1). Its 0.22.1 had failed the same way one app at a time (#2063, #2064), and 0.22.0 before that (#2017). Each release needed a pull request written to carry both apps, and Dependabot's own stayed red until one was.
- **Cause:** `canary-local/tests/desktop_parity.test.js` holds the two apps' lockfiles to one release of the crate, and `.github/dependabot.yml` had one cargo entry per app. An entry is the unit Dependabot proposes in: it opens a pull request per entry, or per group inside one, so the Flasher's bump and the Lab's could only arrive apart, and neither passes alone. The test and the configuration were each right, and together they could not produce a green pull request.
- **Fix:** one entry with `directories` for both apps and a group for the crate, listed before the catch-all group and with no `update-types` (the minor/patch group leaves a 0.x minor release out as breaking, which is how #2090 came alone). A group in an entry with several directories is one pull request across them: the github-actions entry has worked this way since #2012. `scripts/tests/test_dependabot_cargo.py` fails when the entry stops serving the test, and when a committed `Cargo.lock` has no entry or two.
- **Applies to:** every gate that holds two files to one value when a bot edits those files (a lockstep twin, a crate shared by several lockfiles, one app's version files). Check that the bot can propose, in one pull request, the change the gate accepts. If it cannot, its pull requests are red by construction and a person carries each one. Not yet seen: Dependabot reads its configuration from the default branch only, so the next `mdns-sd` release is the first run of the merged entry, and the two apps' minor/patch updates now arrive together too.
- **A second case, open that day and not swept for (2026-12-26):** the Home Assistant app's four base images are one Alpine release (`privacy_witness_kernel/tests/test_base_image_pins.py`), and Dependabot proposes each image alone: `library/alpine` 3.25 for the two plain stages had been red since 2026-12-12 (#2068), as 3.24 was before it (#1979). No grouping helps there, because the other half does not exist until Home Assistant publishes its bases for the release. The fix is the other one: the bot's entry leaves out the move that cannot pass (`ignore`, the change of release only, so digests still arrive), and its proposal for the half that comes later is the signal to move all four by hand. `scripts/tests/test_dependabot_docker.py` holds that to the Dockerfile. After writing an applies-to line, read the open queue for it the same day.

## 2026-12-19 (b) — Three fuzz targets went in green, and the nightly hunt was cut off every other night

- **Symptom:** from 2026-12-12 the scheduled "Fuzz" run ended canceled on four nights of eight, each time at 90 minutes inside "Fuzz each target, seeded" with the last target unfinished; the other four ended green within four minutes of the limit. No pull request showed it, and on those nights "Upload any crashing input" was skipped.
- **Cause:** the hunt gives every target five minutes, and `cargo fuzz run` built each target as the loop reached it (about 75 seconds each, one after another), so the job takes about 6¼ minutes a target on top of the kernel's build. Eleven targets were about 73 of the job's 90 minutes. The custody core added three, and every check on that pull request was green, because the hunt runs on a schedule and on dispatch and never on a pull request: nothing that ran on the change knew the job's budget. A job that reaches `timeout-minutes` is canceled, not failed, and a step with `if: failure()` is skipped on a canceled job, so the step that keeps the evidence was skipped on exactly the nights the job was in trouble.
- **Fix:** the job builds every target once before the loop, its limit is the policy's 120, and the fuzz step does the sum before it fuzzes anything: a list or a `minutes_per_target` the limit cannot hold is refused with the minutes that would fit. The upload's `if:` asks for a canceled job as well as a failed one (`fuzz.yml` has the form, and the spelling lint lets GitHub's status function through in a workflow file, the call only). `.github/scripts/test_fuzz_hunt_budget.py` runs that step's own script against a stand-in `cargo` and the committed target list, on every pull request that touches `fuzz/Cargo.toml` or the workflow. Pointed at the pull-request job's seed replay, the same tests found a `for` over a failed list there as well, and a `find` under pipefail that ended the step red for a target with no seeds, one line above the warning written for it.
- **Applies to:** every job that only a schedule or a dispatch runs and whose work grows with a list someone else edits (targets, envs, devices, lockfiles): its budget is checked by something that runs on the pull request that grows the list, or by nothing. And every step that keeps evidence after a step that can run long (`upload-artifact`, a log dump): `failure()` does not cover a timeout, so the condition names the canceled case as well. Entry (w) of 2026-07-31 is the same cliff on a job that did run on pull requests.

## 2026-12-19 — Each optional feature built alone, and two of them together could not open a TLS connection

- **Symptom:** nothing failed. On main, `cargo test --features api-tls,tsa --lib tls_active` fails four of seven with rustls's "Could not automatically determine the process-level CryptoProvider from Rustls crate features", and a kernel binary built with any `ureq` feature panics the same way when its MQTT client connects to a TLS broker. It came to light only because rustls 0.23.49 deprecated the constructors that resolve a provider that way, and Dependabot's update (#2087) went red on the deprecation under `clippy -D warnings`.
- **Cause:** Cargo unifies a crate's features across the whole build. The kernel asks rustls for `aws_lc_rs` and `ureq` 3.5 asked it for `ring`. With either alone rustls picks that one; with both it refuses to choose, at run time, at the first call that needs a provider. `rust.yml`'s optional-feature job compiles each feature by itself, which is its design, so no job ever built a TLS listener together with a `ureq` feature, and the test filters that run under the `ureq` features (`relay::`, `surface::`, `--test log_anchor_cli`) reach no TLS code.
- **Fix:** the kernel's own listeners name their provider (`transport::tls_crypto_provider`), which is also what the deprecation asks for, and `ureq` 3.6 asks rustls for aws-lc-rs too, so #2087 takes ring out of the build. `cargo tree -e features -i rustls --features api-tls,tsa` shows which providers a build holds in a second; that is how both lockfiles were read. Backlog CI39 is the guard that follows the update: deny rustls's `ring` feature in `deny.toml`, whose graph is read with all features.
- **Applies to:** every crate here that reaches rustls from two directions: the kernel, the hub writer and the Flasher (`ureq` beside `reqwest` and the updater plugin, CI38), the Lab. A per-feature compile gate proves that each feature builds. It does not prove that a binary holding two of them runs. A property of the whole dependency graph (one crypto provider, one allocator, one async runtime) wants a check on the graph (`cargo deny`'s feature bans, `cargo tree -e features`), not a matrix of feature pairs.

## 2026-12-12 — `cargo update -p` rewrote lockfile edges it was not asked about

- **Symptom:** fixing an advisory with `cargo update -p serde_json --precise 1.0.157` changed one line too many in three of the seven lockfiles: `bindgen`'s `"syn 3.0.10"` became `"syn 2.0.117"` in the kernel's, and `cssparser-macros`' `"syn 3.0.3"` became `"syn 2.0.119"` in both desktop apps'. The next one, `cargo update -p p521 --precise 0.14.1`, moved a `heck` edge and a `getrandom` edge instead. No package entry was added or removed either time.
- **Cause:** those crates accept two major versions of a dependency (`syn = ">=2, <4"`), and the lockfile holds both majors for other crates. Either edge satisfies the requirement, so a `--locked` build accepts both and a plain build leaves the lockfile alone. The committed lockfiles held those edges on the higher major, as Dependabot's bumps wrote them. The kernel's still does. The two desktop apps' `cssparser-macros` edge moved to `syn` 2 on main the same day, inside #1994, a custody pull request whose own `cargo update` (for `url` and `cookie`, 2026-11-24) had made that choice: this is how such an edge travels. `cargo update` (cargo 1.100.0) chooses again, even when the update changes nothing: `cargo update -p serde_json --precise 1.0.154` on main's lockfile, the version already in it, rewrote the `bindgen` edge and nothing else. Why cargo chooses a locked edge again was not traced.
- **Fix:** the bump was made as what it is: the package's `version` and `checksum` lines (the checksum is the `cksum` the crates.io index gives for that release), then `cargo metadata --locked` in the lockfile's directory, which fails when the new release requires something the lockfile does not hold. It did for the household checker's `ecdsa` 0.17.1, which needs `elliptic-curve` 0.14.2 or later; cargo's own update there moved exactly those two packages and no edge.
- **Applies to:** every lockfile bump made by hand in the seven lockfiles (an advisory fix, a yanked release). Read the diff before committing. One package is two lines, plus whatever the new release changes in its own dependency list. An edge that moved between two majors is cargo's second choice, not part of the fix: it changes which `syn` a build-time crate compiles against, in a pull request that says it patched an advisory, and the next automated bump may move it back. The four Dependabot pull requests open that day against the kernel's and the Flasher's lockfiles moved no such edge.
- **Seen again the same day:** `cargo update -p mdns-sd --precise 0.22.1` re-pointed fourteen crates' `"windows-sys 0.61.2"` edges to older `windows-sys` releases in the Lab's lockfile. In the Flasher's, that update and `-p getrandom@0.4.3 --precise 0.4.4` between them moved the same fourteen, `tempfile`'s `getrandom` edge to 0.3.4 and the `cssparser-macros` edge back to `syn` 3. In the hub writer's lockfile the `getrandom` and `sha2` updates moved nothing else. A lockfile that holds two releases of the bumped package names it by version in its edges (`"getrandom 0.4.3"`), so the hand edit there is three things: the package's `version` and `checksum`, every edge that names the old version, and whatever the new release changes in its own list (`getrandom` 0.4.4 requires `r-efi` 7).
- **Seen again 2026-12-28, where the two-line bump does not apply:** `cargo update -p zbus@5.18.0 --precise 5.19.1` (RUSTSEC-2026-0724) re-pointed fifteen edges in each desktop lockfile: fourteen `"windows-sys 0.61.2"` edges to older `windows-sys` releases, and `tempfile`'s `getrandom` edge. This bump cannot be made as two lines: 5.19.1 requires a newer `zvariant`, which requires a newer `zvariant_utils` and a new package, so six entries move and cargo has to write them. What worked: keep cargo's lockfile, then give every package entry that exists both before and after its old dependency list back, replacing only an edge that names a package the new lockfile no longer holds with the edge cargo wrote for that crate. `cargo metadata --locked` accepts the result and leaves it alone. Fifteen edges put back in each lockfile; what remains is the six entries and the edges that name them. That method is now `scripts/lock_put_back.py`: run it on the lockfile after the `cargo update`, and it prints each edge it puts back, asks cargo that question, and takes its own change back if cargo refuses (`--check` only reports). It first writes every entry of both lockfiles back out from its own reading and refuses a lockfile it does not reproduce byte for byte, so a cargo that changes the format stops it instead of being rewritten by it. It cannot tell an edge cargo re-chose from one moved on purpose between two releases that both stay; it prints the list for that reason.

## 2026-12-04 — A build cache saved after the checkout is newer than the checkout, and cargo links it

- **Symptom:** on 2026-11-25 `cargo check (src-tauri)` in "Hub Core" failed on a pull request with `error[E0425]: cannot find function decompress_into in module hub_io::xz` (`src/hub.rs:1221`). The pull request's own tree defines that function, at `desktop/hub-io/src/xz.rs:61`. The failing `cargo test` step printed one line of compilation, `Compiling securacv-flasher`: it never compiled the hub-io it was failing against. The check stayed red on that pull request for nine days.
- **Cause:** two runs of the same job, a minute apart. Main's push run found no cache, compiled hub-core at 03:36:37, flash-engine and hub-io at 03:36:50, and saved its cache at 03:37:20. The pull request's run had checked out at 03:36:37 and restored that cache at 03:37:47 (`full match: true`). `Swatinem/rust-cache` drops the builds of the crates inside the cached `workspaces:` directory before it saves and keeps everything else, and "everything else" includes the three crates the app takes by `path` from outside that directory. Cargo judges a path crate by file times: a build is fresh while no source is newer than it. Main's hub-io build was 13 seconds newer than the pull request's sources, so cargo linked main's hub-io, which had no such function, and compiled only the app. Nothing in the log says a cache decided the outcome; the timestamps of the two runs do.
- **Fix:** `.github/scripts/touch-own-crates.sh`, run as the step right after the cache restore, gives every tracked `*.rs` and `Cargo.toml` the time of that moment, so no restored build can be newer than the sources it stands for. It costs nothing a run did not already pay: a checkout is newer than any cache saved before it, so cargo rebuilt these crates on every run that did not race. Eight jobs restore such a cache and now run it: Hub Core's three, the Lab's crate check, both desktop release builds, and both fuzz jobs (`fuzz.yml` caches `fuzz/target` whole). `ci_policy_check.py` rule R13 finds them from the manifests, never from a list, and fails a workflow that restores such a cache with anything else as the next step. `test_touch_own_crates.py` rebuilds the failure on two small crates with the cargo in use, then the remedy.
- **Applies to:** every job that restores build output keyed on something other than the tree it is about to build, and the two release workflows first: a release build that raced a cache another run saved would have shipped that run's hub-core, hub-io and flash-engine under this tag's version, with every check green. The race runs both ways, so a green check on a crate that does not compile was as possible as the red one we got. When a check fails on a line the diff did not touch, and its log compiles less than the change should have made it compile, read the two runs' timestamps before the re-run button: a re-run would have passed and taught nothing. The remedy is only as good as cargo's rule: the day cargo stops judging by file times the script's own test says so, and R13 can go.
- **Run since:** both release workflows, build-only, on the branch that added the step (2026-12-04: the Flasher with `dry_run`, Actions run 47321852371; the Lab with `publish` off, run 47321856645). All four legs, macOS and Ubuntu, ran the step (`touched 301 tracked Rust sources and manifests`), compiled hub-core and flash-engine after it (hub-io too, for the Flasher), and built, signed and notarized their bundles. Nothing was published. The pull-request jobs ran the same script on Ubuntu and on Windows.
- **Open:** no leg of those runs restored a cache (`No cache found.`), and neither did any pull-request job that keeps a path crate from outside its directory. So they show the step under macOS's `touch` and `xargs` and a release build after it, not the race. The race and its remedy are shown only by the two-crate test, on the runner's cargo. The first release job to restore a cache and then compile hub-core after the step is the first to show it on a real build.

## 2026-11-20 — A row left on "latest" as an early warning took a new major, and every firmware PR went red

- **Symptom:** `Arduino CLI Build (Canary WAP)` failed on a PR that changed five strings: `canary_wap.ino:103: fatal error: mbedtls/sha256.h: No such file or directory`, with `Used platform esp32:esp32 4.0.0` at the end of the log. The same sources had built two days earlier. Nothing in the diff was near line 103.
- **Cause:** `firmware.yml`'s WAP PR row passes no `core-version` on purpose (`firmware/PLATFORMS.md`: the early warning that the next core breaks the sketch, before anyone moves the release pin). The shared action turned "no version" into `arduino-cli core install esp32:esp32`, the newest release in the index whatever its major. On 2026-11-20 that became 4.0.0, where the header the sketch includes is gone. The warning was correct and it arrived; it arrived as a required check on every firmware PR, and the fix it asks for (a port to a new core major) cannot be made inside any of them. The release rows were never at risk: they pin 3.3.11.
- **Fix:** the action takes `core-line`. A row that floats names the major it floats on and installs the newest stable release of that major (`core_on_line.py`, read from the Boards-Manager index arduino-cli has just downloaded), under a weekly cache key that carries the line; a line with no release is an error, never a fall back to "latest". The WAP PR row passes `core-line: "3"`. `.github/scripts/test_setup_arduino_esp32.py` models the index with 4.0.0 in it (the row takes 3.3.11; plain "latest" takes 4.0.0, kept as the model of the failure), holds the row's line to the major `sketch.yaml` pins, and refuses any call of the action that names neither a version nor a line. The firmware SBOM names the row's component `arduino-esp32@3.x`, with no version, instead of `@latest`.
- **Applies to:** anything installed unpinned as a canary (a core, a toolchain, a linter, a runner image's compiler: the same week the runner's rustc moved under the kernel's compiler-output snapshots). Decide which boundary the float may cross and write it down where the install happens. Within a line it is a warning; across a major it is somebody's project. And when a check on an untouched file goes red, read the last lines of the log for the versions of what was installed before reading the diff.
- **Open:** the WAP sketch does not compile on arduino-esp32 4.x. The first error is the mbedTLS header; nobody has looked past it.

## 2026-11-20 (b) — The runner's compiler moved, and main went red on five files nobody had touched

- **Symptom:** `Rust` failed on main's own push run for a merge whose PR run had been green three days earlier (`compile_fail_no_raw_export`, "2 of 5 tests failed", in `build`, `Adapters`, `Chain conformance` and `Optional feature build gate`). The same four jobs then failed on a Dependabot lockfile bump that changed no source. The mismatch was two lines of a compiler note: `tests/compile_fail/serialize_raw_frame.stderr` and `serialize_inference_view.stderr` expected "required by a bound in this associated function" under the method, and rustc printed the enclosing `pub trait SerializeStruct {` with an elision instead.
- **Cause:** the workflow installs no toolchain, so it builds on whatever stable the runner image carries, and that moved from 1.99 to 1.100 between 2026-11-17 and 2026-11-20. A trybuild `.stderr` file is rustc's own prose, compared byte for byte. Nothing the suite guards had changed: all five programs still failed to compile, for the same reason. The gate compared the wording of the refusal on a compiler nobody had chosen.
- **Fix:** the snapshots name their compiler (`tests/compile_fail/RUSTC`). `tests/compile_fail.rs` compares the wording only on that compiler's minor, and on any other proves the refusal alone: it copies the cases to a scratch directory and runs trybuild's overwrite mode there, which still fails a case that compiles and cannot write into the tree, so `TRYBUILD=overwrite` on the wrong compiler cannot bless a snapshot. `rust.yml`'s build job installs the named compiler and runs the suite on it in one step, reading the version from the same file. Tried on 1.100.0 and 1.99.0: both pass, a case that compiles fails on both, and an overwrite run on 1.99.0 leaves the snapshots byte-identical.
- **Applies to:** any gate that compares a tool's own output (compiler diagnostics, a formatter's layout, a linter's message text) on a tool version that floats. Separate what you guard from how the tool words it, pin the tool for the wording, and keep the invariant checked everywhere. It is the same lesson as the entry above, the week both arrived: a float is a decision about which boundary may move under you.

## 2026-11-16 — An upstream add-on's documented security recipe was a no-op on the version the hub plan installs

- **Symptom:** the audit's fix for the shared `canary` broker login was the Mosquitto add-on's own documented ACL (`customize: {active: true}` plus `/share/mosquitto/acl.conf` holding `acl_file`). Read against the add-on's rootfs and the broker source, it restricts nothing on add-on 7.x.
- **Cause:** add-on 7.0 moved to Mosquitto 2.1.2, which runs plugin ACL checks before `acl_file` (its man page says so; `plugin__load_all` registers the plugin's callback before `mosquitto_security_init_default` registers the file's). The add-on's go-auth plugin grants every check, because the add-on's own nginx answers go-auth's `/acl` and `/superuser` with 200. On 6.x (Mosquitto 2.0.x) the built-in check ran first and the recipe worked. Upstream home-assistant/addons#4721 reports the same and was closed 'not planned'.
- **Fix:** nothing shipped. Shipping it would have promised a restriction that does not exist. The docs that called the broker a trusted, closed room were corrected, and the gap is stated as open.
- **Applies to:** any plan step or doc that leans on a third-party add-on's security option. Read its rootfs (the generated broker config, the init scripts, anything it proxies) and the check order of the broker version the plan installs, not only its DOCS.md, before writing the step or the sentence that promises it.

## 2026-11-16 (b) — 'snapshots off' in a Frigate config does not keep images off the broker

- **Symptom:** every Frigate config SecuraCV wrote or shipped set `snapshots.enabled: false` and `record.enabled: false`, and the docs said no raw media crossed MQTT. Frigate still published a cropped JPEG of every tracked object, retained, to `frigate/<camera>/<label>/snapshot`.
- **Cause:** that publish is gated by the camera-level `mqtt.enabled`, which defaults to true. It is a different switch from `snapshots` (the JPEGs saved to disk), and from the top-level `mqtt:` (the broker connection). It has no global form. The tests pinned only `"snapshots" not in text`.
- **Fix:** `mqtt: enabled: false` under every camera in the wizard's writer, the hub's curated config and the Docker stack's config, each pinned by a test that parses the YAML. The wizard names any camera that lacks it where Frigate keeps its own config.
- **Applies to:** any third-party config we write for privacy. Pin the behavior (what gets published, and where), not the absence of one key name, and check upstream's per-entity defaults, not only its global ones.

## 2026-11-16 (c) — A bare library name on a firmware release row ships whatever Library Manager has that day

A bare name in an arduino-cli release row's `libraries:` list (`Crypto`, not `Crypto@0.4.0`) runs `arduino-cli lib install Crypto`, which installs Library Manager's newest release on the day the tag is cut. That library goes into a signed image, and only that run's log records its version. Pin every library on a firmware-release.yml or flasher-release.yml row exactly, and pin the same version in the sketch.yaml profile on that core. gen_firmware_sbom.py now refuses a bare name on those rows. Take the version from the last green release log (`|-- Name @ X.Y.Z` / `Installed Name@X.Y.Z`), never from the registry's current newest.

## 2026-11-16 — The new notices job's first run installed nothing: `cargo-about` builds its binary only with the `cli` feature

- **Symptom:** the 2.4.20 train's Flasher 0.12.6 and Lab 0.4.2 release runs
  failed in "Third-party license notices" with `error: no such command:
  about`. `finalize` needs that job, so it never ran: Flasher 0.12.6 was
  left published with its installers, a placeholder body and no updater
  manifest (installed Flashers stayed on 0.12.5), and Lab 0.4.2 stayed a
  draft.
- **Cause:** `cargo install cargo-about --version 0.9.3 --locked` compiles
  the crate and then warns "none of the package's binaries are available
  for install using the selected features: bin cargo-about requires the
  features: `cli`" and exits 0. The job was added in this train, and the
  notices job runs only in the release workflows, so no pull-request check
  ever ran the install; the local trial that proved the job's script had
  installed the binary another way.
- **Fix:** `--features cli` in both workflows' install step, pinned in
  `scripts/tests/test_third_party_notices.py`. Flasher 0.12.7 and Lab 0.4.3
  are the first releases with notices, and their notes fold in 0.12.6's and
  0.4.2's changes, which never reached installed apps.
- **Applies to:** any tool a release job installs. Prove the exact install
  command the workflow runs (same flags, a clean `--root`), not the tool
  itself, and treat a `cargo install` warning as a failure. A step that only
  runs at release time has no other test before the release that needs it.

## 2026-11-15 (n) — A commit made from a file list leaves out the file the list did not know

- **Symptom:** the iOS commit referenced `RefuseRedirects.swift` and did not
  contain it. It was caught before CI ran, by `git status` after the commit.
- **Cause:** the commit was staged from the leg's owned-file list, and a file
  the leg created was in no list.
- **Fix:** the file committed in the next commit.
- **Applies to:** any commit staged by path list. Before committing, read `git
  status --short` for untracked files under the directories being staged, and
  after committing check that what remains is only what was meant to remain.

## 2026-11-15 (m) — The version bump moved six catalogs and the train regenerated three

- **Symptom:** after firmware went to 2.4.20, `page logic tests (committed
  artifacts)` stayed red through four pushes, each time on a different file:
  first the emulator dist, then `sense.json`, `vision.json` and
  `playground.json`, then `wap.json`, then `homeassistant.json`.
- **Cause:** the release step ran the generators it knew read the dist
  (`gen_flash.py`, `gen_senselab.py`) and the ones `bump_version.sh` names.
  Four more read a version string directly (`gen_sense.py`, `gen_vision.py`,
  `gen_playground.py` from `version.h`, `gen_wap.py` from the sketch), and
  `gen_homeassistant.py` embeds `wap.json`'s retained payloads, so it is
  downstream of `gen_wap.py`. Each failure named only the next stale file.
- **Fix:** every catalog regenerated, in order: the dist rebuild, then
  `gen_flash`, `gen_senselab`, `gen_sense`, `gen_vision`, `gen_playground`,
  `gen_wap`, then `gen_homeassistant`, `gen_hub_image`, `gen_hub_seed`,
  `gen_hub_provision_bundle`, `gen_start`, and `gen_csp` last.
- **Applies to:** every firmware version bump. Run all of
  `canary-local/tools/gen_*.py` after the dist lands, not the ones a grep for
  `dist` finds, then run every file under `canary-local/tests/` once before
  pushing: one local pass costs two minutes, and each red push cost a CI
  round.

## 2026-11-15 (l) — Short rules a parallel fix pass paid for (add-on, website), continued

- **Symptom:** none of these reached a release. Each was caught by a reviewer
  reading a leg's diff, not by a gate.
- **Cause and fix, one per rule:**
  - A Tauri command that writes a file must not take its destination from the
    webview, even when the page got that path from a save dialog. A script
    injected into the webview has the same invoke as the app's own code, and a
    .json write lands in config files other tools execute. Raise the save
    panel from Rust (blocking_save_file inside spawn_blocking) and compute any
    automatic destination in Rust. Pin with a desktop_parity test that the
    command signature has no path argument and app.js calls no dialog.save.
  - Do not put a manifest-supplied size into Vec::with_capacity, and do not
    read a download body without a bound. A pinned signature does not stop
    whoever can edit the manifest from declaring 2^40. Cap the declared size
    at the largest real artifact, and cut the transfer off once received bytes
    pass min(declared, cap).
  - Home Assistant's MQTT config flow on a Supervisor host opens as a MENU
    (addon | broker), not a form. A hub plan that POSTs broker fields to it
    can never succeed, because Mosquitto refuses an uncredentialed Core.
    Answer {next_step_id: 'addon'} so HA fetches the add-on's discovery
    credentials itself, and retry addon_connection_failed briefly when the
    step runs right after a Mosquitto restart.
- **Applies to:** any fix pass split across owners. A rule here is cheap to
  check before the report is written and expensive after.

## 2026-11-15 (k) — Short rules a parallel fix pass paid for (add-on, website)

- **Symptom:** none of these reached a release. Each was caught by a reviewer
  reading a leg's diff, not by a gate.
- **Cause and fix, one per rule:**
  - Switching a default off: list what read its output. The wizard's Frigate
    config went detection-only (recording off) and "Only Frigate alerts" kept
    being accepted on the same path. Frigate creates review items only for
    cameras that record, and alerts mode subscribes to `<prefix>/reviews`
    instead of `<prefix>/events`, so the log would have held heartbeats only
    while the done screen promised a first sealed event. When a fix turns
    something off, grep for every consumer of what it produced and pin the
    combination through the save path (RTSP cameras + enable_reviews true),
    not only the generated text.
  - A leg that moves a pinned literal must own every test that pins it. The
    add-on base moved 3.18 -> 3.22 in the Dockerfile;
    privacy_witness_kernel/tests/test_addon_store.py pinned `3\.18` in two
    regexes and was not on the leg's file list, so the leg's own verify_with
    stayed red. Before fixing a file list, grep the tests for the literal
    being moved and add the file that holds it.
  - Name a control from the source that renders it, at the floor version.
    "SecuraCV discovered -> Configure" named a card title and a button nothing
    shows: the title is the integration's flow_title with the name its
    discovery step sets ("SecuraCV app"), and the frontend's
    ha-config-flow-card labels a discovered flow's button ui.common.add
    ("Add"); "Configure" is the button of an entry that already exists. Fixing
    the title and keeping the button left the click path half wrong.
  - Claim what the test proves, and follow a value to its last consumer.
    JSON-encoding the camera URL in run.sh fixed the config parse; the report
    said the password "now works". The kernel then formats that URL into a
    GStreamer launch string (src/ingest/rtsp.rs), where a backslash is an
    escape and a space ends the value. The test string `pa"ss\word` survives
    that parser only because its unbalanced quote switches unescaping off.
    Write "the file parses and carries the exact URL" until the last consumer
    is fixed too (it now is: the pipeline description is a constant and
    `location` is set as a property).
  - A privacy-policy sentence is checked against the code path, not the design
    intent. privacy.html said iCloud alert wakes carry "no exact time" for a
    year while AwayPush.publishWake wrote a record whose CloudKit creation
    date is the alert time to within seconds (costed all along in
    docs/design/cloudkit_backend.md §6.4). When a design doc names a residual,
    grep the published policy for the sentence that denies it. Also: the
    website's W16 guard (tests/legal-claims.test.mjs) bans any
    "delete/erase/wipe/purge/expire … a day / 24 hours" phrase on every
    surface, so a true retention sentence about iCloud litter says "clears …
    older than a day".
- **Applies to:** any fix pass split across owners. A rule here is cheap to
  check before the report is written and expensive after.

## 2026-11-15 (j) — a security fix that adds a required field to a public form went red in a test file outside the fixing leg's list

- **What happened:** the customer's address form on the signed status page now
  requires the order's email (the link alone was a write capability). The
  leg's own tests passed; `backoffice/tests/commerce.test.mjs`, which posts
  the same form and was on nobody's file list, went 400 where it expected 303,
  and `npm test` was red until a reviewer ran the whole suite.
- **Fix:** the two form bodies in that test post the email. The leg's
  verification is the whole `npm test`, not the files it touched.
- **Applies to:** any change to what a public endpoint requires. Before
  reporting, grep every test for the route (`/address`, `/forms/…`), not only
  the test files in the plan, and run the full suite; when a file that must
  change is on no one's list, say so in the report with the exact hunk instead
  of leaving the suite red.

## 2026-11-15 (i) — the documented rollback had never been run against the schema guard: "deploy the previous tag, then restore" cannot start

- **What happened:** four documents and `kit deploy`'s own failure branch
  described going back from a backoffice release as the previous image first,
  then `restore`. The backoffice refuses a database that carries migrations
  its build does not know ("database schema is ahead of this build"), so after
  a migrating release the previous build never starts: the automatic rollback
  left production restarting, and the written procedure had no step that could
  succeed.
- **Fix:** `kit rollback <app>`: stop, restore the newest `pre-migrate-*.db`
  with the build that is installed (it knows the schema), then deploy
  `.tag.previous`; a plain deploy when no migration separates the builds.
  `cmd_deploy` reads the container log for the guard's sentence and names the
  command. `backoffice/tests/migrations.test.mjs` asserts every document names
  restore before the previous build and runs `kit rollback` against a stubbed
  docker.
- **Applies to:** any rollback procedure for something with a forward-only
  data guard. Write the order down only after running it against the guard,
  and put the procedure in a command with a test, not in prose in four places.
  A glossary line that says a tool "cannot lose data" has to be reread the day
  a restore command is added to that tool.

## 2026-11-15 (h) — `check_display_arduino_sync.sh` compares against the index, so it is red until the sketch is staged

- **What happened:** A leg that may not run `git add` regenerated the display
  Arduino sketch correctly and the guard still failed. The script runs
  `setup.sh regen` and then `git diff` on the sketch directory, so any
  uncommitted change to the PlatformIO tree reads as drift.
- **Rule:** Run the guard after staging the sketch. Before that, prove the
  regen another way: `setup.sh regen` twice gives the same hash over the
  sketch, no untracked files, and each sketch file carries the same hunks as
  its source.
- **Also:** `canary-local/tools/gen_sense.py` and `gen_vision.py` take no
  flags. `--check` is ignored and the file is rewritten; CI checks them with
  `git diff --exit-code` afterward.
- **Date learned:** 2026-11

## 2026-11-15 (g) — the fuzz crate's stable build check needs `--cfg fuzzing`, and a plain `cargo build` there was never green

- **What happened:** the plan's local check for two new fuzz targets was
  `cargo build --manifest-path fuzz/Cargo.toml`. It fails on stable, and did
  before the targets existed: `vault_envelope_decode` reaches `vault::format`,
  which is public only under `#[cfg(fuzzing)]`, the gate cargo-fuzz sets. The
  new HTTP targets use the same gate so that no shipped build exposes a parser
  entry point.
- **Fix:** none in code. `fuzz/README.md` states the stable compile-and-replay
  check: `RUSTFLAGS="--cfg fuzzing" cargo build --manifest-path
  fuzz/Cargo.toml`, then `fuzz/target/debug/<target> fuzz/seeds/<target>/*`.
- **Applies to:** any verification step for `fuzz/` written without nightly. A
  check that cannot pass on the base branch proves nothing about the change;
  run it on the base first.

## 2026-11-15 (f) — a fix that deletes a "stale" file was proved with one process, and the product starts two

- **What happened:** the kernel's one-time plaintext-to-SQLCipher migration
  learned to remove a leftover `<db>.encrypted` before exporting and to remove
  its own partial target when the export failed (an interrupted migration used
  to fail every later open). The tests opened the database once. The Home
  Assistant app starts `witness_api` and `frigate_bridge` together and both
  call `Kernel::open`: the second process took the first's in-progress export
  for a stale one and deleted it, the first failed and its cleanup deleted the
  second's. 120 of 120 two-process trials ended with both failed and the
  database still plaintext; the old code, which removed nothing, converged
  after one restart. A reviewer measured it; the unit tests were green
  throughout.
- **Fix:** the whole migration runs under an exclusive `flock(2)` lock on a
  sibling `<db>-migrate-lock`, the header is checked again once the lock is
  held (another open may have finished), and only then is anything removed.
  The regression test opens one plaintext database from two threads behind a
  barrier and needs both to succeed; it fails on the unlocked code every run.
  The lock file is named like a SQLite sidecar because the app's AppArmor
  profile already allows `<db>-*` with locking, and a new sibling file would
  otherwise need a new rule.
- **Applies to:** any change that removes, truncates or replaces a file it did
  not just create. "Stale" and "in progress in another process" look the same
  on disk; ask which processes of the shipped topology (the service files, the
  compose file) can be in this function at the same moment, and prove the fix
  with that many openers, not one. A new file beside the database is also a
  new row in the app's AppArmor table.

## 2026-11-15 (e) — Any `fw-v*` tag, or a dispatch from any branch, was signed with the fleet's release key (found by reading; G2-12)

- **Symptom:** none reported; found by reading. Anyone who could push a tag
  could push `fw-v2.4.20` at a commit on their own branch:
  `firmware-release.yml` built it, signed every image and manifest with the
  production OTA key and published it as `releases/latest`, with no review and
  no second person.
- **Cause:** `OTA_SIGNING_KEY_PEM` was a repository secret, which every
  workflow file on every branch can read, and the workflow never asked whether
  the commit was on `main`. The docs called tags "the only control surface";
  nothing controlled the tags.
- **Fix:** the job that signs has `environment: firmware-release` and `if:
  github.event_name == 'push' || github.ref == 'refs/heads/main'`, and its
  first step refuses a commit that is not on `main` (`git fetch --depth=200
  origin main`, then `git merge-base --is-ancestor`; the checkout is depth 1,
  so the fetch is required) before any step reads the key.
  `flasher-release.yml` and `vision-model-release.yml` sign with the same key,
  so their jobs are in the same environment, or they lose the key when it
  moves. "Update everything" plans outside the environment and cannot see an
  environment secret, so it also accepts the variable
  `OTA_SIGNING_KEY_IN_ENVIRONMENT`.
  `.github/scripts/test_firmware_signing_gate.py` holds every job that is
  handed the key to the environment and runs the ancestry check in scratch
  repositories.
- **Not closed by it:** the workflow names the environment; required
  reviewers, the secret's move into it and a tag ruleset on `fw-v*` are
  repository settings an owner makes once (`docs/RELEASE_PROCESS.md`, Who can
  sign). Until then the environment gates nothing and the repository-level
  secret is still readable from any branch. With reviewers set, the chained
  Vision Model Asset run needs its own approval inside the 20 minutes the
  firmware run waits for it. `flasher-release.yml`'s `channel: dev` still
  signs a branch's HEAD for the dev channel, after a reviewer approves it.
- **Applies to:** every secret that signs something users install. A secret's
  scope is its access control: a repository secret is readable by any branch's
  workflow file, an environment secret only by a job the environment admits.
  Put the key in an environment, name that environment in every job that uses
  the key, check the commit before the key is read, and when a planner outside
  the environment needs to know the key exists, tell it with a variable, never
  by letting it read the key.

## 2026-11-15 (d) — The add-on's `:0.9.0` was re-pushed from every main commit while its CHANGELOG called the changes Unreleased (G3-04)

- **Symptom:** everyone who installed 0.9.0 before 2026-11-03 kept the image
  whose Frigate-mode start the project calls broken and whose device key sat
  in `/config`, with no update offered. A new install of "0.9.0" got different
  bytes under the same version, so a report against 0.9.0 named no single
  build.
- **Cause:** `addon-image.yml` pushes `:<config.yaml version>` and `:latest`
  on every push to `main`, and the Supervisor offers an update only when the
  version string moves. Two fixes merged with entries under `## Unreleased`
  and no bump: the tag moved and nothing told anyone.
- **Fix:** the bump (0.9.1), and a guard so the next forgotten one is red.
  Before the build, on pushes, the build leg counts the entries under `##
  Unreleased` in `privacy_witness_kernel/CHANGELOG.md`; if there are any it
  asks GHCR for this arch's `:<version>` the way `verify_published_image.sh`
  does (anonymous pull token, manifest request naming all four media types).
  200 is an `::error` naming `scripts/bump_version.sh`; 404 lets the first
  build of a new version through; any other answer refuses rather than
  guesses. No entries, no probe. `.github/scripts/test_addon_image_guard.py`
  runs the step's own script against a stand-in curl.
- **Not closed by it:** it reads the CHANGELOG and nothing else. A change with
  no entry there (a kernel change under `src/` rebuilds the image too) still
  moves the tag. A private package answers 404 to the anonymous probe and
  passes; `verify-public` is red for that already. `docker-sidecar.yml` pushes
  `:<version>` from `main` the same way and has no guard yet.
- **Applies to:** every image or asset published under a version from a branch
  push. If publish-on-push can re-point a version, one step has to ask both
  questions together: is that version already out, and does the changelog say
  there is more.

## 2026-11-15 (c) — The plan called a stale Lab draft ready to publish: it knew the draft's tag name, never the commit it was built from (found by reading; G6-17)

- **Symptom:** none reported; found by reading. `desktop-release.yml` builds
  `app-v0.4.1` as a draft from commit A, a Lab fix lands at the same 0.4.1
  (commit B), and the next press says "0.4.1 is already built as a draft ...
  publish it". Publish the Lab would then ship A's bytes under the version
  `main` calls 0.4.1. Only the press after that, seeing the tag, said "bump
  first".
- **Cause:** the drafts job listed tag names, and `release_plan.py` matched
  `app-v<source version>` against that set. A draft has no git tag to diff
  against, so nothing held it to the tree (the reason text said so).
  tauri-action sets `target_commitish` only when it creates a draft; a rebuild
  finds the draft by tag and replaces its assets, so the old commit stays on
  it, and that is where GitHub cuts the tag on publish.
- **Fix:** the drafts job emits `{tag, sha}`; `release_plan.py` takes bare
  tags or objects, and a draft whose recorded commit differs from HEAD on the
  target's watched paths plans RELEASE ("built from <sha> and this target
  changed since"). A commit git cannot find reads as changed. Only a full
  commit id counts: a hand-made draft's `target_commitish` is a branch name,
  and the value goes on a `git diff` command line. `desktop-release.yml`'s
  finalize ends with `gh release edit "$TAG" --draft --target "$GITHUB_SHA"`,
  last, so a draft names a commit only once both platforms built from it.
  `test_release_plan.py`: `StaleDrafts` (real git in a scratch repository) and
  `TheWorkflowsCarryTheDraftsCommit`.
- **Not closed by it:** a draft that records no commit is still reported as
  waiting (the row says it was not compared). A rebuild that fails on one
  platform leaves one new and one old build under the old commit; the next
  press rebuilds again, but nothing stops a hand publish in between
  (`lab-publish.yml` checks asset names, not builds).
- **Applies to:** anything a plan treats as already built. Identity is the
  commit, not the name: carry the commit with the artifact, compare it with
  the tree, and make the workflow that refreshes an artifact in place also
  refresh what the artifact says it was built from.

## 2026-11-15 (b) — a fix turned a test red in a file no parallel leg owned

- **Symptom:** With the first-contact signature check in place, `pytest
  custom_components/securacv/tests/` went 1 failed: `test_config_flow_mqtt.py`
  drives first contact with an unsigned `ANNOUNCE` fixture. The file was in no
  leg's owned_files, so the engineer who caused the failure could not fix it
  and the lane stayed red until the orchestrator applied a reported hunk.
- **Cause:** The plan split ownership by the files a finding named (the
  fix_files of the audit record), and the record listed only the tests it knew
  drove the changed path. A second test file exercised the same step with its
  own fixture.
- **Fix:** The hunk (sign the fixture with a fixed Ed25519 key through
  `announce_canonical_bytes`) was reported verbatim with a patch file proven
  on a scratch copy, and landed before the mirror carry.
- **Applies to:** any parallel run with disjoint file lists. Before splitting,
  grep the test tree for every caller of the function or step a fix changes
  (`async_step_mqtt`, `parse_announce`, a fixture name) and give those files
  to the same leg; or give a leg its whole test directory. A leg that cannot
  touch a red test reports the exact hunk and the order it must land in
  relative to any carry.

## 2026-11-15 — a security fix's docstring claimed what the fix intended, and a probe showed two of its sentences were false

- **Symptom:** The first-contact announce fix (G5-02) shipped to review with a
  docstring and a changelog line saying an announce signed under the
  publisher's own key "still aborts on `announce_key_mismatch` at pairing", a
  module docstring saying a rogue broker client "cannot plant a SecuraCV
  sidecar card that points at its own host", and a THREAT_MODEL sentence
  saying the card's fingerprint "cannot be the genuine kernel's over another
  host". A reviewer's two probes disproved all three: a host that answers
  /api/pair under the key it announced is paired and pinned; the genuine
  kernel's own announce naming a host it has since left is offered before a
  pin exists.
- **Cause:** The sentences were copied from the finding's corrected_fix, which
  described the relay case, and generalized. The tests proved what the fix
  refuses; nothing proved what the copy said it refuses. The same pass wrote
  "the sidecar announces again each time it connects" into an abort text
  without reading the bridge, which signs one announce per start and
  re-publishes the same bytes on every ConnAck.
- **Fix:** Wording only. The copy now says what the check buys (a card shows a
  key's fingerprint only over an announce that key signed), what it does not
  (the owner's comparison with what `pair` printed is what stops a card under
  another key; a replay is still offered before a pin, which is why the form
  shows the address), and when a newer announce exists (each start).
- **Applies to:** every sentence of the form "X cannot ..." or "... is caught
  by Y" in a docstring, a changelog bullet or the threat model. Write the
  probe that would falsify it and run it before the sentence ships; a claim
  about another component (the bridge, the kernel) is read from that
  component's code, not from the test's docstring. AGENTS.md rule 4 covers
  comments and changelog text, not only page copy.

## 2026-11-11 (b) — The C6 nightstand had 2,832 B of slot left and no gate said so: the size check spoke only past the boundary, and the PR checks measured with their own copies (found by the 2.4.16 release audit; sweep F367)

- **Symptom:** none on a device yet. The 2.4.16 release audit measured the
  published `canary-display-nightstand-c6` image at 2,028,784 B in a
  2,031,616 B (`0x1F0000`) slot, 2,832 B of headroom after growing 29,856 B
  in one release, and the two Sense images at about 93% of theirs. Every
  gate was green. One more release of that growth fails the slot check, and
  the release's display loop then publishes no OTA manifest for that
  product, so fielded nightstands stop updating with nothing seen before.
- **Cause:** `check_slot_budget.py` had two answers, fits and does not fit,
  so a release one feature from the boundary looked the same as one with
  half its slot free. And firmware.yml's two PR size checks (the PlatformIO
  `size_guard` step and the Arduino CLI WAP image) each measured with their
  own `stat` arithmetic instead of the script the release runs (the
  2026-08-07 fix single-sourced the budgets, not the measuring).
- **Fix:** the script prints a `::warning::` naming the env, its free bytes
  and the floor when an image fits with less than `HEADROOM_FLOOR_PERCENT`
  (5%) of its slot free, the floor rounded up to a whole byte in integers;
  an image that fits still passes and one over the slot still fails. Both PR
  checks now call it with `--require-budget` (an env with no budget fails
  instead of passing unmeasured), keeping their own refusal of an absent or
  empty bin; old-versus-new differentials of both steps show no change in
  pass or fail. `scripts/tests/test_check_slot_budget.py` pins the
  boundaries and fw-v2.4.16's real sizes (the C6 nightstand warns, the Sense
  images do not), and runs both extracted workflow steps under bash. The
  warning on real images and on the run page is CI's to show; what the C6
  build drops is an open decision (backlog F367).
- **Applies to:** every size or budget gate. A gate that answers only at the
  boundary is an alarm that rings after the product is skipped: give it a
  warning band well before the limit. And one measurer for every caller:
  a PR check that re-derives the number the release computes is a second
  rule that can drift from the first.

## 2026-11-11 — The SBOM workflow's own tools floated: cdxgen unpinned, cargo-cyclonedx rebuilt from latest every week (found by reading; sweep CI26)

- **Symptom:** none reported; it was found by reading. Every release
  attaches the bills of materials `sbom.yml` builds, and which tool release
  wrote them depended on the day it ran: `npm install -g @cyclonedx/cdxgen`
  took whatever npm served, and `cargo install cargo-cyclonedx --locked`
  took crates.io's latest under a cache key that rotated with the ISO week.
- **Cause:** the 2026-09-03 and 2026-11-04 (c) pins covered the tools that
  build and bundle the apps. The tools that describe them followed the
  weekly-latest pattern `.github/CI.md` describes for cargo tools, which
  `audit.yml`'s cargo-audit and cargo-deny still use.
- **Fix:** one job variable per tool (`CARGO_CYCLONEDX_VERSION` 0.5.9,
  `CDXGEN_VERSION` 12.9.0, each the newest release at least two weeks old),
  `cargo install --version "$CARGO_CYCLONEDX_VERSION" --locked` and
  `npm install -g --ignore-scripts "@cyclonedx/cdxgen@$CDXGEN_VERSION"`.
  The binary's cache key is `cargo-cyclonedx-<version>-<os>`, the version
  first, because actions/cache falls back to a prefix match on a key it
  misses and a key that ended in `0.5.1` would match `0.5.10`'s. A step
  after the gate reads each Rust and Node document's `metadata.tools` and
  fails unless it names the pinned release, so the pin is proven on the
  bytes that upload. `test_gen_firmware_sbom.py`'s `SbomToolPins` holds
  every command that installs or fetches a package by name (`cargo
  install`; `npm install`/`i`/`add`; `npx`; `npm exec`/`x`; pnpm, yarn and
  bun), refuses `cargo binstall` and any run line that rewrites a pin
  variable (`$GITHUB_ENV` included), and runs the tool step itself under
  bash and jq. Its first version read only `cargo install` and `npm install
  -g`, and the review got past it four ways (`npx`, `npm exec`, `npm i
  --location=global`, `cargo binstall`).
- **Not closed by it:** the cdxgen pin fixes its version and its direct
  dependencies, not the ranges beneath them (the package publishes no
  `npm-shrinkwrap.json`), and cargo-cyclonedx 0.5.9's published lockfile
  holds a yanked `xml-rs`; both are open in the backlog (CI26), with the
  spec-version and Node 20 decisions. The workflow itself runs only in CI.
- **Applies to:** every tool that writes a release artifact, not only the
  ones that build it. Pin it from one variable, key its cache on that
  variable with the version where no other version's key can prefix-match
  it, and read the version back off the artifact it wrote: a pin in the
  install line proves the install line. A check over install commands must
  know every way the ecosystem installs (a runner, `exec`, a dlx, a
  binstall), or it holds only the spelling it was written for.

## 2026-11-04 (d) — "Releases carry the project's SBOMs", and none of them named a crate the app ships (found by reading; sweep CI20)

- **Symptom:** none reported; it was found by reading. Since 2026-10-09 every
  Flasher and Lab release carried the three SBOMs `sbom.yml` builds: the
  witness kernel's crates (`sbom-rust.cdx.json`), canary-vision's npm
  packages (`sbom-node.cdx.json`) and the firmware. No release carried a
  document listing the app's own crates (tauri, rustls, the flash engine) or
  its npm tree. Both apps' release notes said the releases carried "the
  project's SBOMs", which a reader takes to mean the app's.
- **Cause:** `sbom.yml` took only a `tag` and described the repository's
  first products. The app publishers that began calling it on 2026-10-09
  passed their tag and nothing else, so nothing described the apps.
- **Fix:** `sbom.yml` takes an optional `app` (flasher: `desktop/`, lab:
  `desktop-lab/`, one `DESKTOP_APPS` table) and builds two more documents
  for it: `sbom-<app>-rust.cdx.json` (`cargo cyclonedx --target all` in
  `src-tauri`; a rewritten `Cargo.lock` fails the step) and `sbom-<app>-node.cdx.json`
  (`cdxgen -t node` after `npm ci --ignore-scripts`). The gate refuses an
  app document that is empty, has no components, names another subject
  than the app's own crate or npm package, or lacks tauri (the crate; the
  `@tauri-apps/cli` package). The attach step uploads exactly the files the
  gate passed. Both app publishers pass `app:`. A tag with an app's prefix
  implies it, so a human's UI publish of a Lab draft gets the Lab's
  documents too. A run with no tag builds both, so a PR proves both steps.
  `test_release_plan.py`'s `AppReleasesCarryTheAppsOwnSboms` holds the
  callers, the table against `release-targets.yml`, and the app-picking
  step's cases. Both release notes lines now name the three documents those
  releases carried. `--target all` is load-bearing: cargo-cyclonedx resolves
  for the host target by default and the job runs on Linux, so the first
  version's Flasher document held 450 of its lockfile's 604 crates and none
  of the macOS-only ones the universal `.dmg` links (security-framework,
  core-foundation, objc2, the keyring backend `Cargo.toml` adds on macOS) —
  a document that described the Linux build under the release's name. Built
  here with cargo-cyclonedx 0.5.9 and cdxgen 12.9.0: the Flasher's Rust
  document names `securacv-flasher` with 604 components, every package its
  lockfile holds (tauri 2.12.5, flash-engine, hub-core, hub-io,
  security-framework, windows-sys), the Lab's `securacv-lab` with 560, and
  each npm document its package with `@tauri-apps/cli` 2.12.3.
- **Applies to:** any compliance artifact a release attaches. Name the
  documents a release carries, not "the project's", and gate each one on its
  subject, not only its format: a well-formed bill of materials for the
  wrong product is still a false record. And a resolver that defaults to the
  machine it runs on describes that machine: when the release ships for
  more platforms than the runner is, say so to the tool (`--target all`) and
  check the document against the lockfile, not against "it has components".

## 2026-11-04 (c) — The AppImage bundler downloaded its tools unpinned, one from a moving tag, and so did the runtime inside every AppImage (found by reading; sweep CI21)

- **Symptom:** none reported; it was found by reading. Every Linux build of
  the Flasher (`desktop-flasher-release.yml`) and the Lab
  (`desktop-release.yml`) bundled its `.AppImage` with tools fetched on the
  release runner with no hash check, and two of them from `continuous`
  releases that move. On 2026-11-04 the plugin's `continuous` asset hashed
  `49d6a171…` and its newest dated release `992d502a…`; the runtime's
  `continuous` hashed `617aa773…` and its dated `20251108` `2fca8b44…`. So
  two builds of one tag could ship different bytes, and a replaced asset
  would have shipped with no diff to point at.
- **Cause:** tauri-bundler's `prepare_tools()`
  (`crates/tauri-bundler/src/bundle/linux/appimage/linuxdeploy.rs`, the same
  file at `@tauri-apps/cli` 2.12.3 and 2.12.4) downloads `AppRun-x86_64`,
  `linuxdeploy-07333c6-x86_64.AppImage` and
  `linuxdeploy-plugin-appimage.AppImage` into `~/.cache/tauri` when they are
  missing, the last from linuxdeploy-plugin-appimage's `continuous` release.
  The appimagetool inside linuxdeploy-07333c6 and inside the plugin (read out
  of their squashfs images, not run) then downloads the AppImage runtime from
  type2-runtime's `continuous` release unless `LDAI_RUNTIME_FILE` names one.
  The runtime is the code at the front of every shipped `.AppImage`, the part
  that runs when a person opens it. The 2026-09-03 lockfile pinned the CLI
  that does the bundling; nothing pinned what it downloads.
- **Fix:** `.github/actions/pin-appimage-tools` downloads the four files from
  dated releases (`apprun-old`, `linuxdeploy-07333c6`, the plugin's
  `1-alpha-20250213-1`, the runtime's `20251108`) and checks each against
  the sha256 in its `pins.txt`. A mismatch fails the step before the bundle
  runs. It marks the files executable, places them under the names
  `prepare_tools()` looks for (each download there is skipped when the file
  exists), and exports `LDAI_RUNTIME_FILE`. Both release workflows run it
  immediately before every `tauri-action` step, under that step's `if:`. With
  `mode: verify` it runs again immediately after. It checks that linuxdeploy
  carries the bundler's own mark (`prepare_tools()` zeroes its bytes 8-10, so
  the bundler read THIS directory), that the other files are unchanged, and
  that every built `.AppImage` starts with the pinned runtime's GNU Build ID.
  `.github/scripts/test_pin_appimage_tools.py` holds the table to the
  bundler's names and to dated URLs. It holds both lockfiles' CLI (and its
  `cli-linux-x64-gnu` binary) to the versions the names were read at, so a
  CLI bump fails until someone re-reads `linuxdeploy.rs` at the new tag. It
  also runs `pin.sh` offline with a stand-in curl, and checks both workflows'
  wiring. Pinning the plugin and the runtime moves both from "whatever
  `continuous` is today" to a dated release upstream tagged. That is a
  change in what ships, made on purpose.
- **Not yet proven:** a real `tauri build` here. The verify step proves it on
  the build-only dispatches (`desktop-flasher-release.yml` with `dry_run`,
  `desktop-release.yml` with `publish` unchecked) and on every release after.
  verify runs after `tauri-action` has uploaded, so on a publish run its
  failure arrives after the installers are on the release. It fails the build
  job, so the Flasher's finalize job does not run and the updater pointer does
  not move. The Lab's release is a draft until someone publishes it.
- **Applies to:** every bundler that fetches its own helpers at build time
  (tauri's NSIS and WiX tools on Windows are the same shape, if a Windows leg
  is ever added). Pinning the tool that builds the bundle (2026-09-03) is
  half the job. Read what that tool downloads, and pin each download by hash
  from a dated source. Then prove after the build that the bundle used the
  pinned files, since "placed first, so used" is a reading of someone else's
  code.

## 2026-11-04 (b) — Three cores in one release job, and every cache key saved the last one (found by reading; sweep CI19)

- **Symptom:** none reported; it was found by reading. `firmware-release.yml`
  and `flasher-release.yml` each call `setup-arduino-esp32` three times in
  one job (core 3.3.8, then 2.0.17, then 3.3.10, each `exclusive-core`). On a
  cold cache the keys `core-3.3.8` and `core-2.0.17` were both saved holding
  the 3.3.10 install. A later job that restored `core-3.3.8` without
  `exclusive-core` (`ram_audit.yml`, `csi_module_disable_matrix.yml`) got
  3.3.10 under that name, installed 3.3.8 beside it, and an unversioned FQBN
  takes the newest: the 2026-07-29 (k) failure, arriving through the cache.
  Whether any live entry was saved that way depends on which job saved it
  first, which nothing records.
- **Cause:** the action cached with one `actions/cache` step. Its restore runs
  in place, but its save runs in the job's POST phase, with whatever the
  directory holds when the job ends. Three calls make three post saves, each
  of the final tree. A later step's writes (a `compile --profile` build's own
  core under `~/.arduino15/internal/`) were saved under the core's key too.
  And an edit to the action ran none of the PR workflows that use it: their
  path filters named `firmware/**` and their own files, not
  `.github/actions/setup-arduino-esp32/**`.
- **Fix:** the cache is two steps. `actions/cache/restore@v6` (`id: restore`)
  runs before the install, and `actions/cache/save@v6` runs right after it,
  only on a miss, and only while `~/.arduino15` holds exactly one
  `esp32:esp32` platform, the one this call asked for. A call that would
  save a mixed tree says so in a `::warning::` and skips the save.
  `staging/` and `internal/` stay out of the entry. The key carries a `v2`
  tag, so no entry saved the old way is ever restored. `firmware.yml`,
  `ram_audit.yml` and `csi_module_disable_matrix.yml` list the action's
  directory in their path filters (push and PR alike, R6).
  `.github/scripts/test_setup_arduino_esp32.py` runs the action's own step
  scripts, in order, against a modeled cache and a stand-in arduino-cli: a
  cold three-core job saves each core under its own key, a warm one saves
  nothing, and a non-exclusive second core is not saved. The old action
  fails it, with all three keys holding 3.3.10. The stand-in is not
  arduino-cli: the restore/save path runs for real on any PR that runs
  `firmware.yml`, and the three-core case only in a release run.
- **Two more, found in review of that fix.** (1) An exclusive call used to
  `core uninstall esp32:esp32` AFTER its restore. The restore layers the
  key's entry over the previous call's core, and that uninstall removes only
  the NEWEST version (the CLI refuses a version on `core uninstall`,
  `internal/cli/core/uninstall.go`; the service picks the greatest installed
  release, `package_manager.go` `GetInstalledPlatformRelease`). On a warm
  row that was the core just restored whenever it was the newest on the
  tree: the first release row (3.3.8, alone) and the third (3.3.10 over
  2.0.17) downloaded their core again on every warm run — the original
  action paid the same, so the exclusive rows never had a warm cache — and
  the third ended holding both and the save guard warned about a mixed tree,
  with a hint to pass the `exclusive-core` it already had. Now an exclusive call clears the esp32
  packager tree (`rm -rf ~/.arduino15/packages/esp32`: its platforms and its
  tools) BEFORE its restore, and nothing uninstalls after it: a hit is
  exactly this call's core, a miss downloads it once, and the warning is left
  for the one case it names, a non-exclusive second call. The test's warm
  three-core job now asserts no download, one platform after each call and
  no warning; the first fix fails it on the first row. (2) `firmware.yml`'s
  display 3.x legs compile through a `sketch.yaml` profile, and arduino-cli
  installs a profile's platform, tools and libraries under
  `~/.arduino15/internal/<id>/` (`profiles.go`, `ProfilesCacheDir`). The
  old post-phase save had stored that under the shared `core-3.3.10` key
  whenever a display leg saved it first; the split save never does, so each
  3.x leg downloaded the profile core again every run. The leg now restores
  `~/.arduino15/internal` under its own key (`arduino-profile-<os>-<flavor>-
  core3-<hash of sketch.yaml>`) in one combined `actions/cache` step right
  before the profile build — the one writer after it, writing exactly what
  the key names. A test reads the step off `firmware.yml`. Neither is
  proven on a runner yet: the wave PR's `firmware.yml` run shows the profile
  cache (cold, then warm on the next push), and a release run the warm
  three-core rows.
- **Applies to:** any composite action that caches a directory it then
  changes, and any job that calls one twice. Save a key right after the step
  that fills it, and save only the state that key names. A combined
  `actions/cache` step is right only when the one thing that writes the
  cached path after it is what the key names. When a step must undo a
  restore's layering, do it before the restore, not after: a tool's
  "remove the installed one" picks a version by its own rule. And a shared
  action is an input of every workflow that runs it: list it in their path
  filters, or its edit runs nothing.

## 2026-11-04 — The Home Assistant app declared two lists as a select, which by the Supervisor's own code refuses the app's defaults (0.9.0; found by reading, not yet seen on an install)

- **Symptom:** none seen yet; it was found by reading. 0.9.0's
  `privacy_witness_kernel/config.yaml` declares `frigate.cameras` and
  `frigate.labels` as `list(str)?`. By the Supervisor's option code, every
  0.9.0 install should fail to start with "value must be one of ['str']",
  and the wizard's save should be refused the same way. No gate in CI ran
  the Supervisor's rules, so the schema passed all of them. It has not been
  checked on HA OS (ledger HA49).
- **Cause:** in the Supervisor's schema language a list of strings is a YAML
  list holding the element type (`- str?`); `list(a|b)` is a select, one of
  the values `a` or `b`. In `supervisor/apps/options.py`
  (home-assistant/supervisor `bde7fb7b`), `_validate_typed` runs
  `vol.In(match.group("list").split("|"))(str(value))`, so `list(str)?`
  takes only the word `str`. `write_options` checks the stored options,
  the app's own defaults (`cameras: []`, `labels: ["person", ...]`)
  included, before every start, and `POST /addons/self/options` checks the
  wizard's save by the same rules. To a person the word `list` reads as "a
  list", and nothing in the repo knew otherwise.
- **Fix:** both options are declared as lists (`- str?`), with a comment in
  `config.yaml` saying why. `privacy_witness_kernel/tests/test_addon_store.py`
  carries a pure-Python copy of the Supervisor's option rules, written from
  that source, holds every list option to the list form, and checks the
  defaults and the wizard's saves against the copy. The copy is not the
  Supervisor: a person checks 0.9.0 and the fix on HA OS before a patch
  release is decided (HA49). The app's CHANGELOG entry sits under
  `## Unreleased`, and `scripts/bump_version.sh` does not rename it, so the
  release renames it by hand.
- **Applies to:** every Home Assistant app this repo ships
  (`privacy_witness_kernel` today), and any option type with a parenthesized
  form: read the Supervisor's own option code for the exact grammar before
  trusting a schema word, and test the app's defaults against it, since the
  Supervisor checks them before every start. The same holds for any store
  that validates a manifest the build never runs: carry its rules into a
  test, or the first install is the first check.

## 2026-10-29 (b) — The upload was accepted and CI was green, then an email said the build was invalid: an App Intent string named "iPhone"

- **Symptom:** after `ios-release.yml` uploaded 0.8.0 (build 39.1) and went
  green, App Store Connect emailed "Action needed: The uploaded build for
  SecuraCV has one or more issues" with `ITMS-90626: Invalid Siri Support -
  App Intent description '…from your iPhone.' cannot contain 'iphone'`. The
  build never became available in TestFlight. 0.8.1 and the 0.9.0 release
  carried the same string.
- **Cause:** App Store Connect validates the App Intents metadata compiled
  into the bundle (titles, descriptions, Siri phrases, short titles) and
  refuses Apple product names in it. Nothing in the build or the upload
  checks this, and the verdict comes later by email, the same shape as the
  SDK-age rejection of 2026-07-28 (h).
- **Fix:** the watch intent's description no longer names a product, and
  `scripts/tests/test_ios_intent_strings.py` (lint.yml) reads every intent
  string in the iPhone, watch and widget sources and fails on an Apple product
  or service name before anything is built. `ios/APP_STORE.md` lists it
  among the checks before a submission.
- **Applies to:** every Apple target that declares App Intents: the iPhone
  app and its watch app today. The Witness Wall declares none; a future one
  belongs in the same test's source list.

## 2026-10-29 — iOS 0.9.0 failed at Archive in 16 seconds: Apple wanted the Account Holder to accept a new agreement

- **Symptom:** **Update everything** (`only: ios`, `publish`) dispatched
  `ios-release.yml` on a green main; the run failed at **Archive** about 16 s
  into `xcodebuild`, before compiling anything, with an error per target:
  `PLA Update available: You currently don't have access to this membership
  resource. To resolve this issue, your team's Account Holder, <name>, must
  agree to the latest Program License Agreement.` Each was followed by `No
  profiles for 'com.securacv.witness…' were found`. Nothing was uploaded and
  no `ios-v*` tag was cut, so the master button still sees the version as
  unreleased.
- **Cause:** Apple republishes the Apple Developer Program License Agreement
  from time to time, and until the team's Account Holder accepts it, Apple's
  provisioning service refuses every request from that team, the CI's API
  key included. `-allowProvisioningUpdates` asks for profiles on every
  archive, so the refusal surfaces as "no profiles". Nothing in the repo,
  the secrets or the workflow is wrong. The "No profiles" lines are the
  consequence, not a second problem: do not rotate certificates, regenerate
  profiles or edit signing settings over them.
- **Fix:** the Account Holder signs in at developer.apple.com/account and
  accepts the agreement on the banner (App Store Connect → Business shows any
  other agreement waiting too). Then retry the same version: **Re-run failed
  jobs** on that iOS release run (the build number moves from `N.1` to `N.2`
  by design, see the build-number note in `ios-release.yml`), or press
  **Update everything** again with `only: ios`; the version is still untagged,
  so either one ships it. No version bump is owed.
- **Applies to:** every Apple target that signs in CI: the iPhone app
  (`ios-release.yml`) and the Witness Wall (`tvos-release.yml`), and any
  future Mac target. One acceptance unblocks them all, because the agreement
  is per team. Listed under "Things no button can do for you" in
  `docs/RELEASE_BUTTONS.md`.

## 2026-10-27 — The dev channel sat two releases behind stable, with nothing a device could poll

- **Symptom:** with stable at fw-v2.4.17, the rolling `fw-dev-latest`
  prerelease held 181 assets: factory images for 2.3.0 to 2.4.15, a
  `manifest-flash.json` with `fw_train` 2.4.15 and `flasher-sha256sums.txt`,
  and no `manifest-canary*.json` or `manifest-index.json` at all (read from the
  public API). A Canary on the dev channel polls
  `fw-dev-latest/manifest-<product>.json`, so it got a 404 on every check and
  never updated, and both flashers' dev toggle offered 2.4.15 while calling it
  "cut ahead of stable" (a silent downgrade for a board on 2.4.17: its
  unstamped descriptor named no product, so the per-board verdict read
  "Version unknown" and did not warn either; see the next entry).
- **Cause:** `firmware-release.yml` copied a release's manifests to
  `fw-dev-latest` only when the release was a prerelease, and no `-dev.N` /
  `-rc.N` release had ever been cut. The only writer left was **Flasher
  Factory Images** with `channel: dev`, which writes the flashers' catalog
  alone. Nothing made the dev channel follow stable, and the flashers' copy
  asserted an order nothing checked.
- **Fix:** `.github/scripts/dev_channel.py` holds the rule: a release's
  channel manifests are copied, byte for byte, wherever `fw-dev-latest` carries
  an older version, none, or the same version in other bytes, over-the-air
  manifests and flash catalog decided separately, in the device's version
  order (`securacv_version_compare`, held to its host cases by the test); a
  newer dev build is left alone and a release below `releases/latest` writes
  nothing. Every firmware release runs it with its own tag, stable included,
  **Actions → Refresh the dev channel (catch up to stable)** runs it with
  `releases/latest` (or the `fw-v*` tag its `source` input names: a dev
  release whose own copy failed, finished without rebuilding anything; a
  dispatched release's re-run stops at its tag-exists check, and a pushed
  tag's re-run rebuilds and re-uploads every asset), then redeploys pages,
  and **Flasher Factory Images** refuses a `channel: dev` branch older than
  stable and brings the dev channel's copy along after a tag rebuild. The
  copies stay valid because every file a manifest names is an absolute URL on its own
  `fw-v*` tag, which the script checks before writing, and the Ed25519
  signatures cover those URLs rather than where the manifest is served from.
  It passes `--prerelease --latest=false` on every create and edit, deletes
  nothing, and fails if `releases/latest` moved; the button's last step checks
  that too, and that no asset was lost. Both flashers (and the Lab's native
  bench) now say whether the dev catalog's `fw_train` is newer, the same
  version, or older than the release the flasher is pinned to
  (`devChannelStanding`, pinned by `desktop_parity.test.js`), and never
  "ahead of stable": the desktop Flasher and the Lab pin the train they were
  built with, so after the next stable release copies itself to the dev
  channel an installed app would call that stable build ahead of stable.
  A stable release whose dev-channel step fails still leaves the channel
  behind until the button is pressed; the banner then says so. The device side
  needed nothing: its comparator already ranks stable above rc and dev at an
  equal triple, so a stable build on the dev channel is an ordinary update.
  Host-tested and dry-run against the public releases (read-only); the button
  had not been pressed when this was written.
- **Applies to:** every rolling pointer (`fw-dev-latest`, `flasher-latest`,
  `lab-latest`): something that runs on every release must keep it at least
  as new as what it shadows, or it rots on the day nobody cuts the release
  that used to feed it. And copy that orders two channels must read both
  versions, never assume the order.

## 2026-10-27 — Every firmware image called itself `arduino-lib-builder`, so neither flasher could name a board running SecuraCV

- **Symptom:** all 21 fw-v2.4.17 app images carry the Arduino core's
  `esp_app_desc_t`: project `arduino-lib-builder`, version `esp-idf: v4.4.7
  38eeba213a` (or `14a0af9`, `43a8f6d`). Both flashers read that record off
  a connected board, so a board already running SecuraCV showed as an
  Arduino sketch, the install verdict as "Version unknown", and an older
  image over a newer one gave no downgrade warning. Customs called it "a
  common stock image".
- **Cause:** the Arduino core's precompiled libraries define the descriptor,
  so the sketch's name and version never reach it, and no release step wrote
  it afterwards. The flashers' lookup was tested only on descriptors written
  by hand, never on one read out of a release image.
- **Fix:** `firmware/scripts/stamp_app_desc.py release` stamps each product's
  `asset_stem` and version into its app, recomputes the checksum byte and
  the appended SHA-256, and reads every stamped image back with esptool
  `image_info`; the run fails on an invalid checksum or hash. It runs in
  `firmware-release.yml` and `flasher-release.yml` after the last build and
  before anything copies, hashes, signs or merges an app
  (`scripts/tests/test_release_app_desc_stamp.py` holds the order), and is in
  `flasher-release.yml`'s tooling overlay, so a rebuild of an older tag
  stamps that tag's factory images too. It stamps only an image that
  already carries its version literal and its product id, so the `strings |
  grep -Fx` version guards keep testing the firmware and a build that
  identifies as another product is never named for its slot. In
  `firmware-release.yml` an app it refuses is moved aside, so that product
  drops out like a failed build rather than sinking the release, and the
  completeness gate weighs it; `flasher-release.yml` passes
  `--fail-on-refused`, which fails the run and leaves the app in place,
  because nothing gates its catalog's completeness. Published images are
  unchanged.
- **Applies to:** any step that edits an artifact's bytes (a stamp, a pad, a
  re-sign): it runs before the first step that hashes, signs, merges or
  attests that artifact (a `cp` included), a test reads the workflow to hold
  that order, and the artifact is read back with the tool the device side
  trusts. Test that readback failing, not only passing: esptool `image_info`
  exits 0 on an invalid checksum, so a gate that trusted the exit status, or
  stopped reading the words, would pass anything. A guard that greps an
  artifact for a string is void once a later step can write that string; the
  writer must refuse to be the guard's only witness. And a gate added to
  every product inherits the strictest product's stakes: keep the
  per-product failures per-product.

## 2026-10-27 — Signed and notarized, and the installer still said "open Terminal"; the reinstall link searched for a release GitHub's search does not list

- **Symptom:** after 2.4.17, `flasher-v0.12.2` and `app-v0.3.2` were
  signed and notarized and their release bodies said no Terminal step, yet
  both `.dmg` windows told people to paste `xattr -dr
  com.apple.quarantine …`, the Flasher's `desktop/INSTALL.md` still called
  the build unsigned, and the Flasher's "Get the latest version" button
  (and the FAQ) opened `releases?q=flasher-v&expanded=true`, which listed
  `flasher-latest` (an updater manifest, no installer) and a firmware
  release, not one Flasher release. A reader who landed on the pointer
  found "the versioned releases" with no link.
- **Cause:** signing was switched on in the workflow (`ENABLE_MACOS_SIGNING`)
  and the release body follows that switch, but the committed DMG artwork,
  one app's install guide and a compiled-in URL do not; nothing holds them
  to it (the 2026-09-03 lesson, again). And GitHub's release search is
  not an index of a tag prefix: it ranks by text, so a URL built on it can
  stop naming the right release without any change on our side.
- **Fix:** both generators (`desktop*/src-tauri/dmg/generate_background.py`)
  draw "First launch: macOS asks once" / "Click Open — no Terminal step"
  and send an unsigned build to `INSTALL.md`; both PNGs regenerated (no CI
  byte-gate draws them). `desktop/INSTALL.md` has the Lab's shape: signed
  first, the `xattr` / Open Anyway steps only under "An unsigned build".
  The in-app link and the FAQ open `https://securacv.com/download`, whose
  Flasher button opens the exact `flasher-v<x.y.z>` tag only once the
  website's exact-link /download page (and this repo's `downloads` carry
  into it) merges; until then that button still opens the same search. The
  `flasher-latest` and `lab-latest` bodies link the exact
  `releases/tag/<tag>` they point at.
- **Applies to:** every app target with committed installer artwork or a
  compiled-in "get a fresh copy" link. Point a link at a page we own or at
  `releases/tag/<exact tag>`, never at a search; and when a signing switch
  flips, grep the artwork generators and every `INSTALL.md` in the same
  change. The DMG windows of `flasher-v0.12.2` / `app-v0.3.2` and earlier
  keep the old panel until their next release; both guides say so.

## 2026-10-27 — fw-v2.4.17 published two classic-ESP32 factory images with the bootloader where their ROM never looks

- **Symptom:** `canary-esp32cam-2.4.17-factory.bin` and
  `canary-wroom-2.4.17-factory.bin` open with an ESP32 bootloader at 0x0 and
  hold no image header at 0x1000. Both flashers write factory images at flash
  0x0 and a classic ESP32's ROM loads the bootloader from 0x1000, so neither
  board would boot from them (read from the bytes; never bench-tested). The
  other 19 factory images on the release are right.
- **Cause:** `make_factory.py --bootloader-offset` defaulted to 0x0 for every
  chip and asked callers to pass 0x1000 for a classic ESP32; neither release
  path's `build_flash_manifest.py` nor `dev_flash.sh` did. Every gate passed:
  version string, slot fit, Ed25519 signature, and the flashers' 0x8000
  partition-table shape check.
- **Fix:** the offset comes from `--chip` (`ROM_BOOTLOADER`, held to
  esptool's table), the bootloader's header must name that chip, an unknown
  chip is refused without an explicit offset, and the merged file is read
  back before it is kept (`firmware/scripts/test_make_factory.py`, run in
  firmware.yml). Both flashers now also refuse, before writing, an image
  with no bootloader built for the connected chip where that chip's ROM loads
  it (the same table, chip ids included, held equal by
  `desktop_parity.test.js`). This change leaves the
  published 2.4.17 assets alone; `docs/RELEASE_BUTTONS.md` § Flasher Factory
  Images says what a rebuild of a published tag would replace, and why the
  desktop apps' compiled-in catalog weighs on that choice.
- **Applies to:** every packaging step with a per-chip constant (bootloader
  offset, flash mode, chip guard): key it on the chip and refuse a chip with
  no value, rather than a default that was right for every chip so far.
  firmware/LESSONS_LEARNED.md has the firmware side.

## 2026-10-27 — The browser flasher could never fetch a release: CORS

- **Symptom:** on the hosted Lab (`canary-local/flash.html` on GitHub Pages),
  after fw-v2.4.17 published, the page reported a connection problem and every
  product as unavailable. The release was there: `curl` fetched every asset.
  The desktop Lab and Flasher installed the same release without trouble.
- **Cause:** a browser cannot read a GitHub release asset. `github.com`
  answers `/releases/download/<tag>/<file>` with a 302 that carries no
  `Access-Control-Allow-Origin`, and `release-assets.githubusercontent.com`
  answers the 200 with none either, so the browser refuses the response
  whatever the page's own CSP allows. `api.github.com` does send the header,
  but its asset downloads redirect to the same host, so it is no way out.
  `flash.js` fetched `flash.json`'s `manifest_url` (and the dev channel's
  `DEV_FLASH_MANIFEST_URL`) and each manifest's `factory` URL straight from
  there, and `we2-flash.js` did the same for the Vision model, so on the
  hosted page none of those reads could succeed. Every test passed: the unit tests stub
  `fetch`, the browser probes stop at the Connect card (a manifest is fetched
  only after a chip answers), the CSP probe checks the policy rather than a
  cross-origin response, and the desktop apps fetch natively (Rust, no CORS),
  so the one path a browser takes was never run against the real host.
- **Fix:** `pages.yml` mirrors the pinned releases into the site:
  `canary-local/tools/mirror_release.py` copies `manifest_url`'s manifest, the
  Vision model's manifest and the dev channel's, byte for byte, and every file
  each lists, held to its manifest's SHA-256 and size, to
  `canary-local/firmware/<tag>/<file>`. A channel lands whole or not at all; a
  release not cut yet (the push deploy that merges a version bump runs before
  the tag exists) or one mid-upload is a `::warning::`, and a transport failure
  fails the deploy so the last good site stays live (a body cut off
  mid-read is retried like any transport error). `flash-core.js`
  `fetchReleaseAsset` reads that copy by the URL's own tag and file name, and
  nothing else, on every http(s) host: a fallback to the release URL, even on
  loopback, could never succeed, and would only turn the copy's honest 404
  into a false "connection problem". `flash.html`'s CSP dropped `github.com`
  and `*.githubusercontent.com` for the same reason. A 404 from the copy says
  *this site's copy* of the release (or of its Vision model) is not available
  yet, never that the release was not cut: the release is live for some
  minutes before the redeploy that copies it lands. A `?manifest=` override's
  404 names the override's server. The signed manifests are never rewritten,
  so the SHA-256 and Ed25519 checks bind the same bytes as before. Because a
  release made with the GITHUB_TOKEN fires no event, `firmware-release.yml`,
  `flasher-release.yml` and `vision-model-release.yml` dispatch `pages.yml`
  (default branch) once they publish, with a warning, never a failure, if
  that dispatch is refused; the copy holds what that branch's `flash.json`
  pins, plus `fw-dev-latest`, and the run summary says so rather than naming
  a tag it may not carry. `canary-local/tests/flash_mirror_probe.mjs` serves
  the page and a fixture mirror from one origin in Chromium, from a public
  host and from loopback, and fails on any request that leaves for
  github.com.
- **Applies to:** any page that fetches a release asset from a browser (a
  release download URL is for people and native clients, never for a page's
  `fetch`), and any test of a network path: a stubbed `fetch` proves the code
  called it, not that the host will answer a browser. Both desktop apps are
  unaffected and unchanged.

## 2026-10-10 — The 2.4.16 train: a Flasher release held `releases/latest` for three minutes, and four more things it turned up

- **Symptom:** run 38034898214's Linux leg logged "Couldn't find release
  with tag flasher-v0.12.0. Creating one." at 07:41:32Z, and
  `releases/latest`, the URL every Canary polls
  (`releases/latest/download/manifest-*.json`), pointed at the Flasher from
  07:41:33Z until the Lab publish run's keep-firmware-latest put it back at
  07:44:25Z. The Flasher's own repair ran at about 07:48.
- **Cause:** given a tag with no release, tauri-action creates an ordinary
  published release (`releaseDraft: false`), and GitHub makes it `latest` on
  the spot. The keep-latest job runs after both legs and finalize by design,
  so it can only close a window that opened minutes earlier.
- **Fix:** each leg of `desktop-flasher-release.yml` creates the release
  first with `gh release create --latest=false` (the second leg reads it
  back) and hands tauri-action its `releaseId`, so tauri-action never
  creates or edits a release. Finalize's body edit passes `--latest=false`,
  and its last step fails the run if `releases/latest` is not `fw-v*`.
  keep-latest stays as the backstop. The cost: a build that fails after the
  create leaves an empty release and its tag, which the planner reads as
  released. Re-run the failed jobs, or delete both before a fix that needs
  a new commit. The Lab was not exposed: its legs build a draft, and
  `lab-publish.yml` publishes with `--latest=false`. The same
  file's reconcile step had attached a second, unversioned
  `SecuraCV.Flasher.app.tar.gz(.sig)` (it compared the on-disk name, not
  tauri-action's `<Product>_<ver>_<arch>` one), and the release body called
  the Flasher "the SecuraCV Lab". Both are fixed, but not before
  flasher-v0.12.1 (2026-10-16) shipped with both again: the fix waited on a
  branch while the next release ran from `main`. A release fix lands before
  the next release, or that release repeats the fault.
- **Also this train:**
  - **Firmware first, then the apps that pin it.** Both desktop apps bake in
    `flash.json`, which pins an exact `fw-v` tag. The train pressed "Update
    everything" with `only: firmware`, waited for fw-v2.4.16 to publish, then
    pressed again for the rest. In one press, an app can ship pinned to a
    firmware release that does not exist yet.
  - **GitHub cuts a release body at 125,000 characters, silently.** The
    [2.4.16] section is 318,453, and fw-v2.4.16's page ends mid-sentence with
    no pointer. `firmware-release.yml` now caps the body at 120,000 bytes,
    before a bullet or heading, and links CHANGELOG.md at the tag. The
    manifests' 400-byte `release_notes` (`head -c 400`, which stopped
    mid-word) now end on a line boundary. Only the text changed; the
    manifests are still signed after it is embedded.
  - **A partition-table change cannot ship over OTA, so the release must
    say so where owners look.** 70d52902 moved the Vision C3 envs from
    0x140000 to 0x1E0000 app slots. An OTA rewrites the app, never the
    table, so fielded C3 Visions fail the 2.4.16 OTA and need one USB
    reflash. The only notice was one sentence 15 KB into the section: not at
    the top of the release, and not in the manifest notes Home Assistant
    shows. A partition change goes first in its version's section, naming
    the boards and the reflash, so it heads the release and lands inside
    the manifests' 400-byte notes.
  - **CloudKit's `check` read only the DEVELOPMENT schema.** Development
    creates fields on first write, so a green `check` said nothing about
    production, the one that refuses saves. `ios/scripts/cloudkit_schema.sh`
    now reads both and names the one that is short. Its index test also
    looked only for the dashboard's names (`recordName`,
    `createdTimestamp`); Apple's documented schema language spells those
    system fields `___recordID` and `___createTime`, and it now accepts
    either. Neither change has run against the real container yet.
- **Applies to:** every workflow that creates a release (decide what it is
  the moment it exists; a repair that runs last is a backstop, not the
  invariant), and every release body or notice that someone must read
  before installing.

## 2026-10-09 (c) — The Witness Wall compiles iPhone files, and its release watch named only `tvos`

- **Symptom (found by audit, not by a user):** the Wall compiles 15 Swift
  files from `ios/Shared` and `ios/Sources` (`tvos/WitnessWall/project.yml`,
  every `- path: ../../ios/...` source). `tvos.yml` rebuilt on them, but the
  tvos row's `watch` was `[tvos]`, so a change to only those files — the
  device figures regenerated for a new product — planned the Wall as
  "unchanged — nothing to do". Since `tvos-v0.2.4` six of them had moved.
- **Cause:** the 2026-09-23 (c) lesson (watch what the build embeds), on a
  target its test did not cover: that test follows Cargo path dependencies,
  and an XcodeGen source list is not one.
- **Fix:** the tvos watch names each file the Wall compiles from `ios/`
  (15 then, 16 once `DeviceGlanceCopy.swift` joined — file by file, not
  `ios/Shared`: the Wall compiles only part of that directory, and an
  iPhone-only edit must not ask for a TV release).
  `test_every_source_the_wall_compiles_is_in_the_tvos_watch` holds the list
  to `project.yml` both ways, and `workflows-lint.yml` now runs on a
  `project.yml` edit, so adding a shared source runs it.
- **Also this day:** both desktop release workflows built on Node 20 while
  every PR check (desktop-lab-check's staging step included) ran 22. They
  are on 22 now; the shipped Lab bundle is staged on the Node its checks ran.
- **Applies to:** every Apple target that lists sources outside its own
  directory. The iPhone target takes `ios/` whole and cannot miss one; a
  future Watch or Mac row that compiles shared files belongs in the same test.

## 2026-10-09 (b) — A draft release has no tag, and the planner read tags

- **Symptom:** a built-but-unpublished Lab draft re-planned as RELEASE on
  every press of "Update everything", which dispatched the same macOS and
  Linux build again. Four stale drafts (app-v0.1.1, 0.1.2, 0.2.0, 0.2.1)
  were still sitting in Releases.
- **Cause:** the plan step's comment said "a tag exists the moment a
  release is cut, draft or not". It does not: GitHub creates the tag when a
  draft is PUBLISHED (lab-publish.yml's own header says so).
- **Fix:** a `drafts` job lists draft releases (the one job holding
  `contents: write`, which listing drafts needs; it runs no repo code) and
  passes their tag names to `release_plan.py --drafts-file`. A draft at the
  source version is DRAFT_PENDING: not dispatched, and the row says how to
  publish it (the catalog's `draft_publish`). A stale draft below the
  published version changes nothing; `force` still rebuilds on purpose. A
  draft is not compared against the tree, so after a change that was not
  bumped, `force` is how the draft gets rebuilt before it is published (the
  row says so).
- **Applies to:** any target whose release workflow leaves a draft (today
  only the Lab). Delete stale drafts by hand; nothing else will.

## 2026-10-09 — No release CI published carried an SBOM

- **Symptom:** of the 64 published releases, 3 had `sbom-*.cdx.json`
  assets — `app-v0.1.0`, `flasher-v0.1.4` and `app-v0.2.2`, publishes that
  sent the `release` event — while README.md said the SBOMs are attached to
  every release. Every current release (`fw-v2.4.15`, `flasher-v0.11.9`,
  `app-v0.2.4`) was without them.
- **Cause:** the 2026-07-27 (b) lesson, a second time. `sbom.yml` attached
  on `release: published`, which GitHub never sends for a release created
  with the `GITHUB_TOKEN` — every release CI cuts.
- **Fix:** `sbom.yml` takes a `tag` through `workflow_call` (and
  `workflow_dispatch`, to backfill), builds from the tagged tree, and
  attaches. `firmware-release.yml`, `desktop-flasher-release.yml`,
  `lab-publish.yml` and the kernel's `release.yml` each call it after their
  publish job, as a reusable workflow, so a failed attach fails the run.
  `test_release_plan.py`'s `SbomsRideEveryRelease` holds every publisher to
  the call. Backfill is NOT available for the releases that went out
  without them: a dispatch with a tag builds from that tag's own tree (an
  SBOM must describe the tree it ships with), and every one of them predates
  `scripts/gen_firmware_sbom.py`, so generate-sbom fails there and attaches
  nothing. The next release on each train is the first to carry SBOMs; a
  dispatch with a tag works for any tag cut from 2026-09-20 on.
- **Generalize (again):** anything that must follow a CI publish is called
  or dispatched by the publishing workflow. A `release:` trigger only ever
  covers the human-published case.

## 2026-09-23 (c) — A file an app embeds from outside its directory is an input its watch must name

- **Symptom (caught before it was paid for):** hardening the Pi hub's
  provisioning executor and host runner changed bytes the desktop Flasher
  ships. `desktop/hub-io/src/provision.rs` embeds them with `include_str!`,
  and the Flasher seeds them onto the hub's card. Yet a change to those
  files alone would have left "Update everything" calling the Flasher
  unchanged: its watch named `desktop` and the files `build.rs` copies, not
  these five, and the planner decides "changed" only by a git diff over the
  watch.
- **Cause:** the watch follows what `build.rs` copies, and the
  2026-09-23 (b) test covers the pins files a release workflow reads.
  Nothing covered a file that a crate the app links by path embeds by
  literal path from outside the app's directory.
- **Fix:** the Flasher's watch now names
  `canary-local/devices/hub_seed.json`,
  `canary-local/devices/hub_provision_bundle.json`,
  `canary-local/tools/hub_seed_apply.py`,
  `canary-local/tools/hub_host_provision.sh` and
  `homeassistant/frigate/config.yaml`. A new test,
  `test_release_plan.py`'s
  `test_every_file_a_desktop_app_embeds_is_in_its_watch`, follows each
  desktop app's `Cargo.toml` path dependencies transitively. It fails when
  the target's watch does not cover a linked crate's directory, or a file
  that an `include_str!`/`include_bytes!` literal in that crate's `src/`
  names. It sets aside the `concat!(env!("OUT_DIR"), …)` form, which reads a
  `build.rs` copy the watch comments already track, and fails on any other
  form it cannot read rather than skipping it.
- **When that test runs (a gap still open when this was written):** only
  `workflows-lint.yml` (on a `.github` change) and "Update everything"'s
  "Self-test the decision engine" step run it. So a PR that adds an
  unwatched embed or path dependency under `desktop/` or `desktop-lab/`,
  and touches nothing under `.github`, never runs it. The first failure is
  then the next press of the button, which dispatches nothing, firmware
  included. The closing edit is to name the files the test reads (each
  linked crate's `Cargo.toml` and `src/`) in `workflows-lint.yml`'s two
  path lists. *Closed (2026-10-10):* both lists now name them for the
  Flasher, the Lab and the three crates they link (hub-core, hub-io,
  flash-engine); a new path dependency needs its pair added there too.
- **What the next press shows:** nothing this change caused. When this
  was written, the Flasher was already NEEDS_BUMP: `desktop/` had moved since
  `flasher-v0.11.9` (so had four of the five newly watched files), and
  `desktop/src-tauri/tauri.conf.json` still said 0.11.9. The new lines add
  reasons to that state; they do not create it. The lasting effect comes
  after the next Flasher release: from then on, a change to the hub bundle
  alone reports the Flasher as changed, where before it reported nothing
  to do.
- **Applies to:** the Flasher and the Lab. The Lab already watches all of
  `canary-local`, `desktop/flash-engine` and `desktop/hub-core`, and the
  test now pins those two crate lines, since it reaches hub-core only
  through flash-engine. A future Apple target that bundles a file by path
  belongs in the same test.

## 2026-09-23 (b) — A second app bundling the same sidecar is two pins, two udev paths and two configs

- **Symptom (caught before it was paid for):** the Lab gained the Flasher's
  native USB flashing (A14) — the same `espflash` sidecar, spawned through the
  shared `desktop/flash-engine`. Copying the Flasher's bundling naively would
  have shipped three latent failures at once: (1) a second
  `ESPFLASH_VERSION` + three `ESPFLASH_SHA256_*` pins in a second workflow,
  free to drift from the Flasher's, so the two apps could flash with
  different engines; (2) a Lab `.deb` installing the Flasher's udev rule at
  the Flasher's path, `/usr/lib/udev/rules.d/61-securacv-canary.rules` —
  and dpkg refuses to install a package that owns a path another installed
  package already owns, so anyone with both apps would have had the second
  install fail; (3) `externalBin` in the Lab's `tauri.conf.json`, which
  tauri-build enforces for EVERY target it builds — including the iPad
  shell's local recipe (`desktop-lab/MOBILE.md`), which would have died on a
  missing `espflash-aarch64-apple-ios` that nothing could ever provide.
- **Cause:** a sidecar is more than a binary. It is a pin set in a release
  workflow, a Linux access rule in a package, and a config key the build
  script checks — and each of those has an identity (a value, a path, a
  target list) that a copy duplicates.
- **Fix:** `desktop-release.yml` carries the Flasher's bundling steps with
  only the sidecar directory swapped, and
  `canary-local/tests/desktop_parity.test.js` holds the two step bodies
  equal across the two workflows. (The four pins were first copied into
  both workflows and held equal by that test; they now live in one file —
  see "Closed" below.) The udev rule is ONE file,
  byte-equal in both apps (asserted), installed under two names
  (`61-securacv-canary.rules` from the Flasher, `61-securacv-lab.rules` from
  the Lab) — the rules are idempotent, so both present changes nothing.
  The Lab's `externalBin` lives in `tauri.macos.conf.json` and
  `tauri.linux.conf.json` (merged per target), the two platforms the release
  bundles, and the Lab's `native_capabilities().serial` is scoped to the
  same two, never to "any desktop". And both
  workflows' macOS steps now prove the per-arch sidecars are their arch and
  the universal one carries both — lesson (z) applied to `espflash`, which
  had only ever been `file`'d.
- **Review follow-up (same day):** the Linux step had only ever been
  `file`'d too — both workflows now fail unless it reports an x86-64 ELF —
  and the `cargo install` fallback, which no sha256 pin covers, ran on any
  `curl` failure without a word; on both platforms, in both workflows, it
  now prints a `::warning::`. The rule's two hand copies (the AppImage
  heredocs in both `INSTALL.md`s) are held to the rules file by
  `desktop_parity` too. And "the platform bundles it" is not "it is here":
  the Lab's `serial` is also a runtime check that the sidecar is a
  non-empty executable file where the spawn looks, so a dev build on the
  empty compile-only stub never lights a bench that can only fail at spawn.
- **Closed (A21, same day):** the gap this entry left open — the pins
  lived only inside the two workflows, and neither app's
  `release-targets.yml` watch covered them, so a pin bump alone marked
  neither app as changed and "Update everything" reported "nothing to do"
  for a new flash engine — is shut. `ESPFLASH_VERSION` and the three
  `ESPFLASH_SHA256_*` live in ONE file, `.github/espflash-pins.env`, which
  both workflows read in an identical "Load the espflash pins" step
  (parsed, never sourced: only the four keys, each in its shape, reach
  `$GITHUB_ENV`, and a missing, doubled, malformed or stranger line fails
  the release) before either bundle step, which keep their sha256 checks
  and lipo / x86-64 proofs unchanged. Both apps' watches name the file.
  `desktop_parity` holds the step equal across the workflows, refuses a
  second copy of any pin in either one, and RUNS the step against the
  real file and seven bad ones; `test_release_plan.py` fails any target
  whose release reads a `.github/*.env` its watch doesn't name.
- **Applies to:** every sidecar a second app bundles (espflash today;
  rpiboot if the Lab ever flashes a Pi), and every packaged file two apps
  share. Pin shared values in one file both workflows read, and name that
  file in every app's watch that ships it — a value inside a workflow is a
  release input no watch can see; give each package its own installed path
  for a shared file; and scope a build-script-enforced key to the targets
  that can satisfy it.

## 2026-09-23 — A `-sys` crate that links nothing can still crash the app

- **Symptom (caught before it was paid for):** the Lab's menu bar companion
  turned on tauri's `tray-icon` feature. On Linux that brings in
  `libappindicator-sys`, and the 2026-09-21 rule below ("diff the new
  `-sys` deps against the apt block") found nothing to install — the crate
  has no build script and links no library. It `dlopen`s
  `libayatana-appindicator3` the first time a tray is built and **panics**
  when no candidate loads; with the Lab's `panic = "abort"` release profile
  that is a crash at launch on any desktop without the library (an AppImage
  on a minimal distro, a `.deb` forced in without its depends).
- **Cause:** a runtime-loaded library is invisible to every build-time
  check. The build is green, the tests are green, and the dependency exists
  only as a string inside the crate's loader.
- **Fix:** the Lab's `.deb` depends on `libayatana-appindicator3-1`
  (`tauri.conf.json`, asserted by `canary-local/tests/lab_settings.test.js`
  whenever the feature is on), and `companion.rs` probes the loader's own
  four library names with the same `libloading` before building the tray —
  no library, no tray, the app runs on. **The general rule:** when a new
  `-sys` crate shows up in the 2026-09-21 diff, read its source for
  `dlopen`/`libloading` as well as its build script; a runtime library
  belongs in the package's depends, and a loader that panics needs a probe
  in front of it.
- **Applies to:** the Lab (fixed). The Flasher carries no tray; if it ever
  gains one, it needs the same depends line and the same probe.

## 2026-09-21 — A new native crate is a release-workflow edit, not just a Cargo.toml line

- **Symptom (caught before it was paid for):** adding `serialport` to the
  Lab (`desktop-lab/src-tauri`, the A4 port-enumeration seam) compiled
  locally on macOS-style setups but would have failed the next **Linux**
  release build: the crate pulls `libudev-sys`, whose build script needs the
  `libudev-dev` system package, and the Lab's release workflow
  (`desktop-release.yml`) did not install it. Nothing on a PR would have
  said so — `desktop-lab/src-tauri` had no PR-triggered CI; the first red
  signal would have been the release run itself. (Closed 2026-09-22:
  `desktop-lab-check.yml` now compiles, lints and tests the crate on every
  PR that touches it or what it bundles, with the release workflow's own
  apt block, so a crate that outgrows that block fails on the PR.)
- **Cause:** each app's release workflow carries its own hand-listed
  Linux `apt-get install` block, and a crate's system-library needs live in
  the crate, not the workflow — so adding a dependency silently outgrows
  the dependency list of every workflow that builds it. The Flasher's
  workflows already installed `libudev-dev`
  (`desktop-flasher-release.yml`, `desktop-hub-core.yml`) because the
  Flasher adopted `serialport` first; the Lab's list was a snapshot of a
  serialport-less past.
- **Fix:** `libudev-dev` added to `desktop-release.yml`'s Linux build deps.
  **The general rule:** when a Rust dependency lands in ANY app crate,
  diff the crate's new `-sys` transitive deps against the Linux `apt-get`
  block of every workflow that builds that crate — and check the other
  app targets for the same crate while there (macOS and Windows bundle
  their equivalents; Linux is the one that installs at build time).
- **Applies to:** the Lab (`desktop-release.yml` — fixed), the Flasher
  (already carried it), hub-core checks (already carried it), and any
  future `*-release.yml` that builds a Tauri crate: copy the dependency
  block from a workflow that already builds the same crates, not from the
  template that predates them.

## 2026-09-08 — A new CloudKit field is a release step, not just a Swift edit

- **Symptom (not yet paid for — the gate exists so it never is):** the iOS
  app gained a field on the `PairedDevice` record (`tlsCertFP`, the pairing
  receipt's TLS certificate fingerprint, so a second iPhone can dial and
  check an https Canary). CloudKit auto-creates the field in DEVELOPMENT on
  first write; PRODUCTION rejects every save that carries a field its schema
  lacks, and `CloudSync.push` swallows the error by design — so shipping the
  app before promoting the schema would silently stop fleet sync for every
  user, with nothing in any log.
- **Cause:** the schema is deployed deliberately (`ios/scripts/cloudkit_schema.sh
  promote`), and nothing in the Swift build knows whether that happened.
- **Fix:** the field is in the script's `requirements` table (cross-checked
  against the Swift sources by `scripts/lint_cloudkit_container.py`), so
  `cloudkit_schema.sh check` fails until it is promoted. **Before the next
  iPhone/iPad release, run `ios/scripts/cloudkit_schema.sh promote`** from a
  machine with the CloudKit CLI token; treat a red `check` as a release
  blocker.
- **Applies to:** every Apple target that writes a CKRecord (iPhone/iPad
  today; the Wall if it ever does). The general rule: a new `record["…"]`
  key is a schema migration, and the table in `cloudkit_schema.sh` is where
  it is declared.

## 2026-09-08 — A registry probe must accept every manifest media type the builder writes

- **Symptom:** `Add-on image` → *Verify publicly installable* red on every
  `main` run from 2026-08-30 to 2026-09-08 with HTTP 404 for all four
  arch/tag pairs, while both build legs had pushed successfully. The first
  fix (2026-09-03) read the 404s as a private package and added an
  authenticated cross-probe; the next run then said *not pushed*.
- **Cause:** the probe's `Accept` header listed the OCI *index* and the two
  Docker manifest types but not `application/vnd.oci.image.manifest.v1+json`.
  buildx with `provenance: false` pushes a single-arch image as a plain OCI
  manifest, and GHCR answers a missing type with 404 whose body reads "OCI
  manifest found, but Accept header does not support OCI manifests" — the
  same status a genuinely missing tag returns, so the script's own
  classification could not see the difference.
- **Fix:** `privacy_witness_kernel/verify_published_image.sh` accepts all
  four media types; run from an anonymous client it now reports every image
  public and pullable. When a registry probe returns 404, read the response
  body before believing the status.
- **Applies to:** every workflow that probes a registry manifest (the add-on
  gate today; the container-images workflow if it ever grows one).

## 2026-08-09 — a wire field that only the firmware could read

**Symptom.** Every display in the fleet drew a generic symbol in the iPhone
app instead of its own picture, on hardware whose drawing had been in the
figure ledger for months.

**Cause.** Two lookups existed for "what does this device look like": by
device type, and by BOARD. The firmware had both (`common/core/fleet_figures.h`
— `figure_for` and `figure_for_hardware`). The apps had only the first. And the
first is deliberately incomplete: several products share one device type, so
those types are absent from the map on purpose, and every non-nightlight
display self-reported the family string `canary-display`, which is one of them.
So the app asked the only question it could ask, got the correct answer "I
cannot tell", and drew the honest fallback — forever.

**Lesson — a capability that exists on one side of the wire is not shipped.**
The board-precise lookup was real, tested, and unreachable by any client,
because nothing put the board id on the wire. When you add a second, stricter
way to identify something, check every consumer can actually obtain the input
it needs; a generator that emits a C++ table and no Swift one has shipped half
a feature, and the half that is missing is invisible from the half that works.

**Applies to every target.** The fix emits the board map to Swift alongside
the C++ header from the same generator run, so the two cannot drift; the iOS,
watch and widget bundles all compile `ios/Shared`, so they gained it together.
Anything that later grows its own copy of the figure lookup should read it
from the generator, never hand-maintain a third table.

**Related, same day.** The 7" display's brightness control had the mirror-image
problem: `/api/set` accepted `day_pct` on a board whose backlight is binary in
hardware, so the app's slider wrote a value that could not do anything, while
the knob that DOES dim that glass (`bright_pct`, a rendered scrim) was reachable
only from the on-glass menu. Same shape of bug — a working mechanism with no
path to the client — and the same fix: serve the capability, let the device
declare it, and let the app render what the device says it has.


## Principles (hold these on every app target)

1. **Dereference symlinks when copying a payload into a bundle.** Use
   `cp -RL` (or `cp -a --dereference`, `rsync -L`, `ditto` follows by
   default). App bundlers (Tauri, Xcode resource copy, electron-builder)
   reject a dangling link with a confusing "resource … doesn't exist" even
   though the copy step "succeeded". Upstreams love shipping symlinks that
   point *outside* the directory you copy.
2. **Pin or log every upstream ref.** An empty ref (e.g. `USBBOOT_REF=""`)
   tracks a moving default branch and will break you with no change on your
   side. Always print the resolved commit SHA in the build log; replace the
   empty ref with the exact tag/SHA once it's validated on real hardware.
3. **Prove the bundle before you publish.** Every app workflow has a
   build-only path — run it first, publish only after it's green:
   - `desktop-flasher-release.yml` → `dry_run: true` (build only)
   - `desktop-release.yml` (Lab), `ios-release.yml`, `tvos-release.yml` →
     `publish: false` (build only)
4. **Verify a bundled resource exists in the copy step**, so the failure is
   a clear line in *that* step, not an opaque bundler abort 3 minutes later:
   `test -s "$res/bootfiles.bin" || { echo "::error::payload missing"; exit 1; }`
5. **One button for the whole pipeline — and it is the master button.** The
   whole-pipeline launcher used to be `release-one-click.yml`, which ran a
   ticked set unconditionally; it was retired on 2026-09-08 (entry below)
   because every combination it offered is an `only:` / `force:` setting of
   "Update everything (only what needs it)" (Principle 10). The firmware
   release — the OTA `.bin` images *and* the browser-flasher factory images +
   `manifest-flash.json` — is one of its targets like any other, and is
   always a publish, never a smoke run. `firmware-release.yml` also takes
   `channel` + `version` directly (Actions → "Firmware Release"), which is
   what the button dispatches and the only path to a dev-channel build.
6. **`releases/latest` belongs to the firmware — the apps must never take it.**
   Every Canary polls `releases/latest/download/manifest-<product>.json`
   (each project's `config.h` `SECURACV_OTA_MANIFEST_URL`), and GitHub's
   "latest" is the newest published release of **any** kind. The desktop apps
   ship from the same release namespace, so publishing `flasher-v*` / `app-v*`
   silently re-points the whole fleet's update URL at a release with no
   manifests in it. `.github/actions/keep-firmware-latest` enforces it from
   both sides — the app workflows call it (CI-created releases don't fire
   `release:` events), and `release-latest-guard.yml` catches every
   human-created one.
7. **A compiled-in URL is a promise the release has to keep.** If firmware
   polls a manifest, some workflow must *sign* that manifest — otherwise the
   product is flashable and structurally unable to update, and says nothing
   about it. `firmware/scripts/check_ota_channels.py` proves the two sides
   match, statically, on every PR. A flavor with no channel yet is declared in
   that script with a reason; silence is not an option.
8. **An app release version that already exists is not a release.** The app
   workflows derive the tag from `tauri.conf.json`, so publishing without
   bumping rewrites the assets of a shipped release instead of cutting a new
   download. Bump first, then publish.
9. **A wired pipeline is not a working pipeline — build the DEV half too.**
   A release workflow that is gated behind an account nobody has yet (an
   Apple Developer program, a signing secret) verifies *nothing* until the day
   someone enables it — which is the worst possible day to discover it never
   worked. Every app target therefore gets a second, ungated workflow that
   exercises everything not requiring permission: compile the app, run its
   unit tests, on a simulator, with `CODE_SIGNING_ALLOWED=NO`. Today: `tvos.yml`
   (dev) alongside `tvos-release.yml` (prod). The gate belongs on the *upload*,
   never on the *build*.
10. **One button that only does what's needed.** `release-everything.yml`
   ("Update everything (only what needs it)") compares every target's source
   version against what's actually been tagged and dispatches only what is
   genuinely ahead — apps, firmware, and the site. Targets are declared in
   `.github/release-targets.yml`; the decision engine
   (`.github/scripts/release_plan.py`) is unit-tested, and the suite also
   validates the catalog against the repo, so a renamed workflow or moved
   version file fails CI instead of failing a release. Prefer it over pressing
   per-target buttons and guessing what moved. `force:` (a target name,
   comma-separated names, or `all`) is the unconditional "run these now" mode
   for when you know exactly what you want, and `only:` narrows the run to one
   target — the two knobs that made the separate launchers redundant.
11. **A new board reaches the flasher when a release carries it.** The
   in-browser flasher lights a product up from `manifest-flash.json` in the
   release it reads (`releases/latest`, or `fw-dev-latest` via
   `?channel=dev`). Adding a board to `flash.json` + the release workflows is
   necessary but *not sufficient* — the product stays "unavailable" until the
   **next firmware release is actually cut**. After adding a board, cut a
   release (the master button, Principle 10) or it will never appear, no matter
   how correct the wiring is.
12. **A button must know its own preconditions.** "Release the firmware" with no
   signing key isn't a release, it's a 20-second failure in a different run with
   the real consequence three inferences away. Preconditions the repo can check
   belong in the plan, stated before anything is dispatched —
   `release-targets.yml` carries `gate_var` + `gate_reason` for exactly this, and
   `ota_key_state.py` answers the key question without needing the key.
13. **The same fact in N files is N-1 chances to be wrong.** Each app states its
   version three times (`tauri.conf.json` names the tag, `Cargo.toml` is what the
   app tells the *user*) — and a guard covering two of the three is worse than
   none, because it reads as covered. If a value must repeat, one script holds
   them together: `desktop/scripts/check_app_versions.py`.
14. **The two flashers do not share a frontend.** `canary-local/assets/` (browser)
   and `desktop/src/` (desktop app) are separate UIs over the same catalog. A
   user-facing diagnostic added to one leaves the other vague — fix both, or
   half your users get the unhelpful version.

## Entries

### 2026-09-03 — The release notes said the false privacy claim was fixed; the installer's own background image still made it

- **Symptom:** Lab 0.2.4's notes celebrated exact network claims ("talks
  only to your own devices") while the committed DMG background —
  the first thing a macOS user sees when they open the installer — still
  read "nothing phones home", and the bundler's `longDescription` (the
  .deb/AppImage store text) called the fetched `latest.json` a "signed
  update manifest". Caught by review on the release-bump PR, not by any
  gate.
- **Cause:** a privacy/network claim lives on more surfaces than the file
  being edited: committed installer artwork (`src-tauri/dmg/background.png`
  + its generator), `tauri.conf.json`'s `longDescription`, README, release
  notes, and in-app copy — and nothing holds them together. And "signed
  update manifest" overstated the mechanism: Tauri verifies the
  installer's signature from `platforms[*].signature`; the manifest's own
  version/notes/URLs are outside any signature.
- **Fix:** reword every surface in one commit and regenerate the DMG
  background from its generator (no CI byte-gate exists on it — the
  committed PNG only changes when someone re-runs the generator, so the
  generator edit alone fixes nothing a user sees).
- **Applies to:** every app target with committed installer artwork or
  store descriptions. When a network/privacy claim changes, grep the
  claim's old wording across the app's whole directory — artwork
  generators included — and describe signing by what is actually signed
  (the artifact, unless the manifest itself carries a verified signature).

### 2026-08-23 — The dev channel quietly had no AMOLED: two workflows, one product list, no gate comparing them

- **Symptom:** the Canary Glance AMOLED read "no published release yet" on
  the dev channel while every sibling board was there. Nothing was red:
  the Flasher Factory Images runs were green.
- **Cause:** `firmware-release.yml` and `flasher-release.yml` each carry
  their OWN copy of the display PlatformIO env list, and when amoled241
  was added only the firmware release's list gained it. The factory-image
  path's display builds are non-blocking by design (a per-variant
  `::warning::`, then the product just isn't in the manifest), so the drop
  was silent — the same failure shape as 2026-07-28 (i), reached through a
  different door. `build_flash_manifest.py` knew the product all along;
  the env simply was never built on that path.
- **Fix:** add `canary-display-amoled241` to `flasher-release.yml`'s
  display env loop (this entry's commit).
- **Applies to:** every place a product list is duplicated across
  workflows. When a board/env/product is added, `grep -rn` its env name
  across `.github/workflows/` and expect a hit in BOTH release paths
  (firmware release AND factory images) — one green run proves only the
  list it ran from. The release path's product-drop gate catches a product
  that vanishes between two firmware releases; nothing yet compares the
  two workflows' lists to each other, so the grep is the gate. *(Closed
  2026-09-08 for the PlatformIO env half: both workflows derive that list
  from `firmware/flavors.json`; see that entry. Still typed in both: the
  arduino-cli profile flavors (watch / dash / modes), and
  `build_flash_manifest.py` still types the product → build-dir map — for
  those the grep is still the gate.)*

### 2026-08-22 — The upload succeeded, the tag was cut, and TestFlight showed nothing: the tvOS plist never declared export compliance

- **Symptom:** tvos-v0.2.2 uploaded to App Store Connect with "No errors
  uploading archive", the workflow went green and tagged the version — and no
  build appeared in TestFlight. Nothing was broken on our side to look at.
- **Cause:** `ITSAppUsesNonExemptEncryption` lives in the iPhone app's two
  Info.plists (added precisely "so TestFlight builds don't park on Missing
  Compliance") but was never copied to `tvos/WitnessWall/Support/Info.plist`.
  Without it, App Store Connect accepts the build and then parks it on the
  manual export-compliance questionnaire — invisible and uninstallable in
  TestFlight, with the only signals living in ASC's web UI and the account
  holder's email, neither of which CI can see. A green "upload" step proves
  delivery, not distribution.
- **Fix:** declare the key in the tvOS plist (this entry's commit) so every
  future build clears compliance automatically. The already-uploaded build is
  released by answering the questionnaire once in App Store Connect →
  TestFlight → the build's "Manage" link.
- **Applies to:** every current and future App Store Connect target. When a
  new Apple target is added, its Info.plist must carry the same declaration —
  and remember the general shape: a per-platform plist is a copy, not a
  shared file, so an "every build parks" fix on one platform fixes exactly
  one platform.

### 2026-08-22 — A CLI cleanup changed one flag to positional, and the workflow that broke was the one no PR gate compiles

- **Symptom:** the fw-v2.4.13 release published every board's firmware, then
  went red 20 minutes later on "vision model asset never landed" — the chained
  `vision-model-release.yml` run had died in 2 seconds on
  `ota_release.py: error: unrecognized arguments: --firmware`.
- **Cause:** `ota_release.py`'s `sign` subcommand takes the binary as a
  positional argument, and `firmware-release.yml` calls it that way — but
  `vision-model-release.yml` still passed `--firmware`. A script's CLI is a
  wire contract with every workflow that shells out to it, and nothing
  compiles a workflow's inline bash: the first execution IS the test, and for
  a release-only workflow that execution is a release.
- **Fix:** pass the path positionally (this entry's commit), and when changing
  any `firmware/scripts/*` CLI, `grep -rn` the script's name across
  `.github/workflows/` — every hit is a caller on the same contract.
- **Applies to:** every workflow that shells out to a repo script — the
  firmware release, the vision model asset, the factory-image rebuilds, and
  any future chained dispatch. The failure mode is invisible until the one
  moment it matters.

### 2026-08-09 — A committed build number of `1` meant every marketing version got exactly one upload, ever

- **Symptom:** an App Store Connect / TestFlight build could never be respun.
  Re-uploading the same marketing version is rejected as a duplicate, so a
  transient upload failure, a signing hiccup, or a one-line fix all cost a
  **marketing version bump** — and the version that failed is burned, because
  the workflow's own guard refuses a tag that already exists.
- **Cause:** `ios/project.yml` and `tvos/WitnessWall/project.yml` both commit
  `CURRENT_PROJECT_VERSION: "1"`, and neither release workflow overrode it. App
  Store Connect identifies a build by **(marketing version, build number)**, so
  a constant build number collapses that pair to just the marketing version.
  It looked harmless because the marketing version was bumped every time
  anyway — the constraint was invisible until someone needed a second build of
  one version.
- **Fix:** pass `CURRENT_PROJECT_VERSION="$BUILD_NUMBER"` on the `xcodebuild`
  command line at archive time, sourced from `${{ github.run_number }}`.
  Three details that are the whole point:
  - **The command line, not the project file.** It reaches every target in the
    scheme, and the watch app and widget extension MUST carry the same build
    number as the host app or App Store validation rejects the bundle.
  - **`<run_number>.<run_attempt>`, not a commit count and not either half
    alone.** The counter has to count **attempts, not content**: the respin
    case is "same commit, upload again", so a commit count emits the same
    value twice and is rejected identically — it looks like a fix and isn't
    one. And `run_number` alone fails the same way, because GitHub's **Re-run
    jobs** reuses the run: `run_number` does not move, only `run_attempt`
    does, and a re-run after an accepted upload with a failed later step is
    exactly the retry an operator reaches for. Composed they only ever
    increase (42.1 → 42.2 → 43.1), and a dotted `CFBundleVersion` is compared
    component by component. *(The first version of this fix used `run_number`
    alone and had to be corrected in review — the trap is convincing.)*
  - **A local fallback** (`: "${BUILD_NUMBER:=1}"` in the tvOS script) so a
    developer run still works, where uniqueness is nobody's problem.
- **Applies to:** both Apple targets, fixed together. The iPhone app is where
  it was noticed; tvOS carried the identical setting and would have hit the
  identical wall on its first respin. Any future signed target that inherits a
  committed `CURRENT_PROJECT_VERSION` needs the same override — the value in
  the project file should be read as a placeholder, never as the build number.
### 2026-08-09 — A six-minute emulator rebuild died on "fetch first", and it read like a build failure

- **Symptom:** the "Rebuild emulator dist (pinned emsdk)" run dispatched for
  #1536 went red on a job named `rebuild`. Every signal said the emulator had
  failed to compile.
- **Cause:** it compiled fine. The logs end with `OK: canary-wap-audio`, a
  clean `git commit` of the regenerated bytes, and then
  `! [rejected] HEAD -> <branch> (fetch first)`. The workflow checks out the
  branch, installs emsdk, compiles every flavor, commits and pushes — and one
  ordinary push to that branch anywhere inside the window makes the final
  `git push` a non-fast-forward. The rebuilt bytes existed only on the runner
  and went away with it. A one-line docs push cost the whole rebuild.
- **Fix:** rebase and retry, three attempts, in the push step. `dist/` is
  generated output no human edits, so replaying our own regenerated bytes on
  top of whatever landed is always the correct merge. A rebase that genuinely
  conflicts means the arriving commits changed firmware and these bytes are
  stale regardless — that now fails loudly and asks for a re-dispatch, rather
  than pushing a rebuild of an older tree over a newer one.
- **Applies to:** any workflow that builds for minutes and then pushes to the
  branch it was dispatched on. The push is not the cheap part of that job —
  it is the only part holding the result, and it is the part most exposed to
  everyone else's timing. Treat a bot push to a live branch as contended by
  default: rebase, retry, and make the failure say which half broke. Naming
  matters too: a job called `rebuild` that fails at its push step reads as a
  build failure to every human and every notification.
- **Note for operators:** this workflow's push still does not retrigger CI
  (default `GITHUB_TOKEN`), so after it lands you owe the branch another push
  of your own — and it **must touch a path the workflow filters on** or
  nothing runs at all. `canary-local.yml` watches
  `firmware/projects/canary-display/**`, `firmware/common/**`,
  `firmware/envs/**`; `firmware.yml` watches `firmware/**`. A docs-only
  commit at the repo root matches neither and leaves the PR at zero check
  runs, which reads as "queued" rather than "never started". Don't make that
  push while a rebuild is in flight either — that is the race above. The two
  failures compose: a docs push that retriggers nothing can still land
  mid-rebuild and destroy it, costing you the build AND the signal.


### 2026-08-08 — Five Lab releases built green and shipped to nobody, because "publish" was a human click no automation could make

- **Symptom:** the Lab's self-updater, shipped in 0.2.0, had never delivered a
  single update. Nothing was red. `desktop-release.yml` had succeeded every
  time, the installers were built and signed, and `docs/RELEASE_BUTTONS.md`
  said the release was done. But `app-v0.1.0` was the only Lab release ever
  published; drafts for **0.1.1, 0.1.2, 0.2.0, 0.2.1 and 0.2.2** were all
  sitting unpublished, and there was no `lab-latest` tag at all.
- **Cause:** the Lab is released as a draft on purpose, and a draft reaches
  nobody — no git tag, no public asset URLs, and `lab-latest` (the pointer the
  app polls) never moves. Finishing it was a human clicking Publish in the
  GitHub UI. That is not a step a release button, a script, or an agent can
  perform, so every release that nobody hand-finished simply stopped there,
  looking complete. The failure mode is silence: a *successful* build is
  indistinguishable from a shipped one.
  The reason it had to be a human is real, and it is the trap anyone
  automating this will hit: **GitHub suppresses `release:` events for releases
  published with the default `GITHUB_TOKEN`** (its recursion guard). A human
  publish fires `release: published`; a CI publish does not. Both
  `desktop-lab-updater-pointer.yml` (advances `lab-latest`) and
  `release-latest-guard.yml` (puts `releases/latest` back on the firmware)
  triggered on that event — so naively adding a publish step to CI would have
  made the release public while *silently* leaving the pointer stale. That is
  worse than the original bug: it looks shipped and still updates nobody.
- **Fix:** `lab-publish.yml` — a dispatchable button that publishes the newest
  draft and then **calls** both follow-ups instead of waiting for an event that
  will not come. Two details are load-bearing:
  - it publishes with `--latest=false`, so an app release can never take
    `releases/latest` from the firmware the fleet polls, and runs
    `keep-firmware-latest` anyway because the action is idempotent;
  - it invokes the pointer as a **reusable workflow** (`uses:`), not
    `gh workflow run`. A fire-and-forget dispatch would let a broken updater
    manifest pass for a successful publish — exactly the silent failure the
    pointer workflow exists to prevent. As a `uses:` call, its failure fails
    the publish.
  It also refuses to publish a draft older than what `lab-latest` already
  serves, since publishing is irreversible and would strand the installed base.
- **Applies to:** every target that leaves a draft or defers a publish step.
  The Flasher already had this shape — `desktop-flasher-release.yml` publishes
  from CI and calls both follow-ups directly — which is why it never
  accumulated drafts. The Lab was the outlier. **If a release path ends in a
  human action, that path has an unbounded queue in front of it; give it a
  button, and make the button call whatever the human's click used to
  trigger.**

### 2026-08-08 — A compile-time flag meant to protect the simulator hid an entire subsystem from the compiler, and the App Store release was its first type-check

- **Symptom:** `ios-release.yml` failed at **Archive**, three minutes into a
  real publish, with `cannot convert value of type 'CKRecord.Reference' to
  expected argument type 'CKRecord.ID'` in `HouseholdShare.swift`. Every other
  check was green, on that commit and on the two PRs that introduced the file.
  The remaining publish steps — export, watch-app embed proof, upload, tag —
  were skipped, so the app simply did not ship.
- **Cause:** `ios/scripts/heal.sh` builds the simulator app with
  `SWIFT_ACTIVE_COMPILATION_CONDITIONS=… SECURACV_NO_CLOUDKIT`, for a good
  reason that is documented at length beside it: an unsigned build carries no
  iCloud entitlement, and constructing a `CKContainer` without one does not
  fail, it **traps** — uncatchable from Swift, so the app aborts at launch and
  every test "fails" for reasons unrelated to iCloud.
  That reasoning is about **runtime**. But `#if` does not hide code from the
  runtime — it hides it from the **compiler**. So every CloudKit path in the
  app (`HouseholdShare`, `CloudSync`, `AwayPush`'s cloud branches) was never
  compiled by CI at all, and a signed release build was its first and only
  compiler. A type error sat in `main` through two green PRs.
- **Fix:** keep the flag on the build that *runs*, and add a second pass that
  only *compiles*. `heal.sh` now builds the same scheme a second time with the
  flag absent and `build` instead of `build test`. Compiling and linking an
  unsigned app is fine — it just cannot run, and nothing runs it, so the
  `CKContainer` trap never gets the launch it needs. Own derived data
  (`build-cloudkit/`) so it cannot disturb the products the watch-app embed
  proof reads out of `build/`.
- **Applies to:** every target that compiles code out for CI — and that meant
  **tvOS today, not someday.** The first draft of this entry said tvOS "will
  need the same pass if that app grows CloudKit code"; review pointed out it
  already has, in `ResidentWatch.swift`, which carries four
  `#if canImport(CloudKit) && !SECURACV_NO_CLOUDKIT` branches that
  `tvos.yml` has never compiled. `tvos.yml` now runs the same non-running,
  flag-free `xcodebuild build` pass.
  **The general rule: a compile-time flag that exists to protect a build from
  RUNNING code must never be the only build that TYPE-CHECKS it.** When you
  add a `#if` around a subsystem for CI's benefit, add the pass that still
  compiles it, in the same change.
  And the meta-lesson, which is why this bullet reads the way it does: when
  you write "applies to X **if** Y", go and check whether Y is already true.
  Here it was, and the phrasing would have left a live hole behind a sentence
  that sounded like diligence.

### 2026-08-06 — A shared library's host tests were linkable all along; the first project to `#include` it linked three `main()`s into the firmware

- **Symptom:** `PlatformIO Build (canary-display)` failed at the very end, in
  `ld`, with `multiple definition of 'main'` — three times over, naming
  `test_fleet_beacon.cpp`, `test_fleet_beacon_udp.cpp` and
  `test_fleet_roster.cpp`. Every one of those files is a **host test**, and none
  of them has any business being in an ESP32 image. Nothing about the change
  that triggered it went near a test or a build file.
- **Cause:** `firmware/common/fleet_link/library.json` declares
  `srcFilter: ["+<*.cpp>"]` over a **flat** directory — headers, sources and
  `test_*.cpp` all side by side — so the manifest says "compile the tests."
  That had been true since the library landed and had never once mattered,
  because no project's `#include` graph reached `fleet_link` through the LDF:
  the firmwares that use the beacon include `<fleet_beacon.h>` via a plain `-I`,
  which resolves the *header* without ever making PlatformIO treat the directory
  as a library. The moment one display source did
  `#include "fleet_link/fleet_beacon_udp.h"`, `lib_ldf_mode = deep+` discovered
  the library, honored the manifest, and swept all three tests in.
- **Fix:** `srcFilter: ["+<*.cpp>", "-<test_*.cpp>"]`. `common/csi` gets the
  same protection for free by keeping real sources under `srcDir: "src"` while
  its tests sit at the top level — a flat library has to say it explicitly.
  **Two things to carry forward:** (1) a header resolving through `-I` is *not*
  evidence that the directory is being treated as a library; those are two
  different mechanisms, and a manifest can sit wrong and harmless for months
  until the first `#include` that crosses into it. This is the mirror image of
  the `common/color` lesson (there, `-I` made headers resolve while nothing
  compiled the `.cpp`; here, the `-I` path hid a manifest that compiles too
  much). (2) The failure lands at **link**, in the last job step, minutes in,
  and names files the change never touched — budget for that when a build dies
  somewhere that looks unrelated to the diff.
  **Still open, deliberately not fixed in that change:** `firmware/common/power`
  has **no manifest at all**, so PlatformIO's default sweep compiles
  `test_power_logic.cpp` into every display image — a host test's `main()` in
  shipped firmware. It links today only because it happens to be the *sole*
  `main()`. Giving that directory a manifest is the obvious fix and wants its
  own change and its own build: `common/color` failed to link twice after
  exactly that kind of manifest edit (see CLAUDE.md), so it is not a one-liner
  to ride along with unrelated work.

### 2026-08-02 — Cutting the firmware train invalidated every committed emulator artifact, and one of them failed as a UI timeout

- **Symptom:** bumping the release train from 2.4.2 to 2.4.3 — a version-only
  change, no behavior touched — turned two green CI jobs red. One said what it
  meant (`artifact fw (2.4.2) matches registry train (2.4.3)`). The other did
  not: `VISION_PROBE_FAIL: waiting for locator('#play')`, a Playwright timeout
  that reads like a flaky browser test or a broken page.
- **Cause:** `canary-local/emulator/dist/*` are generated **and committed**, and
  each carries a `.meta.json` stamped with the firmware version it was built
  from. Two separate gates pin that stamp to `registry.json`'s `fw_train`, so
  moving the train without rebuilding `dist/` is drift by construction. The
  vision page asserts the same freshness *at runtime* (`vision-core.js`
  `assertGeneratedData`), so it threw during page init and `#play` was never
  rendered — the assertion was doing its job, but the only thing the CI log
  showed was the selector that never appeared.
- **Fix:** rebuild `dist/` at the new train before expecting green. That needs
  the pinned emsdk 6.0.3, which network-restricted environments cannot install,
  so the button is **Actions → "Rebuild emulator dist (pinned emsdk)"**,
  dispatched on the branch; it rebuilds all six flavors and pushes the result.
  **Two things to carry forward:** (1) a version bump is not a "safe" change
  here — the committed-artifact set is part of the version, so plan the rebuild
  into the same piece of work rather than discovering it from CI; and (2) that
  workflow pushes with the default `GITHUB_TOKEN`, which by GitHub's recursion
  guard **does not retrigger checks** — the refreshed head lands with zero
  checks and needs one ordinary push (or a re-run) before it can go green, which
  looks like a stuck PR if you do not expect it.
  **Generalize:** when a generated-and-committed artifact embeds a version, the
  gate that catches drift should fail with the two versions in the message. The
  node test did; the browser probe inherited its assertion but surfaced only a
  timeout. A freshness check that can fire inside a page should be reported by
  that page's harness as the assertion it is, not as an absent element.


### 2026-07-31 — A self-updater that replaces its own bundle in place, with nothing on disk to say it was interrupted

- **Symptom:** the desktop Flasher was force quit, and from then on it never
  opened again — the Dock icon bounced, no window ever appeared, and the only
  way out was another force quit. Every launch behaved identically, so it
  looked permanent, and the app said nothing because the thing that failed was
  the launch itself.
- **Cause:** `tauri-plugin-updater`'s `install` **moves the running `.app`
  bundle**. On macOS 2.10.1 the ordinary path is two `rename`s (current app out
  to a temp backup, new app in), so a kill between them leaves *no app at that
  path*; the privileged path (`rm -rf && mv` via AppleScript) is not atomic and
  can leave a partial bundle that macOS refuses to finish launching. Either
  way the repair would have to run from the copy that moved, so it can't.
  Two smaller versions of the same shape were live alongside it: sidecars
  (`espflash`, `rpiboot`) survive SIGKILL to the parent and keep holding the
  board — `rpiboot` waits for a Pi *forever* — and a force quit mid-write can
  leave the webview's `localStorage` SQLite store in a state whose recovery
  wedges before first paint. Nothing anywhere recorded that a launch had been
  attempted, so no launch could learn from the last one.
- **Fix:** `desktop/src-tauri/src/launch_guard.rs` writes a breadcrumb as each
  launch advances and reads the previous one **before `tauri::Builder`** — the
  only moment when no webview is holding the store open. An install window is
  marked on disk before the first byte is written, so an interrupted update is
  *recognized* on the next launch and the user is told to reinstall (the only
  cure) instead of guessing; sidecar PIDs are recorded while they run and
  reaped on the next launch; a launch that never reported a usable window gets
  its webview store cleared once — once, not in a loop.
  **Generalize to every app target:** (1) if a target self-updates, something
  durable must mark the window in which the bundle *moves* — and only that
  window, not the download that precedes it, or a slow connection reads as a
  broken install. Pair the marker with the running version: a marker naming the
  version you are already running means the update landed, and warning there
  tells the user to reinstall the copy they are using; (2) any app that spawns
  sidecars must record their PIDs, because a force quit is not a clean exit and
  nothing else will reap them; (3) a launch that can fail before its window
  exists needs an on-disk record — an app that can only report failures through
  its own UI cannot report the failure that matters most.
  **Still owed:** `desktop-lab/` self-updates the same way (`self_update.rs`)
  and has no install-window marker yet.

### 2026-07-27 (b) — An "anti-rot" `release: published` trigger that can never fire for the releases CI publishes

- **Symptom:** every Vision module flash failed with *"no published release
  yet (manifest returned HTTP 404)"* — `manifest-vision-model.json` was
  absent from `fw-v2.3.0` even though `vision-model-release.yml` exists
  precisely to attach it "automatically on every published release."
- **Cause:** GitHub suppresses workflow events for anything created with a
  workflow's own `GITHUB_TOKEN` (the recursion guard). Every firmware
  release is published by `firmware-release.yml` with that token, so the
  `release: [published]` trigger never fires for them — it had only ever
  fired for the early human-published releases, which is exactly what made
  it look alive.
- **Fix:** `firmware-release.yml` now chain-dispatches
  `vision-model-release.yml` explicitly after publishing (`actions: write` +
  `gh workflow run`); the event trigger stays for human publishes, and the
  per-tag concurrency group de-dupes if both fire. **Generalize:** in this
  repo, never rely on a `release:`/`push:` event fired by a release another
  workflow publishes — if workflow B must follow workflow A's publish, A
  dispatches B by name.

### 2026-07-27 — A "successful" release quietly dropped the products that had just compiled, and the app that could tell you about updates was polling a URL that can never answer

Two independent failures, one release day, both invisible-by-design.

- **Symptom (1):** `fw-v2.3.0` published green, but carried none of the
  ESP32-S3 display images — the Dash 7 and Nightstand S3 had **compiled
  successfully** minutes earlier in the same job. The Flasher showed every
  display as "no published release yet" and nobody could say why, because the
  run concluded `success`.
- **Cause (1):** PlatformIO silently **cleans the whole `.pio/build`
  workspace when the project checksum changes** — and running the
  nightstand-c6 env with its (necessary) isolated `PLATFORMIO_CORE_DIR`
  changes exactly that. The c6 build erased its siblings' outputs; the
  display packaging loop is non-blocking on purpose, so "produced no binary"
  was a warning scrolled past in a 20-minute log.
- **Fix (1):** in `firmware-release.yml` and `flasher-release.yml`, stage
  each display env's `.pio/build/<env>` the moment it builds and restore the
  set after the c6 run. **Generalize:** any time two builds in one job vary
  `PLATFORMIO_CORE_DIR` / project options, treat earlier build outputs as
  already lost — copy them out first. And when a loop is deliberately
  non-blocking, its per-item failure messages are the *only* record; make
  them name the artifact and the consequence.
- **Symptom (2):** every installed Flasher's self-update check failed with
  *"Could not fetch a valid release JSON from the remote"*, forever, while
  the app reported itself up to date.
- **Cause (2):** the Tauri updater endpoint was
  `releases/latest/download/latest.json` — but this repo **deliberately pins
  `releases/latest` to the firmware releases** (it is the fleet's OTA URL;
  `keep-firmware-latest` moves it back within minutes of any app publish).
  A firmware release carries no `latest.json`, so the updater's one URL
  could never resolve. Two correct invariants, never introduced to each
  other.
- **Fix (2):** the updater now polls the rolling **`flasher-latest`
  prerelease** (a prerelease can never become `releases/latest`, so the two
  pointers cannot collide), which `desktop-flasher-release.yml`'s finalize
  job re-points — after the consistency guard — at every publish.
  **Generalize:** in this repo, no app updater may ever reference
  `releases/latest`; give each self-updating app its own rolling
  `<app>-latest` prerelease pointer. If the Lab (or a future target) gains
  an updater, copy this shape.

### 2026-07-25 — The whole pipeline was blocked on one missing key, and every button's answer to that was silence

- **Symptom:** a maintainer opened the Flasher and every product read **"no
  published release yet"**. Nothing was broken: the catalog pins
  `fw-v<train>`, no `fw-v2.3.0` release existed, so the fetch 404'd. Underneath
  that, `firmware-release.yml` had failed once, 20 seconds in, with
  `OTA_SIGNING_KEY_PEM secret is not set` — and nothing anywhere connected those
  three facts. The one-click button would have cheerfully dispatched the same
  doomed run again; "Update everything" would have reported *releasing firmware*
  while nothing shipped. The app's own footer said `v0.1.0` for a build released
  as `0.2.2`, so even reporting the problem named a version that never existed.
- **Cause:** every individual piece was correct and none of them talked. The key
  guard fails in the *right* place but only after you press a button in a
  different workflow; the flasher's "no release yet" copy can't tell "never
  shipped" from "pinned to a tag nobody cut"; the version drift was invisible
  because the guard checked two of three files and skipped the one users read;
  and the ceremony script's own instructions omitted `flash.json`, so following
  them exactly turned `canary-local` red on the next push.
- **Fix:** make the preconditions part of the plan, and make every dead end name
  itself.
  - `firmware/scripts/ota_key_state.py` answers "is the signing key ready?" from
    the committed public header alone — no secret needed, so any button, and any
    human, can ask.
  - `release-targets.yml` gained `gate_var: OTA_SIGNING_KEY_READY` +
    `gate_reason`, so the master button reports firmware as **gated with the
    ceremony inline** and still ships everything else. `gate_reason` exists
    because the default gate text describes a repo *variable*, which would have
    sent someone hunting a flag that was never the problem. Four new unit tests.
  - `release-one-click.yml` **refuses** a firmware dispatch without the key
    (it means "do exactly this", so skipping would be wrong), and warns when a
    publish would overwrite an already-released app version. (Retired
    2026-09-08; the gate row and the forced-target overwrite note in the
    master button's plan carry both jobs now.)
  - `desktop/scripts/check_app_versions.py` holds all three version files
    together, for both apps, on every PR.
  - Both flashers now name the pinned tag instead of shrugging.
  - `setup_release_key.sh` prints the *complete* commit list (including the
    regenerated `flash.json`), tells you to clear the clipboard after pasting a
    master key, and explains the PEP 668 venv escape when `pip install
    cryptography` is refused by a Homebrew Python — which is what actually
    happened.
  - `docs/RELEASE_BUTTONS.md`: one page saying which button, when, and when not.
- **Applies to:** every button that fans out to another workflow. A launcher that
  can't state why a target won't work is a launcher that turns a five-minute
  ceremony into an afternoon of archaeology. Check the preconditions you *can*
  check, before dispatching, and put the remediation in the message — not in a
  doc the reader doesn't know exists yet.

### 2026-07-24 — A required store asset was missing, and the obvious gate for it would have failed for the wrong reason

- **Symptom:** `tvos/WitnessWall/project.yml` set
  `ASSETCATALOG_COMPILER_APPICON_NAME` to an asset catalog that did not exist.
  The simulator build passed (icons aren't required there), so CI was green —
  but `altool --validate-app` rejects a tvOS archive with no app icon or
  top-shelf image, so the release path could never have shipped. Caught in
  review, not by any check.
- **Cause:** tvOS icons are not one PNG. The App Icon is a **layered image
  stack** (Back/Middle/Front, parallaxed by the focus engine) in two sizes,
  plus two top-shelf images at @1x and @2x — ~10 images and a tree of
  `Contents.json`. Nothing verified they existed, and the only build that would
  have noticed was the one gated behind an Apple account nobody had yet.
- **Fix:** generate them (`tvos/scripts/make_app_icon.py`) and commit them —
  the same generated-and-committed contract the website uses for its glTF
  models. `release-tvos.sh` fails early and by name if the catalog is missing,
  and `tvos/scripts/check_app_icon.py` runs in PR CI.
- **The part worth generalizing:** that CI check is **structural, not a
  byte-diff against a regenerated copy**. The icon composites a PNG through
  Pillow, whose resampling output can differ between versions — so a byte-diff
  would go red because a runner image bumped a dependency, with nothing wrong
  in the change under test. A gate that fails for reasons unrelated to the diff
  trains people to ignore it, which is worse than not having it. Assert the
  property that actually matters (every required image exists, at the exact
  size the store demands) and leave incidental bytes alone. Byte-exactness is
  the right check only where the generator is genuinely deterministic and
  dependency-free — which is why the website's `.glb` models *do* get one.
- **Applies to:** every store asset on every platform (Apple icons, Samsung
  `.wgt` icons, Play Store feature graphics). If a store requires an asset,
  something in CI must assert it exists at the required size — the build
  succeeding is not evidence, because the build that checks it is usually the
  one you can't run yet.

### 2026-07-24 — The tvOS pipeline was fully wired to an app that did not exist; every gate it had was green

- **Symptom:** `tvos-release.yml` existed, passed `ci_policy_check.py`, and was
  documented end to end in `docs/tvos/AUTOPIPELINE.md` — yet it could not have
  produced a build. `tvos/WitnessWall/` (the Xcode project) and
  `tvos/witness-core/` (the Rust core) were never written; both scripts were
  honest stubs whose entire body was "this doesn't exist yet, exit 1". Nothing
  in CI was red, because the workflow's `ENABLE_TVOS_BUILD` gate made every run
  a green no-op. The failure was scheduled for the first day someone set the
  variable — i.e. the day of the first real release.
- **Cause:** the gate was on the **whole workflow** instead of on the **upload**.
  Everything that needs no Apple account — compiling the Rust core, compiling
  the SwiftUI app, running unit tests on the simulator — was gated behind a
  paid developer account along with the parts that genuinely need one. A gate
  that skips the build is indistinguishable from a build that passes, and
  "wired and policy-clean" got mistaken for "works".
- **Fix:** built the app and core for real (`tvos/witness-core` — the chain math,
  pinned to the kernel's OWN `domain_separation_vectors.json` so the TV can
  never verify a different chain than the source of truth — and
  `tvos/WitnessWall`, a SwiftUI app generated by XcodeGen like `ios/`), then
  split the pipeline in two: **`tvos.yml` (dev)** builds and unit-tests on the
  tvOS simulator with `CODE_SIGNING_ALLOWED=NO` on every PR, ungated;
  **`tvos-release.yml` (prod)** keeps the `ENABLE_TVOS_BUILD` gate but now only
  gates signing and upload, gained a `publish: false` build-only path
  (Principle 3), a version check so a `tvos-v*` tag and `MARKETING_VERSION`
  cannot disagree, `altool --validate-app` before uploading, and a retrying
  upload (the 2026-07-24 5xx lesson below).
- **Applies to:** every gated target, present and future — the iOS build has
  the identical shape (`ENABLE_IOS_BUILD`). If a workflow is skipped by default,
  ask what is verifying the code it would have built. Gate the credential, not
  the compiler. And when a doc describes a pipeline in the present tense, check
  that the files it names exist.
### 2026-07-24 — Publishing an app without bumping its version rewrote a shipped release instead of cutting a new one → three merged features never reached an installer

- **Symptom:** `flasher-v0.2.1` was published, complete and healthy, yet the
  embedded Witness Wall (#1211), post-flash LAN discovery (#1216), and the
  release hardening (#1219) were all on `main` and in none of its bytes.
  Re-running "Desktop Flasher — build & release" with `dry_run: false` would
  not have helped: it derives the tag from `tauri.conf.json`, so it re-uploads
  over `flasher-v0.2.1` — same release, new assets, no new download for anyone
  who already has it, and an existing installed base that sees no update.
- **Cause:** the version bump and the publish are separate acts, and only the
  bump decides whether a publish is a *release*. `desktop/package.json` had
  also drifted to `0.1.3` against `tauri.conf.json`'s `0.2.1`, so the source
  tree stated the app's version two different ways and neither was obviously
  authoritative.
- **Fix:** bumped to `0.2.2` and published that (its release carries all three).
  Added a drift guard to the workflow's plan step: `tauri.conf.json` and
  `package.json` must agree or the build fails with both values named, before
  anything is built. Principle 8 above states the rule.
- **Applies to:** the Lab and every future app target with a version-derived
  tag. Before pressing publish, ask what tag the workflow will compute and
  whether that release already exists — if it does, you are editing history,
  not shipping.

### 2026-07-24 — Desktop app releases were quietly taking `releases/latest`, the URL the whole fleet polls for OTA

- **Symptom:** none visible, which is the point. After publishing
  `flasher-v0.2.2`, `GET /repos/kmay89/securaCV/releases/latest` returned the
  **Flasher app release** — so every device's compiled-in manifest URL
  (`releases/latest/download/manifest-<product>.json`) resolved to a release
  containing installers and no manifests. Devices 404 on their next check and
  stop seeing updates. No workflow fails, no log says anything, and the only
  way to notice is to ask that endpoint by hand.
- **Cause:** firmware and apps share one release namespace, and GitHub's
  "latest" is the newest published non-prerelease of any kind — so the most
  recent *app* release always wins it. `gen_flash.py` already knew this and
  dodged it for the browser flasher by pinning its catalog to an exact
  `fw-v<train>` tag (see `release_download_base()`), but **devices can't
  dodge it**: their URL is compiled in, and changing it means shipping
  firmware, which needs the very channel that is broken. Latent so far only
  because the zero OTA key hard-disables installs — the day the key ceremony
  lands, the next app release would break the fleet.
- **Fix:** `.github/actions/keep-firmware-latest` (one implementation, two
  callers) asserts `releases/latest` is a `fw-v*` release and re-points it at
  the newest published firmware release when an app has taken it. The app
  release workflows call it directly, because releases created with
  `GITHUB_TOKEN` do **not** fire `release:` events (GitHub's recursion guard),
  so a workflow-only trigger would miss exactly the case that breaks the fleet.
  `release-latest-guard.yml` covers everything a human does — publishing a
  draft, creating a release in the UI. It re-points the firmware release
  explicitly rather than setting the app release to `make_latest:false`, since
  that only makes GitHub recompute by date and can land on another app release.
  With no firmware release published yet it warns instead of failing.
- **Applies to:** every repo that ships device firmware and host apps from one
  releases page — today the Flasher and the Lab, tomorrow the iPhone / iPad /
  tvOS / Mac targets if they ever publish here. Treat `releases/latest` as
  owned by whatever the *fielded hardware* reads, and enforce it from outside
  the workflow that publishes, because the publisher can't see the collision.

### 2026-07-24 — Firmware polled display OTA manifests that no release has ever signed → flashable boards that can never update, silently

- **Symptom:** the three Canary Display flavors were fully wired for USB
  flashing — `flash.json`, `build_flash_manifest.py`, factory images in both
  release workflows — and each flavor's `config.h` pointed
  `SECURACV_OTA_MANIFEST_URL` at `manifest-canary-display-<flavor>.json`. No
  workflow anywhere wrote such a file. `manifest-index.json` listed 7 products;
  the displays were not among them. A display board therefore fetches a 404 on
  every OTA check, forever, and reports nothing wrong.
- **Cause:** the display build steps were added to `firmware-release.yml` for
  the *browser flasher* (they feed `build_flash_manifest.py`'s factory images),
  and that felt like "displays are in the release". The signing half was never
  written. Nothing connected the URL the firmware *polls* to the manifests the
  release *publishes*, so the two could disagree indefinitely — and the only
  observable difference is a device that never updates.
- **Fix:** `firmware-release.yml` now signs, verifies, and indexes
  `manifest-canary-display-{watch,dash,dash-modes}.json` from the flavors CI
  builds. Best-effort like the display builds themselves: a flavor that didn't
  compile, or whose binary doesn't carry this release's version, is left out
  with a `::warning::` rather than sinking the signed release or publishing a
  manifest that would make devices install, boot reporting the old version,
  witness a rollback, and be re-offered the same update forever. The durable
  half is `firmware/scripts/check_ota_channels.py` (in "Regression Guards"):
  it parses every `SECURACV_OTA_MANIFEST_URL` in the tree and every manifest
  the release's variant index publishes, and fails when a polled manifest is
  neither published nor declared unpublished-with-a-reason. Verified it fails
  by removing flavors from the release loop and watching it go red.
- **Applies to:** every product that gains an OTA URL — the display flavors
  with no profile yet (`watch-modes`, `nightstand`, bare `canary-display`) are
  now *declared* rather than forgotten. Generally: a compiled-in URL is a
  contract with the release, and a contract nobody checks is a wish. Check it
  statically, on the PR that adds the flavor, not on a release nobody inspects.

### 2026-07-24 — The flasher catalog was pinned to a firmware release that had never been cut → every product read "unavailable", with no way to tell why

- **Symptom:** `flash.html` showed every product as unavailable. The previous
  entry below blamed the release predating the boards; the live cause on
  2026-07-24 was simpler and separate — `flash.json`'s `manifest_url` pointed
  at `fw-v2.3.0`, a tag that did not exist, so the page fetched a 404 and hid
  everything. The banner said "No signed firmware release is published yet",
  which is indistinguishable from a repo that has never cut one.
- **Cause:** `fw_train` was bumped to 2.3.0 (correctly — the headers moved) and
  `gen_flash.py` regenerated the pin to match, but the release itself was
  blocked on the missing OTA signing key. The bump-then-release window is a
  legitimate state; what was missing was any *signal* while it lasted, and any
  way for a user or maintainer to tell "pinned to a release that isn't cut"
  apart from "nothing has ever shipped".
- **Fix:** two halves, neither of which blocks the legitimate window.
  `canary-local.yml` warns on every run (title + run summary) while the pinned
  `manifest_url` doesn't resolve, naming the tag and the HTTP code — advisory
  because the site is much more than the flasher, but impossible to miss. And
  the page itself now names the pin: `releaseTagFromManifestUrl()` (pure,
  host-tested) turns the dead end into "this page is pinned to firmware release
  fw-v2.3.0 — no release manifest (HTTP 404)".
- **Applies to:** any client pinned to an exact release asset. Pinning is right
  (see the `releases/latest` entry above — `/latest/` is unsafe in a shared
  namespace), but a pin is a claim about something outside the repo, so
  something must notice when the claim stops being true, and the failure must
  name the claim rather than shrug.

### 2026-07-24 — New boards wired into the flasher but never cut into a release → invisible in the flasher; firmware releases were tag-only and not one-click

- **Symptom:** the three Canary Display flavors (watch / dash / dash-modes)
  were fully wired — in `flash.json`, in `firmware-release.yml`,
  `flasher-release.yml`, and `build_flash_manifest.py`, with green gates — yet
  never appeared in the in-browser flasher. Every product showed as
  "unavailable".
- **Cause:** two compounding gaps. (1) The only published release
  (`fw-v2.2.0`) predated the display boards, and `manifest-flash.json` is
  built from the catalog *as of the tagged commit* — so the live release
  simply didn't contain them. (2) Cutting a new firmware release was a
  local-only `git tag && git push` ceremony: the one-click launcher
  (`release-one-click.yml`, since retired — 2026-09-08 below) shipped the
  apps + web but **not** the firmware,
  so there was no low-friction way to publish the release that would surface
  the boards. Correct wiring + no release = invisible.
- **Fix:** made `firmware-release.yml` dispatchable (Actions → "Firmware
  Release", `channel` release/dev + `version`, deriving and creating the tag
  so tag and source can't disagree; existing tag-push path unchanged), folded
  the firmware release into `release-one-click.yml` as a first-class opt-in
  target, and made `flasher-release.yml` default a blank tag to
  `releases/latest`. Documented the one-click ceremony in
  `docs/RELEASE_PROCESS.md` and added Principle 6 above.
- **Applies to:** every future board/flavor. Wiring a product into the
  catalog and workflows is necessary but not sufficient — it is invisible in
  the flasher until the next release is cut. Cut one (one-click) as the final
  step of adding a board.

### 2026-07-24 — Bundled resource copied from an external checkout was a symlink → dangling link → build aborted

- **Symptom:** every "Desktop Flasher — build & release" run failed (macOS
  **and** Linux) at the Tauri build step — even though the "Bundle rpiboot
  sidecar + gadget" step reported success:

  ```
  resource path `resources/mass-storage-gadget64/bootfiles.bin` doesn't exist
  Command "npm run tauri build" failed with exit code 1
  ```
- **Cause:** upstream `raspberrypi/usbboot` ships
  `mass-storage-gadget64/bootfiles.bin` as a **symlink** to
  `../firmware/bootfiles.bin`. The job copied the gadget payload with
  `cp -R`, which preserves the symlink but not its target (it lives *outside*
  the copied subtree) → a dangling link that Tauri's resource bundler
  rejects. `USBBOOT_REF` being empty (tracks upstream's default branch) meant
  an upstream change broke us with no change on our side.
- **Fix:** copy with `cp -RL` in both the macOS and Linux gadget steps so the
  symlink is dereferenced into the real ~1.5 MB `bootfiles.bin` inside the
  bundled resource directory. (PR #1188.)
- **Applies to:** any target that bundles a vendored payload copied from a
  cloned upstream. Today only the Flasher does; if the Lab / iOS / iPad /
  tvOS / Mac builds ever vendor an external payload into their app bundle,
  dereference on copy (Principle 1) and verify it exists (Principle 4).

### 2026-07-24 — Hub catalog shipped unpinned → flasher downloads the OS image, then dead-ends at 100% with nothing to verify against

- **Symptom:** on real hardware, the Raspberry Pi hub flow downloaded the HAOS
  image to 100%, then errored ("didn't download properly") and never reached
  the write step. Reproduced on every attempt, Pi 5.
- **Cause:** the hub-image catalog (`hub_image.json`) was **unpinned**
  (`pinned:false`, empty `sha256`), and the whole verification design assumed
  Home Assistant publishes a `<image>.sha256` sibling to fall back on. It does
  **not** — that URL 404s, and there's no combined `SHA256SUMS` either. So
  after a clean download the writer had neither a repo pin nor a published
  checksum, hit `VerifyError::NoChecksumAvailable`, and refused to write (it
  will not flash an unverifiable OS image). The pin ceremony *also* depended on
  that dead `.sha256` channel as one of its two required sources, so it
  silently pinned nothing — the catalog stayed unpinned and no CI check
  noticed, because CI never downloads the real image.
- **Fix:** re-point the pin ceremony's authoritative channel at the **actual
  downloaded bytes** (stream + hash), cross-checked against GitHub's asset
  digest when present (best-effort, alarms on disagreement) — HA's own bytes
  are the only checksum that exists. Committed real pins for HAOS 18.1
  (`hub_image_pins.json`) and regenerated the catalog (`pinned:true`). Added a
  release guard in `desktop-flasher-release.yml` that fails the build if the
  shipped catalog isn't pinned, so a broken flasher can never reach a user
  (Principle 4 — prove it before you publish).
- **Applies to:** any app that bundles a catalog whose entries are verified at
  runtime. The runtime refuses to act on an unverifiable entry (correct), so
  the *build* must prove the catalog carries what the runtime needs. Never
  assume an upstream publishes a checksum you can fetch — if trust hinges on a
  hash, mint it from the bytes yourself and pin it in-repo.

### 2026-07-24 — A transient GitHub upload 5xx left the release with a stale updater manifest (self-update broken; installs fine)

- **Symptom:** a `flasher-v0.2.1` publish went red on the Linux job at the
  *last* asset upload (`...AppImage.sig`) with `##[error]No server is currently
  available to service your request.` The `.dmg`/`.AppImage`/`.deb` were all
  uploaded and installable, but `latest.json` pointed at **deleted asset ids**
  and carried a **stale signature** — so the in-app updater would fail while
  fresh installs worked.
- **Cause:** two compounding fragilities. (1) tauri-action has no upload retry,
  so one transient 5xx fails the whole publish. (2) It writes each platform's
  `url` as an **asset-id** link (`.../releases/assets/<id>`); those ids change
  on every re-upload, and in a matrix build each job writes `latest.json` and
  relies on merge-with-existing — so a re-run or a half-failed job leaves the
  manifest pointing at ids that no longer exist, with a signature from a
  different build. Nothing failed loudly; the release just quietly couldn't
  self-update.
- **Fix:** three layers, all on the publish path only. (a) A per-job
  **"Reconcile release assets"** step re-uploads any missing installer/`.sig`
  with backoff, so a transient 5xx self-heals within the run. (b) A single
  **`finalize` job** (runs once, after both builds) rewrites `latest.json` via
  `desktop/scripts/harden_updater_manifest.py` to use **stable name-based
  download URLs** (immune to asset-id churn) with **signatures read from the
  `.sig` assets the release actually carries** (can't drift from the bytes).
  (c) A **consistency guard** in that job fails the release loudly unless every
  updater URL resolves — an inconsistent manifest can never ship silently.
- **Applies to:** any app target that publishes a Tauri/self-update manifest
  from a **matrix** build (Flasher today; the Lab / iOS / iPad / tvOS / Mac if
  they gain in-app updates). Treat the updater manifest as a single-writer,
  post-build artifact with stable URLs and asset-sourced signatures — never as
  something each matrix job races to write with churning asset-id links. And
  give every release upload a retry (Principle 3 — prove the bundle, and here,
  prove the *manifest*, before it counts as published).

### 2026-07-25 — The Flasher shipped unsigned while the Lab had the signing scaffold; and a loadable dylib in Resources/ is a notarization trap

- **Symptom:** the macOS Flasher had no Apple code-signing or notarization at
  all — `desktop-flasher-release.yml` passed only the Tauri *updater* keys
  (`TAURI_SIGNING_*`) to tauri-action, no `APPLE_*` — so every build shipped
  unsigned and users had to `xattr -dr com.apple.quarantine` on first launch.
  The Lab (`desktop-release.yml`) already had the opt-in `ENABLE_MACOS_SIGNING`
  scaffold; the Flasher — the app people actually run to flash hardware — never
  got it.
- **Cause:** the signing scaffold was added to one target and not generalized to
  the other (the exact anti-pattern this file exists to stop). Separately, the
  Flasher bundles a loadable `libusb-1.0.0.dylib` (the rpiboot sidecar needs it),
  declared under `bundle.resources` → copied into `Contents/Resources/`. Tauri
  signs the app, the `externalBin` sidecars, and frameworks — but **not** an
  arbitrary dylib in Resources. Notarization rejects any unsigned nested Mach-O,
  so the moment signing was switched on the Flasher would have failed
  notarization on libusb, with a confusing per-binary error.
- **Fix:** gave the Flasher the same opt-in signed/unsigned split as the Lab
  (`ENABLE_MACOS_SIGNING` var + the six `APPLE_*` secrets, honoring the
  "define no `APPLE_*` keys when off" gotcha), and moved libusb from
  `bundle.resources` to **`bundle.macOS.frameworks`** so Tauri copies it to
  `Contents/Frameworks/` **and code-signs it** with the app's Developer ID under
  the hardened runtime; the rpiboot `install_name_tool` re-point now targets
  `@executable_path/../Frameworks/libusb-1.0.0.dylib`. Runbook: `desktop/SIGNING.md`.
  The switch stays OFF until a `dry_run:true` build proves notarization passes
  (Principle 3 / 9 — the credential gates the *upload*, not the *build*, and a
  dry-run still signs + notarizes locally in CI).
- **Applies to:** every app target that bundles a third-party dylib or helper
  (the Lab if it ever gains one; iPhone / iPad / tvOS / Mac). A loadable Mach-O
  must live somewhere the bundler signs it — `Frameworks/` (or an `externalBin`
  sidecar), never `Resources/` — or notarization fails on it. And when you add a
  signing/release capability to one target, generalize it to the siblings the
  same day: a scaffold on one app and not the app users actually run is a gap
  waiting for the worst day to surface.

### 2026-07-25 — The desktop Flasher's help copy promised "Install a local file under Advanced" — a feature only the browser flasher had

- **Symptom:** three separate desktop error paths (no published release, dev
  interest, air-gapped setup) told the user to "install a local file under
  Advanced". The desktop app had no Advanced local-file UI and no Tauri
  command behind it — the copy had been ported from the browser flasher
  (which really has the feature) without the feature itself. A user following
  the app's own advice hit a dead end the app could not see.
- **Cause:** Principle 14's failure mode in mirror image. The two flashers
  share a catalog but no frontend; a diagnostic *message* was kept in parity
  while the *capability* it references was not. Copy parity without feature
  parity is worse than divergence — it turns honest advice on one frontend
  into a false promise on the other.
- **Fix:** the desktop app grew the real thing, mirroring the browser
  flasher's semantics exactly: local-file install (fingerprint-only —
  SHA-256 on the receipt, `release_verification: "local-file (fingerprint
  only)"`, the same "we can't vouch for a personal file's origin" honesty)
  and the dev channel (one fixed `fw-dev-latest` constant — never a general
  manifest override — pinned identical across flash-core.js, lib.rs, and
  app.js by a new `desktop_parity` drift test, with the same chip guard,
  SHA-256, and fail-closed signature policy as stable).
- **Applies to:** both flashers, forever. When one frontend's copy names a
  capability, the drift gate question is "does the other frontend have the
  capability?", not just "does it have the string?". Cross-frontend constants
  (manifest URLs, channel names) belong in `desktop_parity.test.js` so the
  next divergence fails a test instead of a user.

### 2026-07-25 — The C6 nightstand's first real link came out 21% bigger than the OTA slot it ships into

- **Symptom:** `canary-display-nightstand-c6`'s first full build against the
  real toolchain linked clean and then died in `checkprogsize`: 2,382,638
  bytes into a 0x1E0000 (1,966,080-byte) A/B slot. Every earlier signal was
  green — the env was registered, the OTA channel published, the flasher
  catalog carried the product — because nothing before the link ever does the
  slot arithmetic.
- **Cause:** the env was assembled from siblings that never share its budget.
  The graphics stack (LVGL + eight Montserrat faces + Arduino_GFX) was sized
  on 16 MB boards with 0x330000+ slots; the BLE features were costed on
  canary-sense, which carries no display. On the one board with BOTH a
  display and a 4 MB flash, the two budgets met for the first time at link
  time — the last possible moment.
- **Fix:** measure, then cut what the board never uses — never squeeze what
  it does. `esp-idf-size --archives` on the .map named the spend:
  `libble_app` + the NimBLE host (~300 KB) and the 36/48 room-scale fonts
  (~170 KB). The C6 env compiles both out, each cut documented in the env
  with its size tag (`CD_LEAN_BUILD` in lv_conf.h + a lean type ladder in
  character.cpp; `FEATURE_CHIRP_SCAN=0` / `FEATURE_FLEET_LINK=0` made
  `#ifndef`-overridable in the nightstand config). Landed at 1,955,024 of
  1,966,080 bytes — an ~11 KB margin, kept deliberately with the next two
  cuts already scoped in the env comment. Bonus find: `fleet_link.cpp`'s
  disabled-path stubs never compiled before (missing `<stdint.h>`) — a
  feature flag nobody has ever turned off is a build nobody has ever tested.
- **Applies to:** every env that pairs a rich UI stack with a 4 MB part
  (`min_spiffs`-class slots), and every future flavors.json entry: do the
  slot arithmetic at env-authoring time, not at first link. A flavor's
  size_guard watches ONE binary — a new env on a smaller part must either
  fit inside the guarded budget or document its own (checkprogsize is the
  final backstop, but it speaks at the last moment, in bytes, without
  naming the cuts). And when a feature flag exists, CI must compile at
  least one env with it OFF, or the disabled path is fiction.

### 2026-07-25 — The dev channel had no button and no publisher: unreachable in the Lab, and unfillable without the OTA key

- **Symptom:** every product in the Lab's flasher read *"no published release
  yet"* — displays included, on hardware sitting wired up on the bench. Three
  facts stacked into one dead end. (1) The catalog pins `manifest_url` to an
  exact tag, `fw-v2.3.0`, which was never cut; the newest firmware release was
  `fw-v2.2.0`, published before the display sketch existed, so even reaching it
  would have offered zero display products. (2) `firmware-release.yml` — the
  only thing that publishes `manifest-flash.json` on its own — hard-stops in 20
  seconds without `OTA_SIGNING_KEY_PEM`. (3) `flasher-release.yml`, the
  documented no-key escape hatch, checks the tag *out*, so it could not help a
  tag that had never been created. The one remaining route, the dev channel,
  was reachable only as `?channel=dev` — and the Lab desktop app renders that
  page in a webview with **no address bar**. Every exit was closed, and each
  one closed for a different, individually reasonable reason.
- **Cause:** the dev channel was built as a *destination* with neither a road
  in nor a road out. Its constant was drift-gated across all three frontends
  (`desktop_parity.test.js`), its banner copy was written, its device-side NVS
  override was documented — but nothing could publish to `fw-dev-latest`
  without the signing key, and one of the two flashers had no control to select
  it. Both gaps were invisible to CI because both were about *absent*
  capability, and the drift gates all compared strings that were present and
  identical.
- **Fix:** a road at each end. `flasher-release.yml` gained `channel: dev` —
  builds the dispatch ref's HEAD onto the rolling `fw-dev-latest` prerelease,
  no tag, no version bump, no signing key, `prerelease: true` so
  `releases/latest` can never drift off the firmware. The browser flasher gained
  the **Advanced → dev channel** toggle the desktop Flasher already had, with
  `?channel=dev` demoted to seeding it. The banner stopped claiming dev images
  are "signed with the same key" when no key exists — it now reports
  checksum-only verification, matching what `imageVerificationPolicy()`
  actually returns. And `channel: release` now names a missing tag in its own
  error instead of dying inside `actions/checkout`.
- **Applies to:** every escape hatch, forever. A fallback path is only real if
  something can *fill* it and someone can *reach* it — assert both, not the
  constant between them. `desktop_parity.test.js` now checks that each frontend
  has a user-reachable dev-channel control (not just the URL), and that the
  workflow publishes to the same tag the frontends read; a publisher and a
  consumer naming the same release in two files is two chances to be wrong.
  When a product is "unavailable" everywhere at once, suspect the pinned tag
  before the wiring — `canary-local.yml` already warns on every run while the
  pin is unresolvable, and that warning was right for weeks.

### 2026-07-25 — The Lab app shipped a workshop with no renders: the web root had no parent to reach into

- **Symptom:** in the native **SecuraCV Lab** on macOS, the Workshop's "Start
  from a package" card showed the WebKit broken-image glyph instead of the
  package render, and the 3D viewport was empty for every part except the
  handful of watch-station / dash / combo meshes. The same page in a browser —
  same commit, same files — was perfect, so it read like a rendering or CSP
  problem in the webview. It was neither: the pieces that worked were exactly
  the ones whose files live *inside* `canary-local/`, and the pieces that
  failed were exactly the ones under `docs/hardware/enclosure/`.
- **Cause:** `frontendDist` was `../../canary-local`, so Tauri embedded that
  directory and served it as the **entire origin**. The shared frontend
  addresses the enclosure library as a sibling — `../docs/hardware/enclosure/…`
  in `workshop.js`, `enclosure-lab.js`, `assembly-lab.js`, `real-shapes.js`,
  `chooser.js` — which is correct from a repo checkout and from the deployed
  site (`pages.yml` assembles `_site/canary-local` *and*
  `_site/docs/hardware/enclosure`), and impossible in a bundle: the webview
  collapses `../` at the root, requests `/docs/hardware/enclosure/…`, and 404s.
  Nothing logged, nothing crashed — a static asset that isn't there just isn't
  there, and only half the page knows.
- **Fix:** stage the app's web root instead of pointing at a source directory.
  `desktop-lab/scripts/stage-frontend.mjs` mirrors the trees named in
  `desktop-lab/frontend-stage.json` (`canary-local` + `docs/hardware/enclosure`
  — deliberately the same list `pages.yml` deploys) into `desktop-lab/dist/`
  with `cp -RL` semantics, verifies its sentinels, and runs from
  `beforeDevCommand`/`beforeBuildCommand`; `frontendDist` is `../dist` and the
  window opens `canary-local/lab.html`. The app's root and the site's root now
  have the same shape, so one set of relative URLs is true on both. The two
  frontend links that pointed at repo docs rather than assets
  (`hub-setup-wizard.js`, `site-map.html`) moved to the `GH +` source-link idiom
  their siblings already use. `canary-local/tests/lab_bundle.test.js` is the
  gate: it resolves every escaping URL in the shipped frontend and fails unless
  the manifest carries it.
- **Applies to:** every app target that wraps a web root — the Lab, its iOS/iPad
  builds (same `tauri.conf.json`, so they inherit the fix), and any future
  webview shell. Two rules generalize. **A bundled web root has no parent:**
  if the frontend is shared with a site, the packaging step must reproduce the
  site's *layout*, not just its files. And **a missing static asset is a silent
  failure** — it produces a broken glyph, not an error, so the guard has to be
  a test over the source, not a hope that someone clicks the right tab before
  publishing.

### 2026-07-26 — A bundled native USB tool needs its Linux access rule shipped

- **Symptom:** the Flasher's "Wait for my Pi" (flash a Pi over USB-C, no card
  reader) did nothing on Linux — the Pi never appeared as a disk, so the app
  looked like it "wasn't receiving the USB connection". Worked on macOS.
- **Cause:** the bundled `rpiboot` sidecar runs as the user and opens the Pi's
  boot-ROM USB device (`0a5c:2712` on a Pi 5) over libusb. Linux denies a
  non-root process access to a USB device without a **udev rule**, and we shipped
  none — so `libusb_open()` failed, rpiboot never served the mass-storage gadget,
  and nothing enumerated. macOS has no udev equivalent (it grants USB access
  freely), which is exactly why the same build worked there — a classic
  works-on-mac-fails-on-linux gap for any bundled USB tool.
- **Fix:** ship the rule. `desktop/src-tauri/packaging/rpiboot.rules` grants
  access to the Pi boot device (Broadcom `0a5c`, product ids 2711/2712/2763/2764;
  `TAG+="uaccess"` + `0666`), and `tauri.conf.json`'s `deb.files` installs it to
  `/usr/lib/udev/rules.d/`. INSTALL.md documents the manual add for AppImage
  users (no package to install it). Belt: `hub_core::hub_usbboot` (host-tested)
  recognizes rpiboot's device-open failures so the app shows the fix in-line
  instead of a silent wait, gated to Linux where it applies.
- **Applies to:** **every bundled native tool that opens a USB device** — today
  `rpiboot`, tomorrow anything similar. Two rules generalize. **macOS "just
  works" for USB is a trap:** it needs no udev, so a Linux access rule is easy to
  forget, and its absence fails *silently* (the device just never opens). If a
  target ships a native USB tool, ship (deb) **and** document (AppImage/manual)
  its Linux access rule — the serial tools already do this via the `dialout`
  group; device-mode USB tools need a udev rule instead. And **a permission
  failure that reads like "nothing happened" needs an in-app hint**, or the user
  has no way to know a one-line fix exists.

### 2026-07-27 — Mixed-platform release job: a warm cache masked a core-dir conflict until GitHub evicted it

- **Symptom:** the first signed firmware release (fw-v2.3.0) failed in
  `canary-sense-default` with `TypeError: expected str, bytes or os.PathLike
  object, not NoneType` at pioarduino's `arduino.py` (`FRAMEWORK_DIR=None`)
  before compiling a single file — twice, deterministically — while
  `canary-sense-wellbeing` (same board, same platform pin) built fine seconds
  later in the same job.
- **Cause:** the release job builds every project sequentially in one shared
  `~/.platformio`. canary/canary-vision (official `espressif32` platform) run
  first and install `framework-arduinoespressif32` 2.0.x; canary-sense rides
  the pioarduino core-3.x fork, whose platform ships a package with the **same
  name** at 3.3.8. pioarduino sees the official copy "installed", skips its
  own, and dies with `FRAMEWORK_DIR=None` — the exact failure
  `firmware.yml`'s `isolated_core_envs` comment documents. It never bit the
  release workflow before because the PlatformIO cache (keyed on an unchanged
  file) stayed warm with both versions resolvable; GitHub evicted the cache
  after 7 days of no saves, and the first cold run exposed it. The
  nightstand-c6 env in the *same job* already had the isolation; sense didn't.
- **Fix:** run canary-sense under its own
  `PLATFORMIO_CORE_DIR="$GITHUB_WORKSPACE/.pio-core-canary-sense"` in both
  `firmware-release.yml` and `flasher-release.yml` (the flasher factory-image
  job has the same sequential shape and was one cache eviction away from the
  same failure).
- **Applies to:** **every job that builds more than one PlatformIO project in
  sequence.** If any project pins the pioarduino fork while another uses the
  official platform, the pioarduino build MUST get an isolated
  `PLATFORMIO_CORE_DIR` — sharing the core dir only appears to work while a
  cache is warm. And more generally: **a step that only ever ran against a
  restored cache has never actually been proven** — the cache is a
  performance layer, not part of the contract, and GitHub deletes it after 7
  idle days. If a build breaks only when the cache misses, the build is
  broken.

### 2026-07-27 (c) — The Linux .deb shipped serial access half-solved: dialout was documented, but ModemManager was left free to knock the board over mid-boot

- **Symptom:** the identical flash flow that turns green on macOS stalled on
  Linux: either every port open failed and the app retried in silence
  ("Waiting for the board's serial port…" forever, or the misleading "put it
  in download mode" advice), or — with permissions fixed — the flash verified
  and the live boot receipt still never arrived, so the result never turned
  green.
- **Cause:** two Linux-only facts about USB serial that macOS never taught us.
  (1) Opening `/dev/ttyACM*` needs `dialout` membership or a udev rule; the
  .deb shipped a udev rule for **rpiboot** (the 2026-07-26 lesson) but nothing
  for the serial devices the app's core flow lives on. (2) ModemManager
  probes any newly enumerated CDC device as a modem — including the board
  re-enumerating right after espflash's post-flash hard reset — holding the
  port for ~30 s and toggling control lines the ESP32-S3's USB-Serial/JTAG
  can take as a reset. The boot the app was watching for got knocked over by
  the OS itself, deterministically, on stock Ubuntu.
- **Fix:** the .deb now installs `61-securacv-canary.rules` (Espressif
  `303a` + CH343 `1a86:55d3`): `TAG+="uaccess"`/`MODE="0666"` for access and
  `ID_MM_DEVICE_IGNORE`/`ID_MM_PORT_IGNORE` so ModemManager never touches a
  Canary; INSTALL.md carries the copy-paste rule for AppImage users. In-app,
  `port_hint.rs` classifies permission/busy open failures so the serial
  monitor, chip detection, and Vision-module flows say the one-line fix
  instead of retrying silently or coaching the BOOT/RESET ritual.
- **Applies to:** **every target that opens a serial device on Linux, and
  every future USB product ID.** A new board VID/PID must be added to
  `61-securacv-canary.rules` when it's added to the catalog. More generally:
  "the port exists" is not "the port is ours" on Linux — permission *and*
  ModemManager both need settling in packaging, and an open failure the app
  can classify must be explained in-app (a rule that lives only in docs is
  invisible at the moment it's needed). The udev-rule lesson from rpiboot
  (2026-07-26) applies to serial CDC devices too, with ModemManager as the
  extra tenant nobody invited.

### 2026-07-28 (a) — The DMG opened on a giant, cropped background: Finder maps background PIXELS to window POINTS

- **Symptom:** the Flasher's installer window showed the branded background
  blown up to double size — title cut off mid-word ("SecuraC…"), the drag
  instruction unreadable, the whole bottom "first launch" panel pushed out of
  the window. The PNG itself looked perfect in every image viewer.
- **Cause:** both DMG background generators rendered on a 2x canvas "for
  retina" and shipped that raw 2x PNG (1320×920 for a 660×460 window). Finder
  maps a background image's **pixels** straight onto window **points** and
  ignores PNG DPI metadata, so the window showed the top-left quarter of the
  image at double size. Retina Macs don't rescue it — the window is 660
  points regardless of the panel behind it.
- **Fix:** keep the 2x canvas as text supersampling only, and **downscale to
  the exact `windowSize` before saving** (`img.resize((WIN_W, WIN_H),
  LANCZOS)`) in both `desktop/src-tauri/dmg/generate_background.py` and
  `desktop-lab/src-tauri/dmg/generate_background.py`; both committed
  `background.png` files regenerated. If true retina sharpness is ever wanted,
  the mechanism is a multi-resolution TIFF built on a real Mac (`tiffutil
  -cathidpicheck`), not a big PNG.
- **Applies to:** **any image Finder itself draws** — DMG backgrounds in every
  app target, and any future volume icon layout. The shipped file's pixel
  size must equal the configured point size; a "2x for quality" canvas is a
  render-time trick that must never reach the artifact.

### 2026-07-28 (b) — Every installed Flasher ≤ 0.3.0 lost self-update forever when the endpoint moved: a compiled-in URL must be SERVED, not just corrected

- **Symptom:** installed Flashers logged "Update check failed: … Could not
  fetch a valid release JSON from the remote" on every check — including
  after #1286 fixed the updater endpoint. New installs were fine; the field
  was not, and 0.3.1+ could never reach them.
- **Cause:** builds ≤ 0.3.0 shipped polling
  `releases/latest/download/latest.json`, and `releases/latest` is
  deliberately owned by the **firmware** releases (Principle 6), which carry
  no `latest.json` — a permanent 404 for every copy already installed. Fixing
  the endpoint in `tauri.conf.json` only helps builds that don't exist on
  users' disks yet: an updater endpoint is **compiled in**, so the only way to
  reach old installs is to serve a valid manifest at the OLD address.
- **Fix:** `.github/actions/keep-firmware-latest` now has a second duty:
  after asserting `releases/latest` is firmware, it mirrors `flasher-latest`'s
  hardened `latest.json` onto that firmware release (digest-compared,
  idempotent). All three release paths converge on it: the guard workflow
  (human releases), `desktop-flasher-release.yml`'s `keep-latest` job (now
  `needs: finalize` so it mirrors the freshly hardened manifest), and
  `firmware-release.yml` right after publishing (a new fw-v* release takes
  `latest` the instant it publishes and would otherwise be born without the
  manifest). Old installs then see the update, verify it against the same
  updater pubkey every build has embedded, and come out polling the right
  endpoint. Devices never notice: they fetch `manifest-<product>.json` only.
- **Applies to:** **every compiled-in update URL in every target** — the
  Flasher's and Lab's updater endpoints, the firmware's OTA manifest URL, the
  Vision model manifest. Before moving any such URL, ask "who is already
  polling the old one, and what will they fetch there tomorrow?" — the answer
  must be "a working manifest", indefinitely, or the field is stranded. And
  when a rolling pointer release (`flasher-latest`, `fw-dev-latest`) gains a
  consumer, every workflow that creates or advances the release it shadows
  must keep the mirror fresh.

### 2026-07-28 (c) — `xcode-select` to an unversioned Xcode path never matches

- **Symptom:** iOS jobs "selected Xcode 16" and then built with whatever the
  runner image's default was — or, once a step actually depended on it,
  failed in ways that looked unrelated (missing simulators, wrong SDK).
- **Cause:** runner images install Xcode at *versioned* paths
  (`/Applications/Xcode_16.2.app`, never `Xcode_16.app`), and the trailing
  `|| true` swallowed the `invalid developer directory` error, so the no-op
  passed silently for months.
- **Fix:** resolve the newest installed version and always print the result:
  ```sh
  latest="$(find /Applications -maxdepth 1 -name 'Xcode_16*.app' | sort -V | tail -1)"
  if [ -n "$latest" ]; then sudo xcode-select -s "$latest"; fi
  xcodebuild -version
  ```
  A selection step that can't tell you what it selected isn't a step, it's a
  wish. Same class of rot as hard-coding a simulator model name
  (`heal.sh` now picks the newest installed iPhone simulator for the same
  reason).
- **Applies to:** `ios-selfheal.yml`, `ios-release.yml` (both fixed);
  any future macOS job that pins a toolchain path.

### 2026-07-28 (d) — CI archives die on a fresh team: automatic signing archives as DEVELOPMENT, and development profiles need a registered device

- **Symptom:** the first authenticated `ios-release.yml` run failed archiving
  all three targets with "Your team has no devices from which to generate a
  provisioning profile" — even though the release was bound for TestFlight,
  which never involves registered devices.
- **Cause:** `xcodebuild archive` under automatic signing signs with a
  *development* profile (distribution happens at export), and Apple will not
  mint a development profile for a team with zero registered devices. CI
  runners never have a device to offer.
- **Fix:** register **any one device** on the team (Certificates,
  Identifiers & Profiles → Devices → +, with the phone's UDID from Finder) —
  one-time, and it unblocks every future archive. The tempting CI-side
  patch — `CODE_SIGN_IDENTITY="Apple Distribution"` on the archive — does
  NOT work: automatic signing rejects it with "conflicting provisioning
  settings". Corollary for dry runs: export with `app-store-connect`
  (+ `publish=false`); `release-testing` is an ad-hoc export that *also*
  requires registered devices.
- **Applies to:** `ios-release.yml`, `tvos-release.yml` (an Apple TV
  registers the same way), and any Apple-platform CI archive with automatic
  signing on a team that may have no registered devices.

### 2026-07-28 (e) — Per-run cloud certificates orphan themselves: the second CI signing run always fails

- **Symptom:** the first signing run after device registration got past every
  earlier gate and failed with "Revoke certificate: Your account already has
  an Apple Development signing certificate for this machine, but its private
  key is not installed in your keychain."
- **Cause:** `-allowProvisioningUpdates` cloud signing *created* a
  certificate during an earlier run — and its private key lived only in that
  ephemeral runner's keychain, which was destroyed with the runner. Every
  later run sees the account's certificate, has no key for it, and
  non-interactive xcodebuild will not auto-revoke. Per-run certificate
  creation is structurally unsound on throwaway machines; distribution
  certificates make it worse (Apple caps them at 2–3 per team).
- **Fix:** import a persistent identity: export Apple Development + Apple
  Distribution from a real Mac's Keychain Access as one `.p12`, store as the
  `APPLE_CERTIFICATE` / `APPLE_CERTIFICATE_PASSWORD` secrets (the exact
  names desktop-lab/MOBILE.md already documents), and have the workflow
  import it into a temp keychain (`security create-keychain` → `import` →
  `set-key-partition-list` → `list-keychains`). Orphaned Apple Development
  certificates on the account are safe to revoke — dev certs are recreated
  on demand. Cloud signing then only manages *profiles*, which are
  stateless.
  One caveat: `APPLE_CERTIFICATE` is repo-wide — the macOS desktop pipeline
  keeps its *Developer ID Application* identity in the same secret
  (`desktop/SIGNING.md`), so the `.p12` must be a **combined** bundle
  containing every identity the pipelines need, never a platform-only
  replacement.
- **Applies to:** `ios-release.yml` and `tvos-release.yml` (both fixed), and
  any Apple-platform job that signs on ephemeral runners with
  `-allowProvisioningUpdates`.

### 2026-07-28 (f) — Distribution export needs an Admin API key: "Cloud signing permission error"

- **Symptom:** with archive green, `xcodebuild -exportArchive` (automatic
  signing, `app-store-connect` method) failed in seconds with "Cloud signing
  permission error" + "No profiles for '<bundle id>' were found" for every
  target — even though the keychain held a valid imported Apple Distribution
  identity.
- **Cause:** creating **distribution** provisioning profiles and touching
  cloud-managed distribution certificates requires an **Admin**-role App
  Store Connect API key. A lesser key can mint development profiles (so the
  archive works, which makes the export failure look mysterious), and a
  key's role cannot be upgraded after creation.
- **Fix:** two halves. (1) Generate a new API key with **Admin** access and
  update `APPLE_API_KEY` / `APPLE_API_KEY_BASE64`. (2) Pin
  `signingCertificate` in ExportOptions ("Apple Distribution", or "Apple
  Development" for a development-method export) so the export prefers the
  persistent imported identity over requesting a cloud-managed one.
- **Applies to:** `ios-release.yml` (fixed); any future Apple-platform
  export with automatic signing.

### 2026-07-28 (g) — altool never takes a key path: stage the .p8 where it actually looks

- **Symptom:** the first run to reach "Upload to App Store Connect" failed
  validation with Cocoa error -43: "The file 'AuthKey_….p8' could not be
  found in any of these locations: './private_keys', '~/private_keys',
  '~/.private_keys', '~/.appstoreconnect/private_keys'."
- **Cause:** `xcrun altool` accepts only `--apiKey <id>` and searches those
  four fixed directories — unlike `xcodebuild`, it has no
  `-authenticationKeyPath` equivalent, so the `$RUNNER_TEMP/keys/…p8` the
  workflow materializes is invisible to it. Latent until every earlier
  signing gate was cleared, because no run had ever reached the upload.
- **Fix:** `asc_publish.sh` now copies `$APPLE_API_KEY_PATH` into
  `~/.appstoreconnect/private_keys/AuthKey_$APPLE_API_KEY.p8` before calling
  altool. Fixed in the shared script precisely so both callers inherit it.
- **Applies to:** `ios-release.yml` and `tvos-release.yml` (both publish
  through `.github/scripts/asc_publish.sh`).

### 2026-07-28 (h) — ASC's SDK floor bites AFTER a green upload: ITMS-90725 arrives by email

- **Symptom:** the first fully green `ios-release.yml` run (validated,
  uploaded, tagged `ios-v0.1.0`) never reached TestFlight. Minutes later
  Apple emailed "ITMS-90725: SDK version issue — this app was built with the
  iOS 18.2 SDK. All iOS and iPadOS apps must be built with the iOS 26 SDK or
  later." `altool --validate-app` does NOT catch this; asynchronous
  post-upload processing does, so CI is green while the build is dead.
- **Cause:** the workflow pinned `macos-14` + `Xcode_16*` (both chosen for
  earlier, unrelated reasons). Apple enforces a rolling minimum SDK for App
  Store Connect uploads; the runner image and Xcode glob silently aged out.
- **Fix:** `runs-on: macos-26` (GA since 2026-02, default Xcode 26.x) and
  select `Xcode_26*`, in the release, the self-heal/CI builds (the first
  compiler must match the shipping SDK), and both tvOS jobs — the same floor
  applies per-platform. Fallout: the tag guard correctly refuses to re-run
  a tagged version, and ASC has the dead binary as v0.1.0 build 1 — a
  post-upload rejection therefore BURNS the version; bump
  `MARKETING_VERSION` and ship the next one.
- **Applies to:** `ios-release.yml`, `ios-selfheal.yml`,
  `tvos-release.yml`, `tvos.yml` (all fixed), `desktop-mobile-release.yml`
  (already on `macos-latest`, which tracks new images; retired 2026-09-08).
  Watch for the same aging on the next annual Xcode requirement.

### 2026-07-28 (i) — Non-blocking build loops rot silently: watch/dash/dash-modes missing from every firmware release ever cut

- **Symptom:** the Flasher's product picker showed "no published release
  yet" for Canary Watch Station, Dash, and Dash · Modes while their
  siblings said "release 2.4.0". The fw-v2.4.0 release carried no
  `canary-display-watch/dash/dash-modes` binaries, factory images, or
  manifests — and neither did any earlier release from this workflow.
  Every run was green.
- **Cause:** two independent failures inside a deliberately non-blocking
  loop. (1) The release step compiled the three flavors with `arduino-cli
  compile --profile`, but profile mode installs libraries into an isolated
  internal dir where the sketch's `lv_conf.h` can never be staged — LVGL
  8.4 resolves its config as `libraries/lvgl/src/../../lv_conf.h`, so
  watch/dash died on `fatal error: ../../lv_conf.h: No such file or
  directory`. (2) The `modes` profile pins a vendor board
  (`waveshare_esp32_s3_touch_lcd_43b`) that fails `Invalid FQBN` in
  profile mode. Meanwhile push CI (`firmware.yml`) proved a DIFFERENT
  path — explicit `--fqbn` + user-space libraries + a `cp lv_conf.h`
  staging step — and only exercised profile mode on the core-3 profiles
  the release never uses. Each release failure surfaced as `::warning::`
  (non-blocking by design, so a display hiccup can't sink the signed OTA
  release), which meant nobody ever saw it.
- **Fix:** `firmware-release.yml` now builds the three flavors exactly the
  way `firmware.yml` proves on every push: a pinned core-2.0.17 install
  (GFX 1.4.9 / LVGL 8.4.0 / NimBLE 1.4.3) via `setup-arduino-esp32`,
  `lv_conf.h` copied to the libraries-dir root, and the sketch.yaml
  profiles' own FQBNs passed explicitly (`modes` = the dash board + the
  gear flags staged by `setup.sh flavor modes`; the assemble step's
  product-string check still guards the dash-modes identity).
- **Applies to:** any workflow with a non-blocking loop around builds —
  if a step is allowed to fail quietly, something else must count the
  outputs. The assemble step already warned per-missing-binary; a warning
  nobody reads is not a control. And: a release workflow must build the
  same way CI builds, or CI green proves nothing about the release.

### 2026-07-28 (j) — RGB-panel boards must ship the core-3 pairing: core-2 has no bounce buffers and the glass visibly flickers under WiFi

- **Symptom:** flicker / tearing / sideways shifting on the 4.3B dash
  glass in normal operation (WiFi is always up on a fielded Canary).
- **Cause:** the ESP32-S3 RGB peripheral scans its framebuffer out of
  PSRAM continuously; when the radio contends for PSRAM bandwidth the
  scanout underruns and the panel visibly glitches. The fix is bounce
  buffers (small internal-SRAM staging the LCD DMA streams from), which
  exist only in GFX 1.6.x — the core-3 pairing. GFX 1.4.9 (the core-2
  pairing) predates the parameter, so any core-2 dash build carries the
  defect by construction. And EVERY RGB build was core-2: the (i) fix
  below initially put the 4.3B dash/modes release builds on core 2.0.17
  (correct for the SPI watch, wrong for RGB glass), and the dash-family
  PlatformIO envs — dash7 included, the one RGB product that actually
  shipped in fw-v2.4.0 — all extended the core-2 base, so fielded Dash 7
  units flicker today. (An earlier version of this entry claimed dash7
  had already moved to core-3; that was wrong — only the C6 nightstand
  base had.)
- **Fix:** two halves. `firmware-release.yml` splits the display Arduino
  builds: watch on the core-2 row (SPI panel, bench-validated pairing),
  dash + modes on core 3.3.10 + GFX 1.6.6 / LVGL 9.5.0 / NimBLE 2.5.0
  with bounce buffers compiled in — the same rows firmware.yml proves on
  every push. And `canary-display.ini` moves `[env:canary-display-dash]`
  (which every dash-family env, dash7 included, extends) onto the
  pioarduino core-3 platform with the core-3 library row, so PlatformIO
  release and bench builds get the bounce buffers too. `flavors.json`
  groups the CI build order by platform so the shared PLATFORMIO_CORE_DIR
  sees one platform switch, not many (the fw-v2.3.0 output-wipe
  mechanism). `display_dash.cpp` marks the core-2 RGB path bench-only.
- **Applies to:** every RGB-parallel-panel board, on any target. SPI
  panels (watch, nightstand, touch169) have no scanout-contention
  mechanism and stay on their bench-validated pairing. If a new RGB board
  joins the fleet, its release build belongs on the core-3 row from day
  one.

### 2026-07-29 (k) — Two core versions in one job: the cache layers them and an unversioned FQBN takes the newest

- **Symptom:** `fw-v2.4.1` — the release that finally fixed the display
  builds — shipped six of seven display products. The Canary Watch
  Station was missing again: `canary-display watch produced no binary`,
  a `::warning::`, run green. Dash and Dash · Modes, built two steps
  later, were fine.
- **Cause:** the release job calls `setup-arduino-esp32` three times
  (latest core for the WAP, 2.0.17 for the SPI watch, 3.3.10 for the RGB
  dash). Each call restores a `~/.arduino15` cache **into the same
  directory** — `actions/cache` extracts, it does not clear — and
  `arduino-cli core install X@V` is a no-op when V is already present.
  So both 3.3.x and 2.0.17 sat in the tree, and an FQBN carries no
  version: the watch compiled against the NEWEST installed core (3.x)
  with the core-2 library row pinned beside it, which is the documented
  mixing failure (`esp32-hal-periman.h: No such file or directory`) and
  dies in seconds. The dash row "worked" only because its wanted core
  happened to be the newest — which is exactly why the defect was
  invisible from that side.
- **Fix:** `setup-arduino-esp32` gains `exclusive-core`. When true it
  uninstalls every other `esp32:esp32` version before installing this
  row's, then **asserts** the requested version is the installed one and
  fails the step if not. The assertion lives in setup, where failing
  loudly is correct — the display compiles downstream are deliberately
  non-blocking, so a wrong core there can only ever surface as a warning
  and a missing product. Both display rows in `firmware-release.yml`
  set it; `flasher-release.yml` was also ported off profile mode onto
  the same two-row build (it had carried lesson (i)'s defect untouched,
  so the "Flasher Factory Images" button had never produced a watch,
  dash, or modes image either).
- **Applies to:** any job that installs more than one version of the same
  Arduino platform — and, generally, any toolchain selected by an
  unversioned identifier. If a build's correctness depends on *which*
  version is installed, assert it after install; don't infer it from the
  install command succeeding. Same shape as the PlatformIO core-dir
  isolation (lesson (j)/#1313): shared toolchain directories are state,
  and a cache restore is not an install.

### 2026-07-29 (l) — A local `uses: ./` action comes from the WORKSPACE, so a tag checkout silently downgrades it

- **Symptom (caught in review, before it shipped):** `flasher-release.yml`
  on `channel=release` would have rebuilt an old tag using that tag's copy
  of `.github/actions/setup-arduino-esp32` — the one without
  `exclusive-core`. GitHub only *warns* on an unexpected input, so the
  run would look fine while quietly reproducing the mixed-core failure
  from (k); a tag predating the action entirely would fail the step.
- **Cause:** local composite actions are read from the checked-out
  workspace at step time. This workflow deliberately checks out the
  **tag** it is rebuilding, so every `./`-referenced action is that tag's
  version — even though the workflow YAML itself is the dispatch ref's.
  The two halves of a run can therefore come from different commits.
- **Fix:** the existing tooling overlay (which already refreshes
  `make_factory.py`, `build_flash_manifest.py`, and `flash.json` from the
  dispatch ref) now also overlays `.github/actions/setup-arduino-esp32`,
  with `cp -RL`.
- **Applies to:** any workflow that checks out a ref other than the one it
  was dispatched from — rebuild buttons, backport jobs, tag-repair jobs.
  If the workflow body is "today" but the workspace is "then", every
  local action, script, and config it touches is "then" until you
  overlay it. Decide per file which era it should come from, and say so.

### 2026-07-29 (m) — One secret name, two Apple certificates: setting up the iPhone app silently un-shipped the Mac apps

- **Symptom:** `flasher-v0.3.4` published and signed fine at 06:23. Every
  desktop release after 17:00 that day failed — three in a row, so
  **Flasher 0.3.5 never shipped** — with tauri's
  `failed to bundle project: certificate from APPLE_CERTIFICATE "Apple
  Development: …" does not match provided identity "***"`. Nothing in the
  desktop tree had changed. The firmware releases beside them were green,
  so the master button reported a healthy push while one product silently
  stopped shipping.
- **Cause:** `APPLE_CERTIFICATE` / `APPLE_CERTIFICATE_PASSWORD` were read by
  **six** workflows that need **different certificates**. The Apple-native
  pipelines (`ios-release`, `tvos-release`, `desktop-mobile-release` — the
  last since retired, 2026-09-08) sign for the **App Store** and want an
  **Apple Distribution** identity; the
  Tauri desktop pipelines (`desktop-flasher-release`, `desktop-release`)
  produce a **notarized DMG downloaded outside the App Store**, which
  requires **Developer ID Application** — `desktop/SIGNING.md` even says in
  bold *not* Apple Distribution. Standing up iOS signing wrote an iOS `.p12`
  into the shared name, which is correct for iOS and fatal for macOS.
  Whoever writes the secret last breaks the other platform, with no warning
  and no diff to point at.
- **Fix:** give each signing domain its own namespace. The desktop apps now
  read `APPLE_DESKTOP_CERTIFICATE` / `APPLE_DESKTOP_CERTIFICATE_PASSWORD`
  (Developer ID Application); iOS/tvOS/mobile keep `APPLE_CERTIFICATE`
  (Apple Distribution) untouched, so the working iPhone setup is not
  disturbed. Both desktop workflows also gained a **preflight**: decode the
  `.p12`, list every certificate common-name in it, and fail in seconds if
  `APPLE_SIGNING_IDENTITY` isn't among them — printing what *was* found —
  instead of dying ten minutes into a bundle. It warns, too, if the identity
  isn't a `Developer ID Application:` one.
- **Applies to:** every credential shared across targets in one repo —
  signing certs, API keys, provisioning profiles. If two platforms need
  *different values* for the same concept, they need *different names*; a
  shared name is a silent coupling that only shows up as someone else's
  build failing later. And validate credentials at the START of a long job,
  where the error is cheap and legible.

### 2026-07-29 (n) — `security export -t identities` exports EVERY identity, and tauri validates the last one

- **Symptom:** with the Developer ID certificate correctly created and the
  new `APPLE_DESKTOP_CERTIFICATE` secret in place, the signed macOS build
  still died ~8 minutes in with the same message as the collision it was
  meant to fix: `certificate from APPLE_CERTIFICATE "Apple Development:
  …" does not match provided identity`. The (m) preflight PASSED, because
  the requested identity really was inside the `.p12`.
- **Cause:** two facts meeting. `security export -k login.keychain-db -t
  identities` exports **every** identity in the keychain — not just the
  ones `security find-identity -v -p codesigning` lists (that command
  filters to identities valid for the codesigning policy, which is why it
  showed only one while three were present). And tauri checks the **last**
  certificate it finds in the bundle against `APPLE_SIGNING_IDENTITY`, so
  a `.p12` carrying the iOS Apple Development / Apple Distribution
  identities alongside the Developer ID one aborts even though the right
  certificate is there.
- **Fix:** the `.p12` must contain exactly ONE identity — in Keychain
  Access, expand the certificate and export the certificate row alone. The
  preflight now also fails when the bundle holds anything besides the
  requested identity, naming the extras, so this costs seconds instead of
  a full build. "Contains the right cert" was too weak a check; "contains
  only the right cert" is the real invariant.
- **Applies to:** every `.p12` fed to a CI signer. Verify the *shape* of a
  credential bundle, not just that the needle is somewhere in it — and
  never assume an export command exports the subset you were looking at.

### 2026-07-29 (o) — A credential runbook made of copy-paste steps fails at the paste, not the crypto

- **Symptom:** four consecutive dry runs of `desktop-flasher-release.yml`
  died in the signing preflight, and not one of them was a signing
  problem. In order: a three-identity `.p12` (twice, see (n)); then
  `APPLE_DESKTOP_CERTIFICATE` **empty**, because Keychain Access had saved
  the re-export somewhere other than the path the instructions assumed, so
  `base64 -i <that path>` printed nothing and `gh secret set` stored the
  empty string; and before that, a pasted block whose assignment line
  carried a trailing `# comment`, which zsh runs as a command — leaving the
  variable unset so every later check read zero and *still* wrote both
  secrets.
- **Cause:** the runbook was a sequence of human steps over a credential
  whose correctness is invisible locally. Each step had a silent failure
  mode (`gh secret set` accepts an empty value; `base64` of a missing file
  exits 0 on some paths; a GUI remembers its own last directory; `#` is a
  comment in a file but a command in an interactive zsh line), and the
  first place any of them surfaced was a CI job eight steps in.
- **Fix:** `desktop/scripts/set-desktop-signing-secrets.sh` — one command,
  no paths to substitute, no GUI. It reads the identity from the keychain,
  repacks *only* that certificate and the private key that matches it **by
  public-key digest** (the export's order is not guaranteed; in testing the
  key sat two positions away from its certificate, so pairing by position
  would have produced a `.p12` that imports cleanly and then cannot sign),
  and refuses to upload anything unless the result has exactly one
  certificate, one matching key, an unexpired cert, and a CN identical to
  the identity string. It sets `APPLE_SIGNING_IDENTITY` from that same
  certificate, so the workflow's exact-string comparison cannot fail on a
  stray space. Values go to `gh` on **stdin**, never argv.
- **Applies to:** any credential a human has to move by hand into CI. If
  correctness is only observable in CI, the local step must verify it
  locally and refuse to proceed — a documented click-path cannot. Ask what
  the preflight demands and make the setup tool produce exactly that; here
  the guard's real invariant was "exactly one certificate", so the script
  omits even the Apple intermediate.
- **Second-order trap caught in review:** a *partial* credential setup is
  worse than none. The desktop workflows pick the unsigned branch unless
  `ENABLE_MACOS_SIGNING` is exactly `true`, and notarization needs
  `APPLE_ID` / `APPLE_PASSWORD` / `APPLE_TEAM_ID` — none of which the
  certificate script owns. Setting only the three cert secrets and calling
  it done would ship an **unsigned** app under a green checkmark. A setup
  tool that covers part of a credential set must enumerate what it did
  *not* set, because the failure mode of the remainder is silent success.

### 2026-07-29 (p) — openssl and macOS disagree about PKCS#12: "wrong password?" when the password is right

- **Symptom:** with a correct single-identity Developer ID `.p12` in
  `APPLE_DESKTOP_CERTIFICATE`, the (m)/(n)/(o) preflight passing cleanly,
  and `ENABLE_MACOS_SIGNING=true`, the signed macOS build still died —
  7.5 minutes in, at the bundling step:
  ```
  security: SecKeychainItemImport: MAC verification failed during PKCS12 import (wrong password?)
  failed codesign application: failed to run command security import
  ```
  The password was **not** wrong. The same `.p12` and the same password
  had just been opened successfully by `openssl` three times: once by the
  setup script, twice by the preflight.
- **Cause:** the two tools support different PKCS#12 encryption. OpenSSL 3
  defaults to AES-256-CBC with a **SHA-256** MAC; macOS's Security
  framework only understands the legacy **SHA-1** MAC, and reports every
  other MAC as a password failure. A Mac with Homebrew openssl first on
  `PATH` therefore produces a file `openssl` reads perfectly and
  `security import` — which is what tauri runs to sign — cannot read at
  all. The misleading error sends you to re-check the password, which is
  the one thing that was never wrong.
- **Fix:** two halves. `set-desktop-signing-secrets.sh` now exports with
  `-keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1`, and the
  release preflight **re-encrypts** whatever it is handed into that form
  before tauri sees it (`APPLE_CERT_P12_B64`), so the pipeline no longer
  depends on which openssl the operator happens to have. Both then prove
  the result by running `security import` into a throwaway keychain and
  deleting it — the same command that failed.
- **Applies to:** any credential validated by one implementation and
  consumed by another. Six checks passed before this because all six were
  openssl checking openssl's own output; the format was never the thing
  under test. **Validate with the tool that will actually consume the
  artifact**, especially when a library and an OS framework both claim to
  implement the same standard. And distrust the error text: "wrong
  password?" was a guess by code that could not tell the difference.
- **Outcome:** Flasher 0.3.5 shipped signed and notarized on the next run —
  the first Apple-signed desktop build this repo has produced. Verified
  end to end on real machines, not just in CI: the `.dmg` opened on macOS
  with no Gatekeeper prompt, and on Linux an installed 0.3.4 detected the
  update, showed these notes, installed on one click, and logged it. All
  ten release assets were counted, and the updater-URL consistency guard
  passed. The map of which certificate signs which target now lives in
  [`docs/APPLE_SIGNING.md`](../docs/APPLE_SIGNING.md).

### 2026-07-30 (q) — A released S3 prints to pins nobody wired: the serial monitor was silent by build flag

- **Symptom:** "the serial monitor in the app isn't working for all
  firmwares." It worked on some boards and was silent on others, with no
  error — the port opens, the monitor connects, and nothing ever
  arrives. This also blocked diagnosing two *other* open bugs, because
  the released firmware could not tell us anything about itself.
- **Cause:** the ESP32 Arduino core decides at build time whether
  `Serial` is the USB console or UART0 on the GPIO pins. ESP32-S3 needs
  CDC-on-boot ENABLED; ESP32-C3/C6 must NOT have it (they provide
  `Serial` on USB-Serial/JTAG, and the flag prevents it). The PlatformIO
  bench had this right — `-DARDUINO_USB_CDC_ON_BOOT=1` in `common.ini`,
  undefined for C3/C6 — but the RELEASE FQBNs said `CDCOnBoot=default`
  (i.e. off) on two S3 targets and omitted the option entirely on a
  third. So every released S3 image printed to a header nobody has
  wired, while every bench build printed fine.
- **Fix:** `CDCOnBoot=cdc` on all three S3 release FQBNs, plus
  `scripts/lint_usb_console.py` in the repo-lints job: it parses the
  release FQBNs, infers the chip family, and fails when an S3 lacks
  CDC-on-boot or a C3/C6 has it — cross-checked against `common.ini` so
  the rule can't quietly enforce agreement with the wrong thing. The
  lint found the third FQBN immediately; grepping for `CDCOnBoot` had
  missed it precisely because the option was absent.
- **Applies to:** the third instance of release-vs-bench drift, after
  (i) the display firmware missing from five releases and (j) the
  core-version pairing. The pattern is always the same: the path we
  TEST and the path we SHIP are configured in different files, and
  nothing compares them. When a build knob changes behavior and lives
  in two places, write the lint that compares them — a knob whose only
  symptom is silence will not report itself.

### 2026-07-30 (r) — PR CI compiled three files out of a crate, so a merged change had no compile coverage at all

- **Symptom:** a change to `desktop/src-tauri/src/hub.rs` was reviewed and
  merged with the crate never compiled — not locally (it needs GTK/WebKit
  dev libraries that a headless container lacks) and not in PR CI. The
  first compile would have been the next release build, on `main`. It
  happened to compile; the check was luck, not process.
- **Cause:** `desktop-hub-core.yml` path-triggered on `desktop/hub-core/**`,
  `desktop/hub-io/**`, and **three individually named files** —
  `rescue.rs`, `port_hint.rs`, `health.rs` — which a `tauri-pure-modules`
  job compiles in isolation as pure modules. Everything else in the crate
  (`hub.rs`, `provisioning.rs`, `lib.rs`) matched no path and was built by
  no job. The workflow looked like desktop coverage and was coverage of a
  hand-picked subset.
- **Fix:** a `tauri-crate-check` job that installs the Linux GUI dev
  libraries and runs `cargo check --all-targets` on `desktop/src-tauri`,
  plus a `desktop/src-tauri/**` path trigger so edits anywhere in the crate
  reach it. `check`, not `build` — the type error is the point, not a
  binary.
- **Applies to:** any workflow whose paths enumerate FILES rather than the
  unit that must compile. A per-file trigger silently becomes wrong the
  moment someone adds a file, and the failure mode is not a red build —
  it is no build, which reads identically to a green one. If a crate must
  compile to ship, something in PR CI must compile the crate; and if it
  cannot be compiled locally, that is a reason to add the job, not a
  reason to trust review.

### (s) 2026-07-31 — measure the artefact before designing against it

The design note for the hub Wi-Fi seed said "parse the image's **MBR** partition
table; find partition 1 (the **FAT32** boot volume)". Both halves were wrong.
`haos_rpi5-64-18.1.img` is **GPT** behind a protective MBR, and `hassos-boot` is
**FAT16** (32695 clusters — FAT32 starts at 65525). Either mistake alone would
have produced an injector that refused the real image, with a full green test
suite behind it, because the tests would have been written from the same wrong
premise.

Ten minutes with `curl -r`, `xz -dc` and a partition-table dump settled both
before any code existed. The rule: **when a change depends on the internal
layout of an artefact you download, dump the artefact first.** Recalling how
these images are "usually" laid out is not evidence.

Related, same shape: derive a format's variant from the data (FAT width comes
from the cluster count, per the spec) rather than from a self-declared field —
the partition type byte and the `FAT16`/`FAT32` ASCII in the boot sector are
both routinely wrong.

### (t) 2026-07-31 — your own reader agreeing with your own writer proves little

`hub_fat` writes into a FAT filesystem; its unit tests read the result back with
`hub_fat`. That cannot catch a shared misunderstanding — a writer and reader that
agree on a *wrong* layout pass every test and still hand the operator a card the
Pi can't read.

So the suite hands the artefact to code that has never seen ours: `mkfs.fat`
creates the volume, `fsck.fat -n` audits it (both FAT copies, every cluster
chain), `mtools` reads the file back. That is what caught the FSInfo free-cluster
count being left "unknown", which our own reader had no opinion about.

Two traps worth repeating:

- **A skipped test reports green.** These tests skip when the external tools are
  absent, so CI installs them *and* fails the job if a `SKIP(tooling)` marker
  appears. Without that second half the check would have been a tick over
  nothing — the same silent no-op the change existed to remove.
- **Distinguish kinds of skip.** The first version of that guard failed CI,
  because the optional real-image test legitimately skips when no multi-gigabyte
  HAOS image is on the runner. `SKIP(tooling)` fails; `SKIP(optional)` doesn't.

### (u) 2026-07-31 — a workflow that pushes to your branch leaves CI gated

`emulator-dist-refresh.yml` (and any workflow that commits back — the model
regenerators do the same) pushes with `GITHUB_TOKEN`. The run it creates on the
new head does not simply start: GitHub parks it at **`action_required`**,
awaiting manual approval, because the push actor is a bot.

The failure mode is quiet and specific. The PR head now has **zero completed
checks**, so `get_check_runs` returns nothing and the PR reads as "CI hasn't
started yet" rather than "CI is waiting for you". Wait long enough and it still
says nothing. Meanwhile the *previous* head's green ticks are what a reviewer
remembers, and those were for different bytes.

What to do:

- **Treat zero completed checks on a head as a red flag, never as "too early".**
  Twice in this session a PR with no checks turned out to be a PR whose CI could
  not run — once from squash-merge divergence (`mergeable_state: dirty`), once
  from this approval gate.
- **Push a commit from your own token to un-gate it.** A normal PR push runs the
  full suite without approval. Approving the held run works too if you have the
  permission and would rather not add a commit.
- **Re-sync before committing.** That workflow pushed directly to the branch, so
  a local tree from before it is behind; commit on top of a `git fetch` +
  reset, not on top of your stale HEAD.

### (v) 2026-07-31 — the guards this session's bugs earned

Four things went wrong that CI could not have caught, and three of them now have
a guard. Recording which, because "we fixed it" and "it cannot come back" are
different claims.

**Guarded now:**

- **`scripts/lint_wifi_join_policy.py`** — no board may `ESP.restart()` on a
  Wi-Fi link that has never associated. That reboot loop shipped on the 4-inch
  display: boot join times out, board reboots, identical join fails again,
  forever, so the setup wizard that could fix the password never appears. Three
  firmwares had copy-pasted the retry logic and drifted apart, and a fourth copy
  sat in the wasm emulator under a comment claiming it was "the same as glass"
  when it no longer was. The lint checks every supervisor file, the generated
  Arduino sketch, and the emulator.
- **`release_notes.py` now rejects malformed headings.** `## 0.3.7 —
  unreleased` did not fail the check; it was **invisible** to it, parsed as *no
  section at all*. The bill arrives later, on release day, as "no section for
  0.3.7". Anything starting `## <digit>` must now parse strictly or it is an
  error immediately.
- **`check_app_versions.py` covers `Cargo.lock`** (lesson (u)'s sibling): it
  printed "in all three files ✓" over a stale lockfile — the exact bug it was
  written to prevent, one file further along.

**Not guarded, and honestly can't be by a lint:** the design note that said
"MBR / FAT32" when the image is GPT / FAT16 (lesson (s)). No static check knows
what a downloaded artefact contains. The mitigation is procedural — dump the
artefact before designing against it — plus tests that pin the *measured*
geometry so a future HAOS change fails on a runner instead of on a card.

**The shape all of these share.** Every one was a step that did nothing while
reporting success: a reboot that looked like recovery, a heading that looked
like a section, a version check that looked complete, a skipped test that
looked green. When adding a guard, the question is not "does it pass?" but
**"if the thing it guards were broken right now, would it fail?"** Both new
lints were verified by reintroducing the original bug and watching them go red.
A guard nobody has seen fail is a guard nobody has tested.

### (w) 2026-07-31 — CI timeouts are a cliff, not a slope

`PlatformIO Build (canary-display)` ran 43–44 minutes against `timeout-minutes:
45`. It passed every time, so nothing ever drew attention to it — and it was one
slow runner away from a red X that reads like a broken build but is really a
stopwatch. Raised to 90.

The asymmetry was arithmetic, not toolchain: that job builds **17** environments
(dash plus nine feature variants, dash7, watch, watch-modes, two nightstands,
touch169, playground) while every other flavor builds 2–3 and finishes in under
five minutes.

Two things worth carrying:

- **A job at >90% of its timeout is a latent red, not a pass.** If you notice
  one, treat the margin as the finding.
- **The real fix is sharding, not a bigger ceiling.** Splitting those 17 across
  parallel jobs would cut wall-clock and say WHICH environment broke instead of
  "display failed". It changes job names, which can break required-status checks
  on main — so it belongs in its own reviewable change, not bundled into an
  unrelated PR.

### (x) 2026-07-31 — a lint is code, and it needs its own tests

`scripts/lint_wifi_join_policy.py` decides whether an `ESP.restart()` is
legitimately gated by walking C++ brace depth with regexes. It took **four**
attempts to get right, and the first three were all wrong in ways that would
have gone unnoticed, because the clean tree passed each time:

1. **A proximity window missed its own bug class.** v1 accepted any restart
   with `ever_online` within 20 lines above it — which includes the lines that
   populate the `WifiRetry` struct. An ungated reboot placed just above the
   shared switch sailed straight through. A false negative on the exact defect
   the lint exists to prevent.
2. **Checking only the innermost enclosing block rejected correct code.** v2
   flagged `if (s_ever_online && …) { if (radio_ok()) { restart } }`, because
   the inner `if` says nothing about being online. **False positives are the
   worse failure**: they block correct work and train people to route around
   the check.
3. **`\bever_online\b` does not match `s_ever_online`.** `_` is a word
   character, so there is no boundary before `ever`. The real tree hid this
   because its reboot routes through `wifi_next_action`; only an adversarial
   fixture surfaced it.
4. **"Opener plus two lines above" re-admitted defect 1.** Allowing two lines
   of context for a split condition pulled `st.ever_online = s_ever_online;`
   back into scope. The fix is to reconstruct the header exactly — walk back
   only while the parentheses are unbalanced.

Defects 3 and 4 were both caught by `scripts/tests/test_lint_wifi_join_policy.py`,
which is why it exists. The tests are the fixtures, not the tree: every real
call site is one shape, and a heuristic needs the shapes that are *not* in the
tree yet.

The rules that fall out of this:

- **Write the adversarial fixture, not just the happy one.** For every guard,
  ask what the *broken* code looks like — and then also what *correct but
  unusual* code looks like, because that is where false positives live.
- **A guard nobody has watched fail is a guard nobody has tested.** Verify by
  reintroducing the original bug. If it stays green, the guard is decoration.
- **Prefer checking the property over the mechanism.** This lint asks "does
  this file speak the shared vocabulary?" rather than "does it contain this
  include line" — the latter would have forced a cosmetic edit to a file the
  committed wasm `dist/` artifacts are built from, for no behavioral gain.

### (y) 2026-08-02 — imagestack layers are declared front-to-back, and the painting order is the exact opposite

**What happened:** the tvOS icon generator wrote the imagestack `Contents.json`
layers in painting order — `[Back, Middle, Front]`, back plate first, the way
you'd composite them. Apple's imagestack format lists layers **front-to-back**:
the FIRST entry is the front-most, and actool requires the LAST entry (the back
plate) to be fully opaque. With the order inverted, our transparent bird art
was being treated as the back plate — the simulator build passed, the
structural icon gate passed (it checked presence and sizes, not order), and the
failure surfaced as a build error in PR CI: *"The last image stack layer with
content, 'Front', must be a fully opaque bitmap."* Had it not failed there, the
shipped parallax would have rendered the canary BEHIND its background.

**The fix:** `make_app_icon.py` now keeps two orders — `LAYERS` (painting
order, for compositing the flat top-shelf image) and `STACK_ORDER`
(front-to-back, for the manifest) — and `check_app_icon.py` asserts the
declared order structurally, so the bug class fails by name in seconds.

**The generalized part:** when a format's list order is semantic, the natural
order you'd *produce* the items in is a plausible-but-wrong order to *declare*
them in — and a structural gate that checks presence without checking ORDER
passes both. When you add a "does every piece exist" gate, ask what the
pieces' arrangement means, and gate that too.

### (z) 2026-08-02 — a `lipo` with one slice still produces a file called "universal"

**What happened:** a user on a 2017 Intel MacBook Pro updated to the latest
Flasher and the Pi-over-USB-C panel failed instantly with

```
could not start rpiboot: Bad CPU type in executable (os error 86)
```

The macOS app is built `--target universal-apple-darwin`, so the sidecar Tauri
bundles is the file named `rpiboot-universal-apple-darwin`. The release job
built `rpiboot` once, natively, on the arm64 runner and then did
`lipo -create -output rpiboot-universal-apple-darwin rpiboot-aarch64-apple-darwin`
— a one-slice `lipo`, which succeeds and yields a perfectly valid Mach-O that
is arm64-only. It then `cp`'d that same arm64 binary to the
`rpiboot-x86_64-apple-darwin` name. Every artifact had the right filename and
the wrong contents. The reason was real (Homebrew's libusb only ever has the
runner's own arch, so there was nothing to link an x86_64 build against) and
was written down in a code comment claiming Intel Macs would "get a clear
error" — but os error 86 is not a clear error, and the sidecar next to it
(`espflash`) had been genuinely universal all along, so nothing looked odd.

**The fix:** build libusb from a pinned tarball once per arch, build `rpiboot`
once per arch against the matching one, and `lipo` both the dylib and the
binary. Pass the architecture through `CFLAGS`, never `CC` — upstream usbboot's
`CC_FOR_BUILD ?= $(CC)` would otherwise build the `bin2c` codegen helper for
x86_64 and then fail trying to *run* it on the arm64 runner. The step now
asserts `lipo -archs` lists both slices on the universal sidecar and on the
bundled dylib, asserts each per-arch file really is that arch, and asserts the
binary still points at `@executable_path/../Frameworks/libusb-1.0.0.dylib` and
at no build-machine path. Separately, `hub_core::hub_sidecar` turns this whole
error class into a sentence with a fix in it, for every sidecar, so the next
one is legible even before anyone reads a workflow.

**The generalized part:** two of these at once. First — **`lipo -create` with a
single input is not an error**, and neither is `cp a b`; a build step that
*names* an artifact for a property has to *verify* the property, because the
filename will keep the promise long after the contents stop. `file` printing
the answer into the log is not verification; nobody reads a green step. Second
— **a known limitation recorded only in a code comment is a limitation nobody
knows about.** If a platform is genuinely unsupported on a path, the app has to
say so in words the user can act on at the moment it fails; a comment in a
workflow reaches exactly the people who don't need it. Applies to every app
target that ships a bundled binary: Flasher, Lab, and the iPhone / iPad /
tvOS / Mac targets.

### (aa) 2026-08-04 — a lesson applied to one release path, and a lint scoped to the path that was already fixed

**What happened:** entry (q) above, again, in the release path it was never
applied to. `flasher-release.yml` builds the browser flasher's factory images
— the rebuild button and the dev channel, the two ways a board gets flashed
without cutting a version — and all three of its ESP32-S3 products were still
compiled with the console on UART0: `CDCOnBoot=default` on two, the option
absent entirely on the third. The same three sketches, built by
`firmware-release.yml` in the same repo, had carried `CDCOnBoot=cdc` since (q).

So the symptom (q) describes never actually went away for the people most
likely to hit it. A board flashed from the browser flasher was silent; the
identical product from a signed release printed fine; "the serial monitor
doesn't work for some firmwares" stayed true and stayed unexplainable. #1431
("say something when the board says nothing") was work spent on the symptom.

**Cause, in two layers.** The first is ordinary: a fix went in where the bug
was noticed and nowhere else, and `flasher-release.yml`'s own header says the
two paths "can't drift" because they share `build_flash_manifest.py` — true,
and irrelevant, because they drifted *upstream* of the shared part, in the
compile flags. Sharing the back half of a pipeline proves nothing about the
front half.

The second is the one worth the entry. Entry (q) ends with "write the lint that
compares them", and that lint was written — `scripts/lint_usb_console.py`,
pointed at `firmware-release.yml`. At the file that had just been fixed. A gate
aimed at the place you already looked is green on the day you write it and
green forever after, and its greenness is indistinguishable from coverage. It
reported OK, truthfully, about the wrong half of the problem, for months, while
the artifacts users flash carried the bug it was named after.

**The fix:** all three FQBNs matched to their twins in `firmware-release.yml`.
The lint now derives its own scope instead of being handed one: a workflow is
in scope when it PUBLISHES something a user flashes (uploads a release asset,
emits `manifest-flash.json`), so a new release path inherits the rule the day
it is written. Bench-only workflows are out of scope but cannot leave silently
— one carrying an S3 FQBN that is neither publishing nor named in `BENCH_ONLY`
fails the gate. Two vacuous-pass holes closed with it: zero FQBNs found is now
a failure (restructuring the workflows so the board strings moved made every
rule pass and printed "OK — 0 ESP32 release FQBN(s) agree"), and a missing
`common.ini` is now a failure rather than a skipped half-comparison.

**The generalized part:** when you fix a release bug, the question is not "did
I fix it" but **"which other path ships this exact thing?"** — and the answer
in this repo is nearly always "two", because there are two flashers, two
release workflows, and per-target app pipelines that each rebuild the same
payloads. CLAUDE.md already says this about user-facing diagnostics ("two
flashers, two frontends"); it is just as true of build flags, which are worse,
because a flag has no UI to look wrong in.

And when you write the lint that prevents the recurrence: **point it at the
population, not at the specimen.** Scope it by what a file DOES — publishes,
builds, ships — computed from the file, so new members join the population
automatically. A hand-written list of paths is a list of the places you had
already thought of, and it is exactly as complete as your memory on the day you
wrote it. Then prove the gate can fail: give it a tree with the bug in it and
watch it go red, and give it a tree with its own inputs removed and watch it go
red for that too. A drift gate that has never been observed failing is a
hypothesis, not a control. Applies to every release target: Flasher, Lab, the
firmware paths, and the iPhone / iPad / tvOS / Mac pipelines.

### (ab) 2026-08-04 — CloudKit does not fail without an entitlement, it dies; and the second fix died the same way

**What happened:** every iOS test failed, on every branch, for four days. Not
one of them was about iCloud. The whole account CI gave was

```
SecuraCV encountered an error (Early unexpected exit, operation never finished
bootstrapping. Underlying Error: Test crashed with signal abrt before
establishing connection.)
```

**Cause:** `CKContainer.default()` resolves its container by reading
`com.apple.developer.icloud-container-identifiers`. With no entitlement it does
not return nil and does not throw — it raises an Objective-C `CKException`,
"containerIdentifier can not be nil". Swift cannot catch that. The `try?` at
the call site is on `accountStatus()`; the process is already gone inside
`default()` before the await is reached. A build with `CODE_SIGNING_ALLOWED=NO`
carries no entitlements, CI builds exactly that, and #1430 had just wired
`CloudSync.refreshAvailability()` into `FleetStore.onAppear()`.

**The first fix was wrong, and it is the useful half of this entry.** Naming
the container — `CKContainer(identifier:)` instead of `.default()` — reasons
that the exception comes from resolving a nil identifier out of a missing
entitlement, so handing it a non-nil string skips that path and any real
entitlement problem then arrives as a `CKError` on the operation, which the
existing `try?` handles. That reasoning is sound and the conclusion is false.
CloudKit logs "Significant issue at CKContainer.m:748: your process must have a
com.apple.developer.icloud-services entitlement" and then traps *inside*
`__allocating_init(identifier:)` — `EXC_BREAKPOINT`, `brk 1`, equally
uncatchable. The signal changed from abrt to trap and nothing else did. It
shipped as "unverified, selfheal is the check that matters", and selfheal duly
said no.

**Fix:** decide at COMPILE time, because every runtime test is either wrong or
unavailable. `ubiquityIdentityToken` is cheap and non-throwing but answers
about iCloud *Documents*; this app declares no ubiquity container, so gating on
it risks switching iCloud off for every real user to protect a build nobody
ships. Reading the entitlement from the code signature needs `SecTask*`, which
is not in the public iOS SDK. What IS known for certain, before the app runs,
is that an unsigned build cannot carry entitlements — so `heal.sh` sets
`SECURACV_NO_CLOUDKIT` on the same line it passes `CODE_SIGNING_ALLOWED=NO`,
and the CloudKit paths are compiled out of exactly those builds. Signed builds
never see the flag, so it cannot mask a fault where CloudKit really works.

**Applies to:** any framework whose init can trap — CloudKit, and by the same
shape anything reading entitlements at construction. Three generalizations,
each paid for here:

**A framework that traps has no runtime guard, only a compile-time one.** Once
construction itself is the thing that dies, there is no object to hold and no
error to inspect; "call it and handle the failure" is not available at any
price. Ask whether the process could *ever* succeed, answer it before the
process starts, and compile the rest away.

**When a fix changes the signal but not the outcome, that is data, not
progress.** abrt to trap was the whole result of the first attempt, and it read
as movement. The test to apply is not "did the failure change" but "did the
failure stop"; anything else invites shipping the same bug with a new symptom.

**A crash the CI cannot describe will be diagnosed by guessing.** Two rounds
went to reading source because the job discarded the `.ips` report and the
`.xcresult` before anyone could look. It now keeps both on failure — and the
very first run that did named the faulting frame in one line
(`CloudContainer.swift:62`, `CKContainer.__allocating_init(identifier:)`),
after two rounds of reasoning had gotten it wrong. Collecting the evidence is
cheaper than being clever, and it belongs in every job that can crash a
process: Flasher, Lab, tvOS, and the iPhone / iPad / Mac targets.

### 2026-08-05 — The emsdk dist rebuild raced an ordinary push and silently threw its own work away

- **Symptom:** "Rebuild emulator dist (pinned emsdk)" ran green through every
  build step — `OK: canary-wap-audio (real Canary WAP acoustic core 2.4.6-wap
  @ 7365d1c)` — then failed at the very last step with
  `! [rejected] HEAD -> <branch> (fetch first)`. The rebuilt artifacts were
  committed on the runner (`10 files changed`) and then discarded with the
  workspace. The branch still carried the *older* dist, and nothing on the PR
  said so: the only red was a job named `rebuild`, long after the bytes it
  produced had ceased to exist.
- **Cause:** the workflow checks out the branch at dispatch time and pushes
  with no rebase and no retry. Dispatching it and then continuing to push to
  the same branch — a normal thing to do while a 5-minute emsdk build runs —
  guarantees a non-fast-forward. The build cost is paid in full and the result
  is dropped on the floor.
- **Fix (operator, until the workflow retries):** treat the dispatch as taking
  a lock on the branch. Push everything you have **first**, dispatch **second**,
  and don't push again until it lands. If it does get rejected, just
  re-dispatch after your push settles — the build is deterministic, so the
  second run reproduces the same bytes. Re-dispatching is also free when
  nothing changed: the workflow's `git status --porcelain` guard exits 0 with
  "nothing to push."
- **Then remember the second half, which is worse than it first looks:** when
  it *does* push, it pushes as `GITHUB_TOKEN`, and the bot commit does not
  merely land with zero checks — it can put the **whole PR's** workflow runs
  behind a manual **`action_required`** approval gate. Measured on #1479: the
  bot's push produced one `Firmware Build` run with
  `conclusion: action_required`, and the **next four ordinary pushes created no
  runs at all** — not firmware, not CodeQL, not the secret scan, not the lint
  jobs, every one of which has a broad trigger. `get_check_runs` answers
  `total_count: 0` and the combined status stays `pending` indefinitely.
  - **This does not clear itself, and pushing again does not clear it.** An
    ordinary push is the documented remedy for the plain recursion guard; it
    is *not* the remedy for the approval gate, and assuming it is costs a
    round of confused pushes. A human with write access must click **Approve
    and run** on the pending run in the Actions tab (API:
    `POST /repos/{owner}/{repo}/actions/runs/{run_id}/approve`, which is not
    in the GitHub MCP toolset — so an agent cannot self-serve this).
  - **Read `total_count: 0` as "gated", not "queued".** A pending state with
    zero runs looks exactly like CI being slow, so the natural response is to
    wait — and waiting is the one thing that never resolves it. If a
    `workflow_dispatch` you trigger yourself runs fine while PR-triggered runs
    stay empty, that asymmetry is the tell: Actions is healthy and the PR is
    gated.
- **Applies to:** any workflow that commits and pushes generated artifacts back
  to the branch under test — the dist rebuild today, and by the same shape any
  future "regenerate and commit" button. Two properties make it safe to run
  unattended: rebase-and-retry on rejection, so a race costs a retry rather
  than the whole build; and a loud failure when the push is dropped, because a
  silently-stale generated artifact is exactly the drift the byte-diff gates
  exist to catch.

### 2026-08-07 — fw-v2.4.6 shipped a C6 nightstand factory image 5 KB too big to boot, past three green gates

- **Symptom:** a Waveshare ESP32-C6-LCD-1.47 flashed with
  `canary-display-nightstand-c6-2.4.6-factory.bin` boot-looped from first
  power-on: `esp_image: Image length 1971152 doesn't fit in partition length
  1966080`, both OTA slots "not bootable", `No bootable app partitions in the
  partition table`. The desktop Flasher had just printed "Firmware write
  verified. Flashing is complete. ✓" — truthfully: every byte was written and
  read back exactly as published. The published bytes were the defect.
- **Cause:** the app outgrew its `min_spiffs.csv` 0x1E0000 (1,966,080-byte)
  A/B slot by 5,072 bytes, and each gate that should have said so had a hole
  the exact shape of this image. (1) PlatformIO's `checkprogsize` — the
  backstop the env comment leaned on since the 2026-07-25 lean-budget work —
  sums the **ELF's** flash sections; the flashed `.bin` adds the image header,
  segment padding, and the appended hash, so a build can pass `checkprogsize`
  while its `.bin` exceeds the slot. The ~11 KB margin the lean cuts left was
  exactly the kind this gap eats. (2) flavors.json's `size_guard` — the
  byte-accurate check that stats the real `.bin` — watched ONE bin per flavor,
  and canary-display's watched the S3 watch build against a 0x330000 slot.
  (3) `make_factory.py` read the app **offset** out of the partition table and
  never looked at the **size** sitting 4 bytes away, so it happily merged an
  app into a slot it had just parsed as too small.
- **Fix:** five layers, each byte-accurate. The 4 MB C6/C3 display boards get
  their own table (`partitions_display_4mb.csv`: the unused 128 KB spiffs
  folded into the slots — state is NVS-only — growing A/B to 0x1F0000, which
  fits 2.4.6 with ~60 KB spare). flavors.json's `size_guard` became
  `size_guards`, a LIST, so every env with its own slot budget gets its own
  stat-the-bin check (nightstand-c6 guarded at the new slot; nightlight-c3
  deliberately guarded at the OLD 0x1E0000 — see below). The RELEASE path
  measures the exact staged bytes it is about to sign
  (`check_slot_budget.py`, budgets single-sourced from those same
  size_guards entries) — a tag build is not the branch build, so the PR gate
  alone could not have protected a manual dispatch or an env PR CI never
  measured; fatal for the flagship canary/wap manifests, per-variant skip in
  the vision/sense/display loops. `make_factory.py` now refuses to merge an
  app bigger than the slot it parsed, so an unbootable factory image can
  never be published (build_flash_manifest.py degrades that to "unavailable
  in the flasher", per-variant). And PARTITIONS.md states the standing rule
  this incident bought.
- **The standing rule:** growing a partition table reaches only boards that
  get a USB factory flash. OTA ships app-only images into whatever table the
  board already carries — so the moment an image exceeds the OLD slot, every
  fielded old-table board is stranded (its OTA install fails, forever) until
  a human re-flashes it over USB. For the C6 that line was crossed AT 2.4.6
  itself: old-table nightstand-c6 boards cannot take 2.4.6+ over the air and
  need one USB re-flash to pick up the new table. The C3 nightlight has not
  crossed it, which is why its guard pins the old slot: crossing must be a
  red build a human overrides, not a side effect of link-time growth.
- **Applies to:** every gate that reasons about firmware size, forever. The
  number that matters is the size of the artifact a bootloader will actually
  measure — `stat` the `.bin`; never trust an ELF-derived proxy within ~20 KB
  of a boundary. And any tool that parses a partition table for an offset and
  ignores the size beside it is a tool that will eventually write a brick.

### 2026-08-13 — the first tvOS release ever: no registered Apple TV means no development profile, reported as an auth failure

- **Symptom:** the first real run of `tvos-release.yml` (gate finally open)
  failed at `xcodebuild … archive` in seconds with TWO errors that both point
  the wrong way: *"Authentication failed: Make sure a bearer token was
  provided…"* and *"No profiles for 'com.securacv.witnesswall' were found:
  Xcode couldn't find any tvOS App Development provisioning profiles."*
  Registering the bundle ID and creating the App Store Connect app record
  changed nothing — same failure, byte for byte.
- **What the errors are NOT:** the API key was fine. The decisive experiment
  was dispatching `ios-release.yml` build-only in the same hour — the iPhone
  archived and exported cleanly with the same `APPLE_*` secrets on the same
  runner image, so auth, key role, and Xcode were all healthy. Do that
  experiment FIRST next time a store pipeline fails at provisioning: the
  sibling pipeline is a free control group.
- **Cause:** under `CODE_SIGN_STYLE: Automatic`, `xcodebuild archive` signs
  with an "Apple Development" identity, and cloud-signing therefore has to
  mint a *tvOS App Development* provisioning profile — which requires at
  least one **registered Apple TV device** on the team. This team has
  iPhones registered (which is the only reason the iOS archive step ever
  worked) and no Apple TV, so Apple refuses the profile, and Xcode 26
  renders the refusal as the bearer-token error above.
- **The fix that does NOT work:** overriding `CODE_SIGN_IDENTITY="Apple
  Distribution"` on the archive command. Automatic signing rejects it by
  name — *"conflicting provisioning settings … automatically signed for
  development, but a conflicting code signing identity Apple Distribution
  has been manually specified"* — because automatic signing owns the
  identity choice and will not be argued with one setting at a time.
- **The fix:** store builds archive **unsigned**
  (`CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO`, passed by
  `tvos/scripts/release-tvos.sh` for every non-debugging export method), and
  `-exportArchive` signs from scratch with the App Store distribution
  profile — which needs no registered devices, and which the account
  demonstrably mints (the iPhone export does it on every release; export
  re-signs every archive anyway, so nothing store-bound ever shipped
  carrying archive-time signatures). The export pins
  `signingCertificate = Apple Distribution` like the iPhone's does, per (m)
  — doubly load-bearing here, since that export is now the only signing
  pass a store build gets. The debugging export keeps development signing
  end to end, because a development build is the one thing that genuinely
  needs it.
- **Why iOS was left alone:** its archive works today only because iPhones
  happen to be registered — the same latent fragility, one deregistration
  away. It was deliberately NOT switched in the same change: its archive
  carries the entitlements dance (`SECURACV_APP_ENTITLEMENTS`, Critical
  Alerts) that this fix was not tested against, and changing a shipping
  pipeline as a side effect of fixing a broken one is how (m) happened. If
  the iPhone ever fails at archive with this signature, this entry is the
  diagnosis and the tvOS script is the template.
- **Applies to:** any NEW Apple platform target this repo grows (visionOS,
  a Mac Catalyst split, …). The first release of a new platform runs on an
  account that has never registered a device of that platform — so archive
  distribution-signed from day one, and expect the first provisioning
  failure to blame authentication.

### 2026-08-13 (b) — the tvOS home-screen icon needs every layer at @2x, and the gate that should have said so had never actually run

- **Symptom:** the first tvOS publish attempt with working signing got a
  signed `.ipa` all the way to App Store Connect validation, which rejected
  it: *"Invalid Image Asset. The image asset 'App Icon' … is missing an
  image for the background layer with a scale value of '2'." (90709)* —
  minutes after a green build, in the last step before upload.
- **Cause, in two halves:**
  1. `make_app_icon.py` emitted every imagestack layer at @1x only. The
     top-shelf images already did @1x+@2x; the layered home-screen icon
     (400×240 base) needs the same per LAYER, and nothing in the repo knew.
  2. `check_app_icon.py` — whose whole job is naming this in CI before
     Apple names it at upload — had its per-layer size checks indented one
     level too deep, INSIDE the wrong-layer-order error branch. So the
     layer images were only checked when the catalog was already broken a
     different way. The gate existed, passed for months, and had never
     checked a single layer PNG.
- **Fix:** the generator takes scales per stack — home-screen `(1, 2)`,
  App Store 1280×768 `(1,)` per Apple's spec — and the checker requires
  every layer PNG at every scale AND the `Contents.json` scale declarations
  to match, with the loop de-indented so it actually runs. Verified by
  running the fixed checker against the old catalog (6 named failures) and
  the regenerated one (green).
- **Applies to:** every generated-asset gate. A checker that shares an
  error branch with another check is a checker that may never have run —
  when a gate is added, break the thing it guards ONCE and watch it go red
  (the same rule (x) states for lints). And upload-validation errors are
  the gate's requirements list: every 90xxx Apple has ever thrown at a
  target belongs in that target's preflight checker.

### 2026-08-13 (c) — the Flasher bakes its catalog in, and the release plan watched only where the code lives

- **Symptom:** firmware 2.4.9 (the first SIGNED release) shipped, the site's
  in-browser flasher picked it up on the next pages deploy — and the desktop
  Flasher kept installing 2.4.8, because its catalog is `include_str!`-baked
  at build time and the published 0.11.1 binary was built before 2.4.9
  existed. "Update everything" reported the Flasher `up_to_date` the whole
  time, truthfully by its own rules: the target watched `desktop/` and the
  catalog lives in `canary-local/devices/`.
- **Why it cost real time:** a user who flashed displays from the Mac app
  minutes after the firmware release got 2.4.8 — and 2.4.8 devices carry the
  all-zeros OTA key, which hard-disables OTA, so every one of them needs a
  USB re-flash that a current Flasher would have made unnecessary.
- **Fix:** the flasher target's `watch:` list now includes the exact files
  `build.rs` embeds (`flash.json`, `hatch.json`), so the next firmware
  release flips the Flasher to `needs_bump` in the plan summary instead of
  `up_to_date`. And 0.11.2 ships the 2.4.9 catalog.
- **Applies to:** every versioned target whose build EMBEDS files from
  outside its own tree. The watch list must cover what the build reads, not
  just where the code lives — `grep include_str!`/`cp` lines in the build
  script when adding a target, and add each embedded path to `watch:`.
  (The tvOS/iOS apps are safe today — their only cross-tree embeds are
  Swift sources listed in project.yml, inside watched paths.)

### 2026-08-20 — a non-blocking build matrix let products vanish from a release with only a ::warning

- **Symptom:** the firmware-release build matrix degrades most per-product
  steps (display SKUs, vision variants, the reach ports) to `::warning …
  absent from this release` on a failed compile — by design, so one broken
  SKU cannot sink the signed release around it. The unpriced half of that
  bargain: nothing ever compared release N+1's product set to release N's,
  so a board that shipped last month could silently drop out of
  `manifest-flash.json` and the first person to notice would be its owner,
  reflashing.
- **Fix:** `firmware/scripts/check_manifest_completeness.py` runs after the
  manifest build and BEFORE anything publishes: it diffs the fresh
  `manifest-flash.json` product ids against the previous stable release's
  (downloaded via `gh release download`), fails on any product that used to
  ship and is now missing, and prints the shipped/added/dropped table into
  the step summary. The `allow_dropped_products` workflow_dispatch input is
  the explicit "yes, ship without it" sign-off; dev-channel prereleases run
  the same diff in advisory mode. First release (no previous manifest)
  skips cleanly.
- **Applies to:** every release path built as a non-blocking matrix. A
  step that degrades a failure to a warning needs a paired gate that diffs
  the OUTPUT SET against the last shipped release — warnings scroll away,
  a missing product id in a set comparison does not. When adding such a
  gate, feed it a doctored manifest once and watch it go red (rule (x)).

### 2026-09-03 — the Flasher's build tool was resolved fresh on every release runner

- **Symptom:** `desktop/` had no committed `package-lock.json`. The Flasher
  release workflow ran `npm install`, so each run took whatever
  `@tauri-apps/cli@^2` resolved to that day: two builds of the same tag could
  bundle with different CLI versions, and a CLI regression would have arrived
  on the release path with no diff to point at. Because there was no
  lockfile, `npm audit` (audit.yml) and Dependabot both skipped `desktop/` —
  each said so in a comment. The Lab (`desktop-lab/`) already had its lockfile
  and `npm ci`; the Flasher was the odd one out.
- **Fix:** `desktop/package-lock.json` is committed, generated with
  `npm install --package-lock-only --ignore-scripts`. That form records every
  platform's optional `@tauri-apps/cli-*` binary (darwin arm64/x64, linux,
  win32), so a lockfile made on Linux installs on the macOS runners too.
  `desktop-flasher-release.yml` runs `npm ci` with the npm cache keyed on the
  lockfile, `audit.yml` audits it alongside canary-vision and desktop-lab, and
  dependabot.yml has an npm entry for `/desktop`. `desktop/` is already in the
  Flasher target's `watch:` list, so a Dependabot bump of the lockfile shows
  the Flasher as ahead in the release plan — the same way a
  `desktop/src-tauri/Cargo.lock` bump does today.
- **Applies to:** every Tauri target. "Pin-or-log every upstream ref" covers
  the tool that builds the bundle, not only what goes into it: a
  `package.json` with a caret range and no lockfile is an unpinned upstream
  ref on the release path. When adding an app target, check that its install
  step is `npm ci` against a committed lockfile, and that the lockfile is in
  audit.yml's matrix and paths and in dependabot.yml.

### 2026-09-04 — the vision model release signed whatever the CDN served

- **Symptom:** `vision-model-release.yml` fetched the source person-detection
  model from Seeed's CDN with a bare `curl`, compiled it, and signed the result
  with the project's Ed25519 OTA release key — so the bytes the CDN happened to
  serve on release day became a release-key-signed asset that the browser
  flasher's fail-closed signature check (`verifyPinnedModelAsset`) would then
  trust. The only checks on the input were structural (the TFL3 magic, an
  Ethos-U command-stream string, the input tensor shape), which any
  malicious-but-valid model passes. The compiler on the same path
  (`pip install ethos-u-vela`) was unpinned too.
- **Fix:** `MODEL_INT8_SHA256` sits next to `ZOO_BASE`/`MODEL_STEM` and is
  checked with `sha256sum` right after the download; the compiler is pinned
  (`VELA_VERSION`). The pin is REQUIRED: an empty value fails the run and
  prints the hash the CDN served, so pinning is a deliberate act with the
  bytes in hand, never an accident of what was up that day. Recompute both
  when bumping the model or the compiler, exactly as `ESPFLASH_VERSION` /
  `ESPFLASH_SHA256_*` prescribe for the flash engine. The first pin was
  taken exactly that way: a dispatched run on the fixing branch printed the
  served hash, and that hash went into the file with the run id beside it.
  Seeed publishes no digest of its own, so this is a first-use pin — the
  guarantee is that the bytes cannot change under us from here on, not that
  the first bytes were independently attested. Say which one you have.
- **Applies to:** every step between "download something" and "sign
  something" on any release path. A signature is a statement about bytes we
  chose; an unpinned download is bytes someone else chose. If an input comes
  from a third party, pin its hash (or verify a signature of theirs) before
  it reaches our key, and pin the tool that transforms it.

### 2026-09-04 — the signing jobs installed their Python toolchain unpinned

- **Symptom:** `firmware-release.yml` and `flasher-release.yml` ran
  `pip install --upgrade platformio cryptography` (plus `intelhex` and an
  `esptool>=4,<5` range) in the same job that writes the OTA release private
  key to disk and signs every fielded image. `--upgrade` guarantees a fresh,
  unreviewed PyPI resolution on every release, and installing a package runs
  its code on the runner holding the key. The 2026-09-03 lockfile lesson
  covered npm; the Python side of the same jobs was still floating.
- **Fix:** exact `==` pins on all four packages in both workflows, chosen to
  match what the unpinned install resolved to on the day, so the change is a
  freeze, not an upgrade. Bump them on purpose, together, when the toolchain
  needs to move.
- **Applies to:** every `pip install` in a job that touches a signing secret.
  A version range on a key-bearing runner is an unpinned upstream ref exactly
  like a caret in `package.json`. Dependabot does not see inline pins in
  workflow `run:` blocks, so a bump here is a deliberate maintainer action —
  which, on a signing path, is the point.

### 2026-09-08 — the display env list is derived, not typed: the two release paths read one file (follow-up to 2026-08-23)

- **Symptom:** the 2026-08-23 fix added the missing env to one workflow's
  list and left the mechanism in place — two hand-typed copies of the
  Canary Display release env list, one per release path, with a lint that
  could say "this name is not an env" but not "these two lists differ".
  The next board added to one and not the other would have dropped out of
  one button's release exactly as the AMOLED did, still behind a green run.
- **Cause:** the list lived in the workflows. `firmware/flavors.json`
  already carried `release_envs` and `firmware/scripts/flavor_envs.py`
  already printed it in the core-dir order the build step needs; the
  workflows just did not read it.
- **Fix:** each release workflow now has a "Resolve the canary-display
  release envs" step that runs `flavor_envs.py canary-display --release
  --json` and writes the list to `$GITHUB_OUTPUT`; the build step iterates
  it (`jq … @tsv` into a `while read` loop, the `core` word picking the
  `PLATFORMIO_CORE_DIR` exactly as the literal paths did), and
  firmware-release.yml's staging and signing loops read the same output.
  `flavor_envs.py --check-workflows` (lint.yml) now fails a release
  workflow that lacks the derivation or types a `pio run -e
  canary-display-<env>` back in. Three details that are load-bearing,
  each proved with a fake `pio` on a runner-less host — none of this has
  run on a real release yet, so the first tag after it lands deserves a
  look at the resolve step's log:
  - the matrix is captured as `MATRIX="$(…)"`, not inside `echo "…$(…)"` —
    a failing command substitution inside `echo` does not fail the step,
    and an empty list would let every display product drop out behind
    `::warning` lines; the build step also refuses an empty list outright;
  - the build command runs with `</dev/null`, or a tool that reads stdin
    eats the rest of the env list from the loop;
  - `flasher-release.yml` rebuilds a TAGGED tree, whose `flavors.json` may
    predate `release_envs` (and the tag may predate the script), so the
    tooling overlay copies both from the dispatch ref — the script in
    place, today's `flavors.json` beside the tag's (`/tmp/flavors.today.json`,
    read via `--flavors`), never over it. The list is today's; an env the
    tag's ini lacks fails its `pio run` and warns away, as the typed list
    used to.
  - **a checker that parses the workflow is a consumer of the list too.**
    `firmware/scripts/check_ota_channels.py` (Regression Guards) read the
    signing loop's header with a regex that only matched quoted literals;
    the first push with the `$(jq … "$DISPLAY_ENVS")` expansion in that
    header made every display flavor read as unpublished, and the gate went
    red on `main`'s own release list. It now reads the literals AND the
    derived envs through `flavor_envs.py` (the workflow's own resolver), and
    refuses to guess when the loop is not where it expects. Before you
    change how a workflow names its products, grep the scripts that read
    the workflow (`grep -rl firmware-release.yml scripts firmware/scripts`).
- **Applies to:** every list a workflow types that another file already
  owns. The flasher's factory-image product list (`build_flash_manifest.py`
  reads `flash.json`) already works this way; the firmware `flavors`
  matrix in `firmware.yml` does too (`fromJSON` over `flavors.json`). When
  a release step names more than one env, product or target by hand, the
  question is which file owns that list and why the step is not reading it.

### 2026-09-08 (b) — Four release buttons nobody had pressed in sixty days, and three of them were the master button in disguise

- **Symptom:** the Actions sidebar offered eight dispatch-only release
  launchers. Four had not run since July: `release-one-click.yml` (one run,
  2026-07-26, failed, never retried), `firmware-release-if-changed.yml` (one
  run, 2026-07-24), `mac-apps-release.yml` (five runs, the last 2026-07-25,
  every one build-only) and `desktop-mobile-release.yml` (one run,
  2026-07-24). None was dispatched by "Update everything";
  `docs/RELEASE_BUTTONS.md` described three of them, and each description
  ended in some form of "…but the master button already covers it".
- **Cause:** each was an earlier answer to the same question.
  `firmware-release-if-changed` was the first "release only if it moved"
  logic, for firmware alone — `release_plan.py` is that logic generalized to
  every target, and its docstring said so. `mac-apps-release` fanned out to
  the two desktop app workflows; `release-one-click` extended that fan-out to
  the firmware and the site, unconditionally. Once `release-targets.yml`,
  `only:` and `force:` existed, all three were one input combination of the
  master button, kept "for when you know exactly what you want" — and for
  sixty days nobody did, because the master button states what it is about to
  do before it does it. An unpressed launcher is not free: it is a second
  place every new target has to be wired (one-click and mac-apps both
  hard-coded the app workflow list, so a row added to the catalog was
  invisible to them), and a second set of preflights to keep in step
  (one-click's "you are about to overwrite a shipped release" warning existed
  nowhere else).
- **Fix:** the three redundant launchers are deleted. `docs/RELEASE_BUTTONS.md`
  maps each retired button to the surviving inputs — `only: firmware` for the
  firmware-only check; `force: flasher,lab` with `publish` unchecked for the
  build-only smoke run of both desktop apps (ticked, a real re-publish —
  and `force` names targets without narrowing the run, so "the two apps and
  nothing else" is two presses with `only:` set; a build-only run now skips
  the targets that have no smoke mode — firmware, the site — outright, where
  it used to fall back to their real inputs, and a typo'd target name fails
  the run instead of being ignored);
  `firmware-release.yml` dispatched directly with `channel: dev` for a
  dev-channel build, which was never a smoke run on any button. The one
  capability no survivor had — one-click's overwrite preflight — moved into
  the plan: a forced target whose version is already tagged now says so in
  its summary row (`release_plan.py`, two new unit tests), and the `force`
  input's help text says it takes comma-separated names, which the CLI
  always accepted — and, since review, tolerates the spaces a human types
  (`flasher, lab`): before that, the second token arrived as `" lab"`,
  matched nothing, and one app was forced while the other silently was not
  (`split_names`, two unit tests). `desktop-mobile-release.yml` is a different case — the
  Lab as a Tauri iOS shell is a capability no survivor has — and is handled
  in its own entry and its own commit, so that decision can be reversed on
  its own.
- **Rule:** a new thing to ship is a **row in `.github/release-targets.yml`**,
  never a new `workflow_dispatch` launcher. The per-target workflow keeps its
  build logic, signing and concurrency guard; the button, the summary and the
  catalog tests pick the row up with no YAML branch. If an input combination
  of the master button is awkward, improve the master button — do not fork it.
- **Applies to:** every future "just a button that dispatches X and Y" idea.
  Before adding one, write down which `only:` / `force:` / `publish` setting
  it equals. If you can, it already exists.

### 2026-09-08 (c) — The Lab's Tauri iOS shell had a release workflow and never a build

- **Symptom:** `desktop-mobile-release.yml` ("Mobile (iOS) build") sat in the
  Actions sidebar beside `ios-release.yml`, both gated on `ENABLE_IOS_BUILD`,
  both signing with the same Apple secrets — and only one of them had ever
  produced an `.ipa`. The Lab one had been dispatched once (2026-07-24, with
  the gate off, so it printed a notice and exited green) and never again.
- **Cause:** it was the CI half of `desktop-lab/MOBILE.md`, the plan to wrap
  the web Lab in a Tauri v2 mobile shell for iPad. The plan was scaffolded
  (`npm run ios:init` / `ios:build` scripts, the capability seam) and then the
  *living-with-it* iPhone / iPad app was built native instead
  (`docs/design/iphone_companion_app.md`, "Why native, not the scaffolded
  Tauri-mobile shell?"), because CoreBluetooth, Secure Enclave custody and
  background notifications are exactly what a WebView fights. Nothing marked
  the shell's workflow as superseded: `src-tauri/gen/apple` was never
  committed, `tauri.conf.json` has no iOS section, and the workflow was not
  in `release-targets.yml`, so the master button never planned it and the
  catalog tests never asked whether it worked. Unlike the three launchers in
  (b), this is not a duplicate of the master button — it is a capability no
  survivor has, which is why it is a separate entry and a separate commit.
- **Fix:** retired on its own, so the decision can be reversed on its own.
  `MOBILE.md` keeps the local recipe (which is where the shell was always
  going to be built first — it needs an Apple account no runner has) and now
  states the revive path: a per-target workflow running that recipe plus a
  row in `release-targets.yml` (version from `tauri.conf.json`, its own tag
  prefix, `gate_var: ENABLE_IOS_BUILD`), never a launcher. `ios-release.yml`,
  `ios/README.md`, `docs/tvos/AUTOPIPELINE.md` and the Lab's `Cargo.toml`
  comment no longer describe it as the reference Apple pipeline.
- **Applies to:** every scaffold that grows a release workflow before it has a
  build. A gated workflow that has only ever no-op'd verifies nothing
  (Principle 9), and one outside `release-targets.yml` is invisible to the
  only button that reports what it is doing. Either give the scaffold a
  catalog row and an ungated dev build the day it lands, or don't give it a
  workflow yet.

### 2026-09-08 (d) — an audit row asked to delete the integration's icon, and the "unused folder" was the one thing a green check was reading

- **Symptom:** Roadmap row 51 said the HACS mirror's
  `custom_components/securacv/brand/` was dead weight ("HACS does not read
  it") and asked for it to be deleted and the PNGs submitted to
  `home-assistant/brands`; the mirror's README had been rewritten on
  2026-09-02 to say the same. Both were wrong. The 2026-08-08 commit that
  added the folder ("satisfy the HACS brands check with in-repo assets") was
  right, and the docs pass that "corrected" it replaced a true statement
  with a plausible one.
- **Cause:** Two facts were asserted without reading the platform. Home
  Assistant 2026.3 added local brand images — the loader sets `has_branding`
  when a `brand` entry exists in the integration directory and serves
  `/api/brands/integration/<domain>/<image>` with local files ahead of the
  CDN (home-assistant/core#163960) — and HACS's `brands` validator looks for
  `brand/icon.png` in the repository tree before it consults `domains.json`.
  Deleting the folder would have removed a working icon from every 2026.3+
  install and turned the mirror's HACS validation red in the same PR. The
  tell was in plain sight: the mirror's `validate.yml` has never ignored the
  brands check, and it has been green since the folder arrived.
- **Fix:** The folder is carried, not mirror-only — the PNGs live in the
  monorepo's integration directory (moved from `brands/submission/`, same
  bytes as the mirror's), the mirror sync no longer excludes it, the mirror's
  sync check no longer skips it, and the monorepo's `validate.yml` dropped
  `ignore: brands`. The prose now says where the icon comes from and what
  older Home Assistant shows. `release.yml` keeps its `ignore: brands` until
  validate.yml has been seen green on `main` with the check enabled.
- **Applies to:** any "this file is unused, delete it" row about a
  distribution artifact. Before removing something a platform might read,
  find the platform's own lookup (the loader, the validator source) and ask
  which of the repository's green gates would go red — a check that passes
  today is evidence about what is being read today. A roadmap row is a claim
  to verify, not an instruction to execute, and a docs pass that reverses a
  commit's stated reason has to show why that reason was wrong.

### 2026-11-08 — a release that contains `TokenRedeemed` rows must also contain the `Unsealed` reader

- **Symptom (prevented, not paid):** the break-glass receipt chain gained a
  new outcome twice in a row — `TokenRedeemed` (#1936), then `Unsealed`
  (handoff sidecars). Every Rust reader parses each row strictly, so a
  reader one change behind fails the whole walk with `unknown variant`, and
  a `witnessd` of that era boots into safe mode.
- **Cause:** a new enum variant in a never-pruned, signed ledger is a
  format break for every older reader, not an additive field. A trailing
  optional field on `TokenRedeemed` would have avoided it, but only by
  decrypting before the burn, which #1936's burn-first rule forbids.
- **Fix:** a merge gate — the `Unsealed` reader merges before the first
  release tag that contains #1936 — and an upgrade order in the CHANGELOG,
  `spec/break_glass.md` and `docs/handoff_sidecars.md`: every reader before
  the first unseal recorded by the new build. `pre_d_reader_rejects_unsealed_rows`
  (`src/disclosure_tests.rs`) pins the break so the docs stay true.
- **Applies to:** any release that ships a new receipt outcome or ledger
  record variant: check that no release tag contains the writer without the
  reader, and say the upgrade order in the release notes.

### 2026-11-08 (b) — a parse error in Kernel::open is an exit, not safe mode; refusals belong after open

- **Symptom (prevented, not paid):** `Kernel::open` loaded the stored
  break-glass policy with `?`, so a policy row this build could not parse or
  validate (a corrupt row, or a field a newer release wrote) failed the open,
  and `witnessd` exited before its boot verification could enter safe mode.
  The read and verify API went down with it, on exactly the database an
  operator most needs to inspect. Separately, one stale approval file handed
  to `authorize` was stored on the signed receipt, and the verifier failed
  that receipt on every outcome, for good.
- **Cause:** a refusal placed at open time is an exit. Safe mode only exists
  after the kernel has opened, and the readers that should refuse (the
  verifier, the unseal gate) already did. On the approval side the writer
  stored evidence it had not counted, and the reader treated "not counted"
  as "forged".
- **Fix (PR M0, reader hardening):** the open records the load error and the
  policy stays unset; `Kernel::break_glass_policy_checked` refuses every
  break-glass action with it; the locked re-read in `policy set` still
  propagates, so an unreadable policy is never bootstrapped over; `doctor`
  prints `policy: UNREADABLE — …` and exits 1. Receipts record only the
  approvals over their own request hash, and the verifier skips an approval
  that does not count. Tests: `unreadable_policy_opens_and_refuses`,
  `unreadable_policy_is_never_bootstrapped_over`
  (`src/break_glass_reader_tests.rs`), `doctor_reports_unreadable_policy`
  (`tests/break_glass_unreadable_policy.rs`).
- **Applies to:** any stored configuration a newer release may write (the
  custody epoch's policy fields first): the refusing reader must ship in a
  release before the writer, and it must refuse after open, into safe mode,
  never at open.
