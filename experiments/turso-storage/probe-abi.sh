#!/usr/bin/env bash
set -euo pipefail

library=$(realpath -- "${1:?Pass the built Turso libturso_sqlite3.so}")
test -f "$library"
folder=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
ln -s -- "$library" "$scratch/libsqlite3.so"
sha256sum -- "$library"

export SQLITE3_NO_PKG_CONFIG=1
export SQLITE3_LIB_DIR="$scratch"
export SQLITE3_INCLUDE_DIR="$folder/../../vendor/libsqlite3-sys/sqlite3"
export LD_LIBRARY_PATH="$scratch${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export CARGO_TARGET_DIR="$scratch/target"

cargo +1.94.0 build --manifest-path "$folder/abi/Cargo.toml" --locked
probe="$CARGO_TARGET_DIR/debug/truemail-turso-abi-probe"
dynamic=$(ldd "$probe")
printf '%s\n' "$dynamic"
grep -F "libsqlite3.so => $scratch/libsqlite3.so" <<< "$dynamic" >/dev/null
timeout 30s "$probe"
