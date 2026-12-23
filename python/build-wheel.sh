#!/bin/sh
# Builds the wheel to publish, without this machine's paths in it.
set -eu
cd "$(dirname "$0")"
root=$(cd .. && pwd)
export RUSTFLAGS="--remap-path-prefix=$root=farser --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo --remap-path-prefix=$HOME=home"
rm -rf dist
uv run --no-project third_party_licenses.py # the wheel takes every LICENSE* here
# A folder of its own, as the flags would otherwise have everything built anew each time.
uvx --from "maturin[zig]" maturin build --release --out dist --target-dir ../target/wheel "$@"
