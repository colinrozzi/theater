#!/usr/bin/env bash
# Run a cargo command in CI, with the dependencies already compiled:
#
#   nix develop .#ci-test -c tools/ci-cargo.sh test --workspace
#
# The first call puts what the shell has in target/, so cargo compiles only this repo's crates. It
# is for CI's fresh checkout; to work here, use cargo.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -n "${CI_DEPS:-}" ] || { echo "ci-cargo: run it in nix develop .#ci-test" >&2; exit 1; }

# Its config.toml says where the dependencies' sources are. cargo-llvm-cov takes no --config.
export CARGO_HOME=$PWD/target/ci-cargo-home
if [ ! -e "$CARGO_HOME" ]; then
    [ ! -e target ] || { echo "ci-cargo: there's a target/ already" >&2; exit 1; }
    mkdir -p "$CARGO_HOME"
    zstd -dc "$CI_DEPS/target.tar.zst" | tar -C target -x
    cp "$CI_DEPS/config.toml" "$CARGO_HOME/"
fi

export CARGO_TERM_COLOR=never
cargo "$@" 2>&1 | tee target/ci-log

# This repo's crates are printed with their path. Another one compiled here is missing in the shell
# (its commands in flake.nix have to match CI's), which would otherwise only show as a slow run.
again=$(sed '/^ *Finished/q' target/ci-log | grep -E '^ *(Compiling|Checking) ' | grep -v '(/' || true)
[ -z "$again" ] || { printf '::error::compiled here, though the shell should have them:\n%s\n' "$again" >&2; exit 1; }
