#!/bin/bash
# 从 quiet.md 源码构建 WASM 产物并放进 resources/quiet-md-web/
#
# 为什么不预置产物：quiet.md 的部分图标是 Nucleo 商业授权，不在 MIT 范围内，
# 本仓库不分发这些资产。使用者自行构建。
set -euo pipefail

QUIET_SRC=${QUIET_SRC:-/tmp/quiet-md}
OUT=$(cd "$(dirname "$0")/../.." && pwd)/resources/quiet-md-web

if [ ! -d "$QUIET_SRC" ]; then
    echo "找不到 quiet.md 源码：$QUIET_SRC" >&2
    echo "先克隆：git clone --depth 1 https://github.com/s1dashu/quiet-md $QUIET_SRC" >&2
    exit 1
fi

# wasm-bindgen 版本必须和 Cargo.lock 里锁定的完全一致，否则链接阶段会失败
ver=$(grep -A1 '^name = "wasm-bindgen"$' "$QUIET_SRC/Cargo.lock" | sed -n 's/version = "\(.*\)"/\1/p' | head -1)
echo "quiet.md 锁定的 wasm-bindgen 版本：$ver"

rustup target add wasm32-unknown-unknown
if [ ! -x "$HOME/.local/wasm-bindgen-$ver/bin/wasm-bindgen" ]; then
    cargo install wasm-bindgen-cli --version "$ver" --locked --root "$HOME/.local/wasm-bindgen-$ver"
fi

mkdir -p "$OUT"
cd "$QUIET_SRC"
FAST=1 WASM_BINDGEN="$HOME/.local/wasm-bindgen-$ver/bin/wasm-bindgen" ./web/build.sh "$OUT"

echo "构建完成：$OUT"
ls -lh "$OUT" | head
