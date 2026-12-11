#!/usr/bin/env bash
# DFN3 是可选 feature，单独验证模型处理与工作线程。
set -euo pipefail
cd "$(dirname "$0")/.."

cargo clippy --locked -p audio-core --features denoise-dfn3 --all-targets -- -D warnings
cargo test --locked -p audio-core --features denoise-dfn3
cargo test --locked -p testkit --features denoise-dfn3 --test worker
