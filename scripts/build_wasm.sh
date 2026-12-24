#!/usr/bin/env bash
# Build crates/solidb-wasm into doc/public/wasm (the /playground page), then
# run the result under Node. The built files are not committed: ci.yml checks
# that they still build, deploy-www.yml builds the ones the site serves.
#
#   scripts/build_wasm.sh
#
# Needs the wasm32-unknown-unknown target, Node, and wasm-bindgen-cli at the
# exact version of the wasm-bindgen crate in crates/solidb-wasm/Cargo.lock;
# `scripts/build_wasm.sh --bindgen-version` prints it.
set -euo pipefail
cd "$(dirname "$0")/.."

crate=crates/solidb-wasm
out=doc/public/wasm
want="$(grep -A1 '^name = "wasm-bindgen"$' "$crate/Cargo.lock" | sed -n 's/^version = "\(.*\)"$/\1/p')"
[ -n "$want" ] || { echo "no wasm-bindgen in $crate/Cargo.lock" >&2; exit 1; }

if [ "${1:-}" = "--bindgen-version" ]; then
  echo "$want"
  exit 0
fi

got="$(wasm-bindgen --version 2>/dev/null | awk '{print $2}' || true)"
if [ "$got" != "$want" ]; then
  echo "wasm-bindgen ${got:-(none)} found, $want needed:" >&2
  echo "  cargo install wasm-bindgen-cli --version $want --locked" >&2
  exit 1
fi

# Not --locked: this lockfile records the version of the solidb crates, which
# every release bumps. Cargo then rewrites those entries only and keeps every
# other pin.
# --target-dir: a CARGO_TARGET_DIR in the environment must not move the output.
cargo build --release --manifest-path "$crate/Cargo.toml" \
  --target wasm32-unknown-unknown --target-dir "$crate/target"
wasm-bindgen --target web --out-dir "$out" --out-name solidb_wasm \
  "$crate/target/wasm32-unknown-unknown/release/solidb_wasm.wasm"

node "$crate/tests/smoke.mjs" "$out"
echo "$out/solidb_wasm_bg.wasm: $(wc -c < "$out/solidb_wasm_bg.wasm") bytes, $(gzip -9 -c "$out/solidb_wasm_bg.wasm" | wc -c) gzipped"
