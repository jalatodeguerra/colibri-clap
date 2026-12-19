#!/usr/bin/env bash
# Runs clap-validator 0.4.1 on a plugin (default: examples/gain, built with `colibri-clap build`).
#
#   scripts/validate.sh [PLUGIN.clap]
#
# clap-validator 0.4.1 has no release binary: this clones its tag 0.4.1 from GitHub into
# $VALIDATOR_DIR (default: target/clap-validator, its own folder), checks the commit, and builds
# it there with its own lock file. Later runs reuse the build.
#
# Without an argument the gain example is built first, which needs a `colibri` built with
# `--features aot`: its path in $COLIBRI.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dir="${VALIDATOR_DIR:-$root/target/clap-validator}"
tag=0.4.1
commit=152b9823e992d782c5c1fd33bca0295478b919aa
bin="$dir/target/release/clap-validator"

if [ ! -x "$bin" ]; then
    mkdir -p "$dir"
    if [ ! -d "$dir/src/.git" ]; then
        rm -rf "$dir/src"
        git clone --quiet --depth 1 --branch "$tag" https://github.com/free-audio/clap-validator "$dir/src"
    fi
    got="$(git -C "$dir/src" rev-parse HEAD)"
    if [ "$got" != "$commit" ]; then
        echo "validate.sh: clap-validator $tag is at $got, expected $commit" >&2
        exit 1
    fi
    # its own warnings are not ours: build it without the caller's RUSTFLAGS (CI sets -D warnings)
    (cd "$dir/src" && env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS CARGO_TARGET_DIR="$dir/target" cargo build --release --locked)
fi

if [ "$#" -ge 1 ]; then
    plugin="$1"
else
    plugin="$root/target/gain.clap"
    cargo build --manifest-path "$root/Cargo.toml" -p colibri-clap
    "$root/target/debug/colibri-clap" build "$root/examples/gain" -o "$plugin" \
        ${COLIBRI:+--colibri "$COLIBRI"}
fi

echo "validating $plugin with clap-validator $tag"
"$bin" validate "$plugin"
