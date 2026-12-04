#!/usr/bin/env bash
# touch-own-crates.sh — after a build cache is restored, make cargo rebuild
# this repository's own crates from this checkout.
#
# Cargo judges a path crate by file times: its build is fresh while no source
# is newer than it. A restored cache can hold builds of our own crates that
# ANOTHER run compiled after this job checked out. Those are newer than these
# sources whatever tree they were built from, so cargo compiles nothing and
# links that run's code. On 2026-11-25 a pull request's `cargo test` failed
# that way against main's hub-io, compiled 13 seconds after the pull
# request's checkout and restored a minute later (RELEASE_LESSONS
# 2026-12-04). The same race can pass a crate that does not compile, and a
# release job is not exempt from it.
#
# Giving every Rust source and manifest the time of this moment ends it: no
# restored file can be newer. *.rs and Cargo.toml are enough, since every
# compilation unit lists its root source and a unit whose dependency was
# rebuilt is rebuilt. It costs nothing a run did not already pay: a checkout
# is newer than any cache saved before it, so cargo rebuilt these crates on
# every run that did not race.
#
# Run it as the step right after a cache restore (CI.md R13 holds that). It
# takes no arguments and reads no manifest: the set is every tracked *.rs and
# Cargo.toml, so a new crate needs no edit here.
set -euo pipefail

cd "$(dirname "$0")/../.."

count=$(git ls-files -- '*.rs' 'Cargo.toml' '*/Cargo.toml' | wc -l | tr -d ' ')
if [ "$count" -eq 0 ]; then
  echo "::error::touch-own-crates.sh: no tracked Rust source under $(pwd). Is this the checkout?"
  exit 1
fi
git ls-files -z -- '*.rs' 'Cargo.toml' '*/Cargo.toml' | xargs -0 touch --
echo "touched $count tracked Rust sources and manifests: cargo rebuilds this repository's own crates from this checkout"
