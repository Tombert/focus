#!/usr/bin/env bash
# Builds the PWA into $1 (default: ./dist). Used by `nix build` and the dev shell.
set -euo pipefail
OUT="${1:-dist}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

cargo build --release --locked --target wasm32-unknown-unknown -p of-worker

mkdir -p "$OUT"
cp -r web/. "$OUT/"
mkdir -p "$OUT/pkg"
wasm-bindgen --target web --no-typescript --out-dir "$OUT/pkg" \
  target/wasm32-unknown-unknown/release/of_worker.wasm
# Speed-oriented optimisation; the module is cached by the service worker after first load.
wasm-opt -O3 --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
  --enable-mutable-globals --strip-debug --strip-producers \
  "$OUT/pkg/of_worker_bg.wasm" -o "$OUT/pkg/of_worker_bg.wasm"

python3 scripts/gen-icons.py "$OUT/icons"
python3 scripts/gen-sw-manifest.py "$OUT"
