#!/usr/bin/env bash
# 本地一键：单元测试 → 编译 wasm → 打包到 dist/
set -euo pipefail
cd "$(dirname "$0")/.."
rustup target add wasm32-unknown-unknown >/dev/null 2>&1 || true
cargo test --lib
cargo build --release --target wasm32-unknown-unknown
python3 scripts/pack.py
