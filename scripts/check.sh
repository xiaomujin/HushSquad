#!/usr/bin/env bash
# HushSquad 门禁检查。任何一条失败即退出非 0。
set -euo pipefail
cd "$(dirname "$0")/.."

echo "==> cargo fmt --check"
cargo fmt --all -- --check

echo "==> cargo clippy -D warnings"
cargo clippy --workspace --locked --all-targets -- -D warnings

echo "==> cargo test"
cargo test --workspace --locked

echo "==> DFN3 clippy + test"
bash scripts/check-dfn3.sh

echo "==> cargo deny check"
cargo deny check

echo "==> 实时 crate 依赖断言：audio-core 不得含 tokio / axum / tower"
tree=$(cargo tree --locked -p audio-core --edges normal)
if grep -Eq "tokio|axum|tower|hyper" <<< "$tree"; then
  echo "FAIL: audio-core 引入了网络运行时依赖" >&2
  exit 1
fi

echo "ALL CHECKS PASSED"
