#!/usr/bin/env bash
# 桌面外壳和前端门禁。Linux 上需先安装 Tauri 和 ALSA 的开发库。
set -euo pipefail
cd "$(dirname "$0")/.."

# Tauri 编译会嵌入 frontendDist，先检查和构建当前前端。
pnpm --dir ui install --frozen-lockfile
pnpm --dir ui check
pnpm --dir ui test
pnpm --dir ui build

manifest=apps/app/Cargo.toml
cargo fmt --manifest-path "$manifest" -- --check
cargo clippy --manifest-path "$manifest" --locked --all-targets -- -D warnings
cargo test --manifest-path "$manifest" --locked
cargo build --manifest-path "$manifest" --locked
