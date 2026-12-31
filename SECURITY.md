# Security Policy

This file is the **security policy and vulnerability-reporting** entry point.
The long-form security documents live under [`docs/security/`](docs/security/):

| Document | Purpose |
|----------|---------|
| [`docs/security/SECURITY_MODEL.md`](docs/security/SECURITY_MODEL.md) | User-facing security guarantees (included in every evidence export) |
| [`docs/security/THREAT_MODEL.md`](docs/security/THREAT_MODEL.md) | The Ten Security Principles + implementation review checklist |
| [`docs/security/SECURITY-AUDIT.md`](docs/security/SECURITY-AUDIT.md) | Historical security-audit reports |
| [`spec/threat_model.md`](spec/threat_model.md) | Canonical protocol-level threat model |

This project treats the following as adversarial by default:

- Future maintainers
- Feature creep
- Accidental optimization
- Metadata correlation
- Retroactive reinterpretation of data

## Reporting issues

If you discover a way to violate an invariant, bypass an enforcement point,
or extract information the system claims is impossible to obtain:

**That is a security issue.**

### If it is exploitable against a device someone is relying on — report it privately

Use one of these, **not** a public issue:

- **[GitHub private vulnerability reporting](https://github.com/kmay89/securaCV/security/advisories/new)** — preferred; it gives us a private fork to fix in and issues the CVE if one is warranted.
- **errerlabs@gmail.com** — if you'd rather not use GitHub. Put `security` in the subject. We don't publish a PGP key today; if you need an encrypted channel, say so in a first mail with no details in it and we'll arrange one.

A public issue is a disclosure. For anything a stranger could turn around and
use against a live Canary — key extraction, an auth bypass, a way to forge a
record that verifies — filing publicly hands it to them before there is a fix.
That matters more here than in most projects: the people this system is
designed to protect are, by construction, people someone is actively trying to
watch. **Please don't do the disclosure for them.**

Everything else — a hardening idea, a doc that overstates a guarantee, a lint
that should exist, a finding against a device only you own — is welcome in the
open, and the structured form is the best place for it:

- [Security Report form](.github/ISSUE_TEMPLATE/security_report.yml)

Either way, please include:
- A minimal reproduction
- The invariant you believe is violated
- Whether the failure is compile-time or runtime

### What to expect back

This is a small project, so these are honest commitments rather than
enterprise-grade ones:

| | |
|---|---|
| **First human response** | Within 5 days. If you haven't heard anything in 10, assume the mail went astray and ping the other channel. |
| **Assessment and a plan** | Within 14 days of that first response — including "we don't consider this a vulnerability, and here's why," which you're free to disagree with publicly. |
| **Fix or a written reason it isn't fixed** | 90 days for anything exploitable. If we need longer we will say so and why, before the 90 days are up, not after. |
| **Disclosure** | Whenever you like after 90 days, with or without our agreement. Report first, coordinate if you can, but the clock is yours to run out — we would rather be embarrassed on schedule than have a real hole sit quiet. |
| **Credit** | Named in the advisory and the release notes, unless you'd rather not be. |

There is no bug bounty. We can't afford one, and saying so plainly beats
implying one exists.

### Safe harbor

If you are researching in good faith under this policy, we will not pursue or
support legal action against you, and we will say so on the record if someone
else does. Good faith means: work against **your own devices**, don't access
or exfiltrate anyone else's data, don't degrade a service anyone is depending
on, and give us the reporting window above before going public.

If a live-device test would put someone else's evidence or safety at risk,
stop and describe the attack instead — a written explanation of a plausible
break is worth more to us than a demonstration that cost somebody their
recording.

### Testing scope and rules of engagement

For structured security testing — what's in scope, what a tester is handed,
what is explicitly out of bounds, and what counts as a finding —
see [`docs/security/PENTEST_SCOPE.md`](docs/security/PENTEST_SCOPE.md).

### The website is in scope too

`securacv.com` names this file as its policy
(`/.well-known/security.txt`), because the website's own repository is not
public and a policy nobody can open is not a policy. Report a website issue
through the same two private channels above. The site is static — no
accounts, no credentials, no server-side code — so the interesting surface is
content injection, its Content Security Policy and its response headers; the
same applies to the in-browser Lab this repository publishes on GitHub Pages
(`canary-local/`).

## Supported versions

Only the newest release of each train receives security fixes. There are no
maintenance branches and no backports: a fix ships as the next release of the
train it is in, and every earlier release of that train stops being supported
when it does. That is what the release tooling does, stated plainly; it is not
a long-term-support promise, and there is no end-of-life date to wait for
other than "a newer release exists". A dev or rc prerelease is never a
supported version. The fix window for anything exploitable is the one under
[What to expect back](#what-to-expect-back).

| Train (its tags) | Supported | How a fix reaches you |
|---|---|---|
| **Canary firmware**, every product (`fw-v*`) | The newest stable release | Signed OTA. Every Canary checks once a day; you install from Home Assistant's Firmware update entity or the device's own dashboard, or the daily check installs it when Auto Update is on (both flashers ask at flash time, on by default; the engine's own default is off). A Canary with Auto Update off stays where it is until you install. Either flasher also puts the newest release on a board over USB. |
| **Kernel, Home Assistant app (add-on) and integration**, one shared version | The newest version | The app: a new image version, which the Supervisor offers as an update. The integration: a release of the [HACS mirror](https://github.com/kmay89/securacv-homeassistant), which HACS offers. The kernel has no release of its own yet ([why](docs/RELEASE_BUTTONS.md#the-kernel-not-released-yet)); it reaches you inside the app image, or as a build from `main`. |
| **SecuraCV Flasher** (`flasher-v*`) | The newest release | The app's own updater offers it; or download it from the repository's Releases. |
| **SecuraCV Lab** (`app-v*`) | The newest release | The app checks at launch and every few hours, shows what changed, and installs only after you say yes. |
| **iPhone, iPad and Apple Watch app** (`ios-v*`) | The newest build | Through Apple: TestFlight or the App Store, whichever you installed it from. |
| **Witness Wall for Apple TV** (`tvos-v*`) | The newest build | Through Apple, the same way, once a build is in the store ([`tvos/README.md`](tvos/README.md) says where that stands). |

How each train is cut, and what stops a release, is
[`docs/RELEASE_BUTTONS.md`](docs/RELEASE_BUTTONS.md).

## Known dependency advisories

Transitive dependencies occasionally carry published advisories that are
reachable in the crate but **not in any path securaCV actually executes**.
These are tracked here rather than silently dismissed, so an auditor can
verify the reasoning. Each entry records why securaCV is not exposed and
either the fix applied or why a bump is not yet possible.

> Verification done with the live crates.io index on 2026-05-29. All five
> open Dependabot alerts were transitive and are now **resolved** by the two
> dependency migrations recorded below.

### Group 1 — `rustls-webpki 0.102.8` (1 High, 1 Moderate, 2 Low) — RESOLVED

Four alerts, all on the same crate version: `rustls-webpki 0.102.8`, pulled
transitively by `rumqttc 0.25.1` (the MQTT-over-TLS client). A second copy,
`rustls-webpki 0.103.13` (via `rustls 0.23`), was already on the patched line.

- **High** — DoS via panic on a malformed CRL `BIT STRING`. `bit_string_flags()`
  in `der.rs` underflows on content `[0x00]`, reachable through
  `BorrowedCertRevocationList::from_der()`.
- **Moderate** — `GHSA-pwjx-qhcg-rvj4`: CRLs not considered authoritative by
  distribution point due to faulty matching logic.
- **Low** — name constraints for URI names were incorrectly accepted.
- **Low** — name constraints were accepted for certificates asserting a
  wildcard name.

**Why securaCV was not exposed:** every one of these lives in CRL-revocation
or name-constraint code. The CRL paths run only when an application opts in by
passing `RevocationOptions` to `verify_for_usage()`; the name-constraint paths
run only *after* signature verification and require a misissued certificate
from a trusted CA. securaCV used none of this — there is no `RevocationOptions`,
`CertRevocationList`, or direct `webpki` use anywhere in `src/`, and the MQTT
client performs standard server-certificate verification only.

**Fix applied:** there is no fixed `0.102.x` release and `rumqttc 0.25.1` (the
last release of that crate) hard-pins `rustls-webpki = "0.102"`, so the only
way to drop the vulnerable copy was to move off `rumqttc 0.25`. Migrated to its
maintained successor, **`rumqttc-next 0.33`** (re-exports `rumqttc-v5-next`),
which depends on the patched `rustls-webpki 0.103.13`. `rustls-webpki 0.102.8`
is now absent from `Cargo.lock` entirely. We were already on rumqttc's v5 API,
so this was a v5→v5 port (namespace, `MqttOptions::new`/`Broker`,
`set_keep_alive(u16)`, `ClientBuilder`, `Transport::Tls`). Build-verified with
`cargo check` across the default bins, the `adapter_host` feature set, and
`pqc-tls`.

### Group 2 — `time` stack exhaustion (Moderate) — RESOLVED

- **Bug:** parsing attacker-controlled input with the RFC 2822 format can
  exhaust the stack via deeply nested, deprecated format features. Fixed in
  `time 0.3.47`.
- **Where it came from:** `time` is a **build-time dependency only**. It was
  pulled by `liquid` (a templating engine), which is itself a
  `[build-dependencies]` of `tract-linalg` — the codegen step of the
  `tract-onnx` inference engine, behind the optional, non-default
  `backend-tract` feature.
- **Why securaCV was never exposed:** `time` never shipped in any runtime
  binary — it ran only during compilation of `tract-linalg`'s build script,
  which parses no untrusted input. (The runtime code in `src/` uses only
  `std::time`, never the `time` crate.)
- **Fix applied:** bumped `tract-onnx` `0.21 → 0.22` (stable `0.22.1`), which
  drops the old `time < 0.3.42` ceiling and lets `time` resolve to `0.3.47`.
  Verified with `cargo check --tests --features backend-tract` — the
  `backend-tract` detector (`src/detect/backends/tract.rs`) compiles unchanged
  against the new major version.

### Group 3 — `rsa 0.9.10` (RUSTSEC-2023-0071, Medium) — NOT REACHABLE, IGNORED

- **Bug:** the Marvin Attack. `rsa`'s private-key operations are not
  constant-time, so an attacker who can submit ciphertexts and measure how
  long the victim takes to process them can recover the RSA **private key**.
  CVSS 5.9 (medium).
- **Where it comes from:** exactly one crate — `c2pa`, the Content
  Credentials SDK behind the optional, non-default `c2pa-export` feature.
  Through 0.90.x (0.90.3 when this analysis was written) `c2pa` required
  `rsa ^0.9.10` itself, as a **non-optional** dependency. From 0.91.0 its
  crypto lives in a crate of its own, `c2pa_raw_crypto` (0.1.2 in
  `Cargo.lock`), whose `rust_native_crypto` feature requires `rsa ^0.9.10`;
  that feature is the pure-Rust backend `c2pa-export` selects, and the only
  other backend `c2pa` offers is OpenSSL's. Either way `rsa` is there so
  `c2pa` can *verify* manifests signed with RSA-PSS by other producers, and
  no feature flag of ours drops it from `Cargo.lock`.
- **Why securaCV is not exposed:** the attack recovers an RSA private key by
  timing repeated private-key operations, and **securaCV holds no RSA private
  key at all.** The C2PA credential chain is Ed25519 end to end — the CA and
  the signing leaf are `PKCS_ED25519` certificates derived from the device
  seed, and every manifest is signed with `SigningAlg::Ed25519`
  (`src/c2pa_export.rs`). The only way `rsa` code can run is verifying a
  third-party RSA-signed manifest, which is a *public*-key operation: there
  is no secret in the process for a timing sidechannel to leak. On top of
  that, `c2pa` is compiled in only when someone opts into `c2pa-export`; it
  is not in the default feature set.
- **Fix not yet possible:** there is no fixed release on the `0.9` line. The
  constant-time rewrite lands in `rsa 0.10` (still a release candidate when
  this analysis was written, and at `0.10.0-rc.18` when `c2pa` 0.91.0 was
  taken), and `c2pa_raw_crypto` 0.1.2, which `c2pa` 0.91.0 requires, still
  asks for `rsa ^0.9.10`. Nothing we can bump changes the resolved version.
  The real fix is upstream: `c2pa`'s crypto crate adopting `rsa 0.10` once
  it ships stable.
- **What we did instead:** the advisory is ignored explicitly and in the open,
  in [`.cargo/audit.toml`](.cargo/audit.toml), with this analysis as its
  justification. It is an entry with a name on it, not a silenced gate —
  **delete it the moment `c2pa` ships a release that resolves `rsa` past the
  advisory.** Everything else `cargo audit` reports stays fatal.

### Group 4 — `zip` extraction (RUSTSEC-2026-0367, -0368, -0369, -0429) — FIXED everywhere

- **Bug:** three advisories published 2026-10 against every `zip` release
  before 9.0.0, all in extraction: `ZipArchive::extract` creates symbolic
  links whose targets lie outside the destination (0368), `extract()` applies
  Unix permissions through symlinks without confining the target (0369), and
  extraction keeps SUID/SGID bits (0367). Each needs an attacker-made archive
  that the program then extracts.
- **The kernel's `Cargo.lock`: fixed.** `zip` came from `c2pa` (the optional
  `c2pa-export` feature) at 8.6.0. `c2pa` 0.91.3 requires `zip ^9.0.4`, so
  the lockfile took `c2pa` 0.91.3 and `zip` 9.0.5 (#1802); it now carries
  `c2pa` 0.91.6, whose `c2pa_raw_crypto` 0.2 moves to `elliptic-curve` 0.14
  and so takes the unfixable `crypto-bigint` 0.5 line off the tree
  (RUSTSEC-2026-0387, the 2026-10-26 audit). `c2pa` 0.91.x declares
  Rust 1.96; CI builds on current stable.
- **The Flasher's and the Lab's `Cargo.lock`
  (`desktop/src-tauri`, `desktop-lab/src-tauri`): not reachable.** `zip`
  4.6.1 comes from exactly one crate, `tauri-plugin-updater`, as an optional,
  **Windows-only** dependency of its `zip` feature. Its one use is
  `extract_zip()`, which unpacks a Windows update archive into a fresh
  temporary directory to find the `.exe` or `.msi` inside. Both apps reach it
  only through `Update::download()` followed by `Update::install()` on the
  bytes `download()` returned (`desktop/src-tauri/src/lib.rs`
  `install_update`, `desktop-lab/src-tauri/src/self_update.rs`), and
  `download()` refuses any archive whose minisign signature does not verify
  against the public key pinned in each app's `tauri.conf.json` before it
  returns a byte. No webview grant reaches the updater (both capability files
  say so). So the archive `zip` opens is one we signed: an attacker who could
  make it would hold the release signing key, and with that key could ship any
  installer at all, which the extraction flaws add nothing to. On macOS and
  Linux the crate is not compiled in.
- **Fixed for the desktop apps on 2026-11-02.** `tauri-plugin-updater`
  2.14.1 requires `zip ^9`, so both lockfiles took the updater bump and `zip`
  9.2.2 (`cargo update -p tauri-plugin-updater` in each crate; the crate
  requirement `tauri-plugin-updater = "2"` was already loose enough). That
  also clears RUSTSEC-2026-0429 (7.5 high, published 2026-10-22: `extract`
  aborts the process on a symlink entry with a large declared size — the same
  signed-archive-only path as the three above), which the 2026-11-02
  scheduled audit was the first to fail on, since it was never on the ignore
  list. The three ignore entries are gone from
  [`.cargo/audit.toml`](.cargo/audit.toml); every lockfile's audit now reads
  only the Group 3 entry. The reachability analysis above is kept as the
  record of why the ignore was sound while it stood.

### Status

The five alerts in Groups 1 and 2 are resolved by dependency migrations (no
securaCV code was ever on a reachable path). Both vulnerable crate versions —
`rustls-webpki 0.102.8` and `time 0.3.41` — are absent from `Cargo.lock`.
Group 3 has no reachable fix and is ignored under the reasoning recorded
above. Group 4 is fixed by bumps in every lockfile that carried `zip`, and its
ignore entries are gone. This section is retained as an audit record; remove entries once the
corresponding Dependabot alerts are closed, or — for Group 3 — once an
upstream fix lets the ignore go.

### Group 5 — SQLite WAL page-size read (RUSTSEC-2026-0459 and RUSTSEC-2026-0502, Medium) — FIXED in kernel 0.9.1 (`rusqlite` 0.43)

- **Bug:** CVE-2026-119375. SQLite before 3.54.0 can return uninitialized
  page-cache memory when a process opens a database together with a sibling
  `-wal` file whose page size differs from the database's. A crafted pair of
  files makes ordinary queries return stale bytes from the process's memory.
  The vector is local and the victim has to open the files. CVSS 4.0: 6.8.
- **Where it came from:** `rusqlite`'s `bundled-sqlcipher` feature, which
  the kernel needs for its encrypted database. Through kernel 0.9.0,
  `libsqlite3-sys` 0.39.1 built SQLCipher from `sqlcipher-src`, pinned to
  `=419.0.6`, which carries SQLite 3.53.4. The plain bundled SQLite in the
  same release was 3.54.1 and fixed; the SQLCipher build was not.
- **What `cargo audit` shows, and what it does not:** two advisories carry
  this bug. RUSTSEC-2026-0459 is keyed on `libsqlite3-sys`
  (`patched >= 0.39.0`), so it has passed since the `rusqlite` 0.41 upgrade.
  That pass says the crate version is new enough. It does not say this build
  is fixed, and it is not. RUSTSEC-2026-0502 (published 2026-10-30) is keyed
  on `sqlcipher-src` itself (`patched >= 420.0.0`) and named that build:
  `cargo audit` reported one vulnerability for the root `Cargo.lock`
  (`sqlcipher-src` 419.0.6; run 2026-11-15) and the Dependency Audit was red.
  It was never on the ignore list, because a fix could be reached.
- **Exposure:** only a process that opens a database, with its `-wal`, that a
  less trusted party could have written. `witnessd` and the bridges open
  their own database in their own data directory; whoever can plant a `-wal`
  there can already rewrite the log's files. The verifier and export
  commands (`log_verify`, `export_verify`, `court_export`, `log_anchor`,
  `break_glass`) open the database they are pointed at and hold key material
  while they do, so the exposed case is running one of them on a database
  directory received from someone else. On a kernel older than 0.9.1,
  check received evidence as an envelope (`envelope_verify`, the offline
  viewer), which reads JSON and never opens SQLite, and do not open a
  received database that arrives with a `-wal` file beside it.
- **Fix, taken in kernel 0.9.1:** `rusqlite` 0.43 with `libsqlite3-sys`
  0.40.0, which pins `sqlcipher-src` `=420.0.0` (SQLCipher 4.20.0 on SQLite
  3.54.1). `libsqlite3-sys` 0.39.x pinned `=419.0.6` exactly, which is why
  nothing short of the `rusqlite` bump could select the fixed source. The
  kernel's tests, `cargo clippy` and the `--no-default-features` tests pass
  on the new build, and `cargo audit` no longer reports either advisory for
  the root `Cargo.lock`. A binary built from 0.9.0 or earlier still carries
  the old SQLCipher: update it.

- **Standing tests:** `tests::linked_sqlite_is_at_least_3_54_0` in
  `src/lib.rs` asks the linked library for its version and fails below
  3.54.0, and `tests::kernel_database_cipher_settings_are_pinned` pins the
  cipher settings SQLCipher reports for a new kernel database. What no
  pragma reports (the salt header, the key and IV sizes) is not pinned, and
  no standing test opens a file written by another SQLCipher version; that
  was checked once by hand on 2026-11-15 with the conformance fixture, in
  both directions.

### Group 6 — `quinn-udp` receive loop (RUSTSEC-2026-0538) — RESOLVED

- **Advisory:** RUSTSEC-2026-0538, "Receive loop can spin after a truncated
  datagram", against `quinn-udp` 0.5.15; patched in 0.5.16. Nothing beyond
  that title is described here.
- **Where it came from:** the lockfiles of the Flasher
  (`desktop/src-tauri`), the Lab app (`desktop-lab/src-tauri`) and the flash
  engine (`desktop/flash-engine`). `quinn-udp` sits under `quinn` 0.11.11,
  an optional dependency of `reqwest` 0.12.28 that only `reqwest`'s `http3`
  feature (its HTTP/3 client over QUIC) turns on. `reqwest` 0.12.28 is
  reached from `flash-engine` and, in the two apps, also from the app crate
  itself (`securacv-flasher` in `desktop/src-tauri`, `securacv-lab` in
  `desktop-lab/src-tauri`). `tauri` 2.12.5 and `tauri-plugin-updater`
  2.14.1 depend on `reqwest` 0.13.4 instead, which has no `quinn` edge in
  these lockfiles.
- **Compiled in? No.** No crate in the three graphs turns on `http3`; the
  lockfiles list `quinn` because `reqwest`'s `__rustls-ring` feature names
  `quinn?/ring`, a reference that does not enable the dependency.
  `cargo tree --locked --target all -i quinn-udp` prints nothing in each of
  the three crates, with default features and with `--all-features`
  (2026-11-15). The audit reads the lockfile, so it failed all the same.
- **Fix:** `quinn-udp` 0.5.16 in all three lockfiles. Only that package
  entry (version and checksum) changed; each lockfile passes
  `cargo metadata --locked`.

### Group 7 — ML-DSA and ML-KEM in the PQClean bindings (RUSTSEC-2026-0586 and RUSTSEC-2026-0585) — FIXED by moving to `ml-dsa` and `ml-kem`

- **Bug:** two advisories published 2026-11-20 against the crates behind the
  optional `pqc-signatures` and `pqc-vault` features, neither with a fixed
  release.
  - RUSTSEC-2026-0586, `pqcrypto-mldsa` 0.1.2: built with its default `avx2`
    feature and run on an x86_64 CPU with AVX2, it verifies with PQClean's
    AVX2 code, which does not check that the infinity norm of the response z
    is below `gamma1 - beta` (FIPS 204, Algorithm 8, line 13) and mishandles
    a `UseHint` boundary case. It accepts signatures a conforming verifier
    rejects and rejects one class of valid signatures. Making an accepted
    out-of-bound signature takes the private key.
  - RUSTSEC-2026-0585, `pqcrypto-mlkem` 0.1.1: neither input check of
    FIPS 203 is made. Encapsulation takes an encapsulation key with a
    coefficient not reduced mod q (section 7.2), and decapsulation takes a
    decapsulation key whose stored hash or embedded encapsulation key was
    altered (section 7.3). The advisory says no key material is disclosed.
- **Where it came from:** both were direct dependencies and both wrap
  PQClean, which is archived; the crates are unmaintained (RUSTSEC-2026-0166
  and -0161, with `pqcrypto-traits` -0162 and `pqcrypto-internals` -0163).
  The kernel took `pqcrypto-mldsa` with its default features, so `avx2` was
  on. Neither feature is in the default build and no Dockerfile or release
  workflow in this repository enables one, so a binary has them only if its
  builder asked for them.
- **Exposure, signatures:** this one was on a path the kernel ran. A kernel
  or verifier binary built with `pqc-signatures`, through kernel 0.9.3, on an
  x86_64 CPU with AVX2 checked every ML-DSA-44 signature with the affected
  verifier. What that allows is narrower than a forgery. Nobody without the
  device's ML-DSA private key can make a signature that verifier accepts and
  a conforming one rejects, and the key's holder can sign validly anyway.
  Ed25519 is required on every entry in both verification modes, so no entry
  ever rested on ML-DSA alone. What is left is a verdict that depends on the
  machine: an entry the key's holder signed out of bounds passes strict mode
  on an AVX2 verifier and fails on a conforming one, and a valid signature of
  the boundary class fails only on the AVX2 verifier. The advisory limits the
  defect to that code path; PQClean's portable verifier gave the expected
  verdict on all 180 Wycheproof ML-DSA-44 cases when run here (2026-11-21).
- **Exposure, vault:** the only ML-KEM keys the vault handles are its own,
  read from `kem-mlkem768.key` in its own directory; it takes no
  encapsulation or decapsulation key from anyone else. Whoever can write that
  file can replace the keypair outright, which neither check would stop, and
  a key PQClean generated passes both. The missing checks never changed what
  a vault sealed or opened.
- **Fix:** a migration, not an ignore; nothing was added to
  [`.cargo/audit.toml`](.cargo/audit.toml). `pqc-signatures` builds on
  `ml-dsa` 0.1.2 and `pqc-vault` on `ml-kem` 0.3.4 (RustCrypto, pure Rust),
  and the four `pqcrypto-*` crates are absent from `Cargo.lock`. `ml-dsa`
  refuses an out-of-bound response when it decodes a signature. `ml-kem`
  makes both input checks when it imports a key, which the vault does when it
  loads its key file, before anything is sealed to the key or opened with
  it. No stored format changed. A binary built with `pqc-signatures` from
  0.9.3 or earlier still carries the AVX2 verifier: rebuild it.
- **What this does not claim:** neither `ml-dsa` nor `ml-kem` has had an
  independent audit (their READMEs say so), and both read the stored private
  keys, which are expanded encodings and not seeds, through imports they mark
  deprecated ([`docs/pqc_mode.md`](docs/pqc_mode.md)). Both features stay
  experimental.
- **Standing tests:** [`tests/fixtures/pqcrypto_kat/`](tests/fixtures/pqcrypto_kat/README.md)
  holds a keypair, signatures, a signed envelope, a vault key file and sealed
  envelopes written by the kernel while it linked the PQClean crates;
  `pqcrypto_kat` in `src/crypto/signatures.rs` and `src/vault/crypto.rs`, and
  `tests/pqcrypto_kat_fixtures.rs`, hold the current implementation to them.
  `mldsa44_checks` requires four Wycheproof infinity-norm cases
  ([`tests/fixtures/wycheproof/`](tests/fixtures/wycheproof/README.md)) and a
  response coefficient set to each side of the bound to be refused when the
  signature is decoded, and a Wycheproof `UseHint` boundary case to verify.
  `mlkem768_checks` requires a key file with a coefficient of q or more, an
  altered hash or an altered embedded encapsulation key to be refused by
  `KemKeypair::from_bytes` and by `FilesystemVaultStore::new`. The other
  direction (what the new code writes, read by PQClean) was run once before
  the crates were removed and is recorded in the fixture README; it is not a
  standing test, because the old implementation is no longer a dependency.

### Group 8 — the desktop apps' lockfiles: `tokio` and `event-listener` (RUSTSEC-2026-0386, -0221) FIXED by bumps; `glib` (RUSTSEC-2024-0429) FIXED by the Tauri 2.13 lockfiles

- **What the audit said.** `cargo audit` files all three under *unsound*, a
  warning: it prints them and exits 0, so `audit.yml` stayed green over them.
  They were found on 2026-11-21 by reading each lockfile's audit, not its
  exit code. Nothing beyond the advisories' titles is described here.
  - RUSTSEC-2026-0386, `tokio` 1.53.1: "`AsyncFd::new` and related
    constructors violate I/O safety"; patched in 1.53.3. In the Flasher's
    lockfile (`desktop/src-tauri`) and the flash engine's
    (`desktop/flash-engine`).
  - RUSTSEC-2026-0221, `event-listener` 5.4.1: "allows `!Send` tags to cross
    thread boundaries via `StackSlot`"; patched in 5.4.2. In the Flasher's
    lockfile and the Lab app's (`desktop-lab/src-tauri`).
  - RUSTSEC-2024-0429, `glib` 0.18.5: "Unsoundness in `Iterator` and
    `DoubleEndedIterator` impls for `glib::VariantStrIter`"; patched in
    0.20.0. In both apps' lockfiles.
  - Two yanked versions: `chacha20` 0.10.1 in all three lockfiles and
    `async-executor` 1.14.0 in both apps'.
- **Fixed by bumps:** `tokio` 1.54.1, `event-listener` 5.4.2, `chacha20`
  0.10.2 and `async-executor` 1.14.1. Only those package entries changed
  (version and checksum, and `event-listener` no longer lists
  `concurrent-queue`); no manifest changed, and each lockfile passes
  `cargo metadata --locked`. Whether either unsound API was on a path the
  apps ran was not analyzed: the fixed releases were one lockfile bump away.
- **`glib`: fixed on 2026-12-04, when both lockfiles took Tauri 2.13.**
  Until then `glib` 0.18.5 was required by `gtk` 0.18.2, the GTK 3 bindings,
  and `gtk` 0.18 was what every release of `tauri`, `tao`, `wry`,
  `webkit2gtk` and `muda` built its Linux windows on (their manifests on
  crates.io, 2026-11-21). `tauri` 2.13.0, with `tao` 0.38.0, `wry` 0.58.2
  and `muda` 0.22.1, is the first line that requires `gtk` 0.19, and
  `tauri-plugin-dialog` 2.9.0 requires that line, so the lockfile bump that
  took the plugin took all of it: `gtk` 0.19.0, `webkit2gtk` 3.1.0 and
  `glib` 0.22.11 in both apps' lockfiles (the Flasher's in #2033). `cargo
  audit` no longer prints the advisory for either. It was compiled into the
  Linux builds only: the macOS and Windows apps have no GTK.
- **Was it reachable while it was there? No.** The advisory names one
  iterator type, which `Variant::array_iter_str` returns. Of the 605
  registry packages then in the Flasher's graph and the 552 in the Lab
  app's, the only one whose source named `VariantStrIter` or
  `array_iter_str` was `glib` itself (2026-11-21: `grep -rlE
  'VariantStrIter|array_iter_str'` over every package directory `cargo
  metadata --locked` resolved for each app), and neither app's own source
  uses `glib`.
- **No ignore entry, then or now.** [`.cargo/audit.toml`](.cargo/audit.toml)'s
  list is for an advisory that fails the gate, and this one warned.
  Dependabot's security update for it failed on every run while the newest
  `glib` it could resolve was 0.18.5. With 0.22.11 in both lockfiles its
  alert has nothing left to point at; whether GitHub has closed it is for
  someone with access to the repository's alerts to see.
- **Still printed.** The same audits list unmaintained crates in the
  transitive long tail. [`deny.toml`](deny.toml) states the policy for those:
  an error when the workspace depends on one directly, a warning otherwise.

### Group 9 — `curve25519-dalek` AVX-512 scalar multiplication (RUSTSEC-2026-0620) — FIXED by bumps in every lockfile

- **What the audit said.** RUSTSEC-2026-0620, published 2026-11-29 for
  x86_64: "Scalar Multiplication Arithmetic Bug in AVX-512 Backend", every
  `curve25519-dalek` from 1.1.0 through 5.0.0, patched in 5.1.0. It is filed
  as a vulnerability, so `cargo audit` exits non-zero: the weekly
  `audit.yml` run on main failed on 2026-11-30 (on this one and on the two
  advisories #2017 then patched), and a pull request that touches a
  lockfile runs the same audit over all seven.
- **Where it was.** 5.0.0 in six lockfiles, under `ed25519-dalek` 3.0.0 in
  each: the kernel's, the Flasher's (`desktop/src-tauri`), the Lab app's
  (`desktop-lab/src-tauri`), the flash engine's (`desktop/flash-engine`),
  the Witness Wall core's (`tvos/witness-core`) and the household checker's
  (`household`). The kernel's lockfile also held 4.1.3, under
  `ed25519-dalek` 2.2.0, which only `c2pa` 0.92.2 required (the optional,
  non-default `c2pa-export` feature).
- **Fixed by bumps, 2026-12-04.** `curve25519-dalek` 5.1.0 in all six.
  In the kernel's lockfile `c2pa` moves 0.92.2 → 0.92.5: 0.92.4 is its first
  release on `ed25519-dalek` 3, so `ed25519-dalek` 2.2.0, `curve25519-dalek`
  4.1.3, `ed25519` 2.2.3 and `fiat-crypto` 0.2.9 leave the lockfile and the
  tree carries one Ed25519 implementation where it carried two. `c2pa`
  0.92.4 onward also requires `zip` 9.6.1 or later with its `zlib-rs`
  deflate, so `zip` moves 9.5.1 → 9.9.0 and `zlib-rs` 0.6.9 enters; both
  are in `c2pa-export` builds only. No manifest changed, and each lockfile
  passes `cargo metadata --locked`.
- **Was a build of this tree affected? None that this repository defines.**
  The advisory says how the backend gets compiled in. For 5.0.0 it takes
  `--cfg curve25519_dalek_backend="avx512"`, or
  `target_feature=+avx512ifma,+avx512vl`, or `-C target-cpu=native` on an
  AVX-512 machine, on rustc 1.89 or later. No workflow, Dockerfile, script
  or committed cargo config here sets any of them (searched 2026-12-04; the
  app image sets `-C target-feature=-crt-static` and nothing else). The one
  way in was by hand: [`.cargo/config.toml`](.cargo/config.toml) suggests
  `-C target-cpu=native` for a local dev machine in three commented-out
  lines, and a build made with one of them uncommented on an AVX-512 CPU
  had the affected backend. For 4.0.0 to 4.1.3 it takes a nightly compiler;
  the only nightly builds here are the fuzz jobs, which do not enable
  `c2pa-export`.
- **What it could have done, in the advisory's words:** computations
  "including scalar multiplication with an attacker-chosen point could be
  made to be incorrect"; the x-only multiplication `x25519-dalek` uses is
  unaffected; and for `ed25519-dalek`, "in the worst case, a valid signature
  under an attacker-chosen public key would appear as invalid".
- **No ignore entry.** A fixed release was reachable in every lockfile.

### Group 10 — `serde_json` (RUSTSEC-2026-0649, -0650, -0659) and `p521` (RUSTSEC-2026-0662) — FIXED by bumps in every lockfile

- **What the audit said.** Four advisories, each filed as a vulnerability,
  so `cargo audit` exits non-zero. The weekly `audit.yml` run on main failed
  on 2026-12-07 on the first two below; the other two entered the advisory
  database after that run (read here on 2026-12-12, database of
  2026-12-11).
  - RUSTSEC-2026-0650, `serde_json` from 1.0.29: "Parsing Value from
    untrusted input can overflow stack"; patched in 1.0.157.
  - RUSTSEC-2026-0649, `serde_json` from 1.0.131: "Deserializing RawValue
    from Map skips JSON validation"; patched in 1.0.157.
  - RUSTSEC-2026-0659, `serde_json` from 1.0.105: "Deserialization of `bool`
    in a map key can produce non-UTF-8 error message"; patched in 1.0.156.
  - RUSTSEC-2026-0662, `p521` 0.14.0-rc.15 and 0.14.0: "`p521` can
    potentially leak private keys used with digest/prehash signing APIs",
    when the signer is `ecdsa` 0.17.0-rc.23 or 0.17.0; patched in `p521`
    0.14.1, which requires `ecdsa` 0.17.1.
  - Five yanked versions: `serde`, `serde_core` and `serde_derive` 1.0.229
    in all seven lockfiles, `ecdsa` 0.17.0 in the kernel's and the household
    checker's, and `p521` 0.14.0 in the kernel's.
- **Where they were.** `serde_json` 1.0.154 in all seven lockfiles. `p521`
  0.14.0 with `ecdsa` 0.17.0 in the kernel's lockfile only, under
  `c2pa_raw_crypto` 0.3.0, which only `c2pa` requires (the optional,
  non-default `c2pa-export` feature).
- **Fixed by bumps, 2026-12-12.** `serde_json` 1.0.157 and `serde`,
  `serde_core` and `serde_derive` 1.0.230 in all seven. `p521` 0.14.1 and
  `ecdsa` 0.17.1 in the kernel's. `ecdsa` 0.17.1 in the household checker's,
  with `elliptic-curve` 0.14.1 → 0.14.3, which that `ecdsa` requires (the
  kernel's lockfile already held it). Only those package entries changed,
  version and checksum; no manifest changed, and each lockfile passes
  `cargo metadata --locked`.
- **Which builds held the `serde_json` code.** -0649 and -0650 both go
  through the key `serde_json` uses to carry a `RawValue` inside a map, and
  1.0.154 reads that key only when its `raw_value` feature is compiled in
  (each use is under `#[cfg(feature = "raw_value")]`). `tauri` turns the
  feature on, so it was on in the two desktop apps and off in the other five
  graphs: the kernel, `hub-io`, the flash engine, the Witness Wall core and
  the household checker, each built on its own (`cargo tree --locked
  --all-features --target all -e features -i serde_json` in each directory,
  2026-12-12). `hub-io` and the flash engine are linked into the Flasher,
  and the flash engine into the Lab app, so inside an app their parses ran
  with the feature on.
- **What it could have done there.** -0650: a JSON document parsed into
  `serde_json::Value` could have overflowed the stack, which ends the
  process. The apps parse text from outside themselves that way in three
  places, each on a spawned thread, which gets a 2 MiB stack unless told
  otherwise: a line from a board's serial monitor
  (`desktop/flash-engine/src/monitor.rs`, both apps), a frame from a WE2
  module on the serial port (`desktop/src-tauri/src/we2.rs`) and a hub's
  answers to the onboarding calls (`desktop/hub-io/src/onboarding.rs`), the
  last two in the Flasher only.
  - Tried on 2026-12-12 with the advisory's own example, in a scratch crate
    built with the apps' release profile and both `serde_json` features the
    apps turn on (x86_64 Linux). Neither app was attacked. On a 2 MiB
    thread, 1.0.154 overflowed the stack on a document of 32,806 bytes and
    parsed one of 31,637. 1.0.157 answers both, and the advisory's
    1.7 MB document, with an error.
  - The WE2 reader takes a frame of up to 2 MiB and the HTTP client a body
    of up to 10 MB. So a module on the serial port, or a host answering as
    the hub on the local network, could have closed the Flasher with one
    frame or one reply.
  - The serial monitor keeps at most 16 KiB of a line. The largest such
    document (16,328 bytes) parsed, using about 1.3 MiB of the 2 MiB. That
    margin is the scratch build's. It was not measured in either app, whose
    stack frames can differ.
  - -0649 needs code that deserializes a `RawValue` from a `Map`, and -0659
    a map with `bool` keys read straight from JSON text. This repository's
    own source has neither (searched 2026-12-12); its dependencies were not
    searched.
- **The released apps are not fixed by this.** A lockfile bump reaches
  people only in a build. `serde_json` 1.0.157 was published on 2026-12-07,
  and the newest Flasher and Lab releases (0.12.8 and 0.4.4) are from
  2026-11-17. So what the list above says about the apps holds for every
  release so far, until each app's next one.
- **Was a key at risk from the `p521` advisory? No.** It is about signing
  with a P-521 key. The kernel's one C2PA signer is built with
  `SigningAlg::Ed25519` (`src/c2pa_export.rs`), and no Rust source or Cargo
  manifest in this repository names the curve (searched 2026-12-12); it is
  in the graph because `c2pa` supports it. The one other place the curve
  appears is a vendored Arduino library under the emulator's `third_party/`:
  C++, its own implementation, included by no code of ours, and not what
  the advisory is about. There is no key to rotate. The household checker's
  `ecdsa` 0.17.0 was under `p256`, which the advisory does not name.
- **No ignore entry.** A fixed release was reachable in every lockfile.

### Group 11 — `zbus` (RUSTSEC-2026-0724, Medium) — FIXED; the ignore entry for the Flasher's unbuilt 4.4.0 was dropped with that copy (Group 12)

> Updated 2026-12-30: the Flasher's lockfile no longer holds `zbus` 4.4.0, so
> the ignore entry and the two checks described below are gone. The rest is
> the record of what was decided on 2026-12-28.

- **What the audit said.** RUSTSEC-2026-0724, dated 2026-12-26, against
  `zbus`: "A message with an unknown header field can cut a program off from
  D-Bus"; 5.5 (medium); patched in `^5.19.1` and `>=6.9.0`. It is filed as a
  vulnerability, so `cargo audit` exits non-zero: the weekly `audit.yml` run
  on main failed on it on 2026-12-28, and so did each pull request that
  touched a lockfile that day. Nothing beyond that title is described here.
  - `zbus` 5.18.0 in the Flasher's lockfile (`desktop/src-tauri`) and the
    Lab app's (`desktop-lab/src-tauri`).
  - `zbus` 4.4.0 in the Flasher's lockfile.
- **5.18.0 was compiled in, on Linux only.** In both apps `zbus` 5 sits
  under `notify-rust` 4.18.0, which `tauri-plugin-notification` 2.8.1 uses,
  and under `tauri-plugin-opener` 2.7.3. `cargo tree --locked -e normal
  --target <triple> -i zbus@5.19.1` prints that tree for the Linux targets
  and nothing for the Windows and macOS ones (2026-12-28). Whether a message
  of the kind the title names could reach either app was not analyzed: the
  fixed release was one lockfile bump away.
- **Fix: `zbus` 5.19.1 in both lockfiles.** 5.19.1 requires `zvariant`
  `^5.15.0`, so the bump is a family: `zbus` and `zbus_macros` 5.19.1,
  `zvariant` and `zvariant_derive` 5.15.1, `zvariant_utils` 4.2.0, and one
  new package, `zcheapstr` 1.4.0, which `zvariant` 5.15 requires. Those
  entries and the edges that name them are all that changed; no dependency
  in a manifest changed, and each lockfile passes `cargo metadata --locked`.
  `cargo update -p zbus@5.18.0 --precise 5.19.1` had also moved fifteen
  edges of other packages in each lockfile to an older `windows-sys` or
  `getrandom` already in it. Those were put back
  (`scripts/lock_put_back.py`): an edge cargo chooses again is not part of
  the fix (`.github/RELEASE_LESSONS.md`, 2026-12-12).
- **4.4.0 is compiled into nothing, and has no fixed release.** It is the
  last release of the 4 line (crates.io index, 2026-12-28). The Flasher's
  lockfile lists it under `secret-service` 4.0.0, the asynchronous Secret
  Service backend of `keyring` 3.6.3. The Flasher uses the synchronous one
  (`dbus-secret-service`). The other is in the lockfile because keyring's
  `crypto-rust` feature names it through a weak dependency
  (`secret-service?/crypto-rust`), and cargo writes such a dependency's
  tree into the lockfile whether or not anything turns it on. `cargo tree
  --locked --all-features --target all -i zbus@4.4.0` prints nothing in
  `desktop/src-tauri`, for every kind of edge (2026-12-28). No lockfile
  change removes it: `keyring` 3 requires `secret-service ^4` and `zbus
  ^4`, and 4.0.0 is the only `secret-service` 4 release. `keyring` 4 is
  laid out differently (a core crate and one store crate per platform), so
  taking it changes the Flasher's secret store on three platforms, two of
  which have no CI here. `desktop/src-tauri/Cargo.toml` says why that move
  is its own change; the backlog holds it as decision CI41.
- **Ignore entry: yes, for that one copy.**
  [`.cargo/audit.toml`](.cargo/audit.toml) and [`deny.toml`](deny.toml)
  ignore RUSTSEC-2026-0724, with the reasoning above. An ignore entry is by
  advisory, not by copy: left alone it would also hide a `zbus` 5 below
  5.19.1 in any lockfile, and it would stay silent the day something turned
  keyring's async backend on. Two checks hold it to what it is for.
  `scripts/check_advisory_ignores.py`, in `audit.yml`, fails when any
  tracked lockfile holds a `zbus` that is neither patched nor that copy, and
  when the copy is gone, so the entry cannot outlive it. The same script
  with `--built desktop/src-tauri` asks cargo the `cargo tree` question
  above; `desktop-hub-core.yml` runs it on every change to the Flasher's
  crate, so a manifest or lockfile that starts compiling 4.4.0 fails there.
- **The released apps are not fixed by this.** A lockfile bump reaches
  people only in a build. The newest Flasher and Lab releases (0.12.8 and
  0.4.4) are from 2026-11-17, before the advisory and its fix.

### Group 12 — `zbus` and `zvariant` (RUSTSEC-2026-0740, RUSTSEC-2026-0741, Medium) — FIXED in both desktop apps

- **What the audit said.** Two advisories dated 2026-12-29, both 5.5
  (medium): `zbus`, "One message can cut a program off from D-Bus or use up
  its memory" (patched in `^5.19.2` and `>=6.10.0`), and `zvariant`,
  "Untrusted data can use up memory or cause a panic" (patched in
  `>=5.15.2`).
- **Fix: `zbus` and `zbus_macros` 5.19.2, `zvariant` 5.15.2,
  `zvariant_utils` 4.2.1**, in both desktop apps' lockfiles. Only those four
  entries and the edges that name them changed, and each lockfile passes
  `cargo metadata --locked`. Released apps carry it from their next release.
- **The Flasher's unbuilt `zbus` 4.4.0 and `zvariant` 4.2.0 are gone.** No
  target compiled them and neither has a fixed 4.x release. They were in
  the lockfile because `keyring` 3's `crypto-rust` feature names its async
  backend. On Linux the Flasher now calls `dbus-secret-service`, the crate
  `keyring` 3 itself uses there, with its own `crypto-rust` feature, so the
  session that carries a secret over the bus is still encrypted. macOS and
  Windows still use `keyring`. Entries keep the attributes `keyring` 3 gave
  them, so saved passwords and tokens are found (checked in both directions
  against `keyring` 3.6.3 and a real GNOME Keyring, 2026-12-30), and
  `desktop-hub-core.yml` runs a save, replace, read and delete against one.
- **No ignore entry.** The one Group 11 added is dropped too.

## Non-goals

The following are explicitly out of scope:

- Adding identity or biometric features
- Making guarantees optional or configurable
- Retroactively enabling new capabilities on historical data

If you need any of the above, you are building a different system.
