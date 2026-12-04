#!/usr/bin/env bash
# Build perfscale's wasm engine for one wasm-pack target.
#
#   ./scripts/build-wasm.sh [nodejs|web|bundler|deno|no-modules]   (default: nodejs)
#
# Output: target/perfscale-wasm-<target>/ (the wasm-pack package) and
# target/perfscale-wasm-<target>.tar.gz. The nodejs package also ships the
# `perfscale-wasm` CLI shim (js/cli.cjs, wired as package.json `bin`) — the
# entry point for WebContainers (advent-of-load) and the bench `wasm` row.
set -euo pipefail

TARGET="${1:-nodejs}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NAME="perfscale-wasm-$TARGET"
# Honors CARGO_TARGET_DIR (shared target dirs, worktrees).
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
OUT="$TARGET_DIR/$NAME"

WASM_PACK="${WASM_PACK:-wasm-pack}"
command -v "$WASM_PACK" >/dev/null 2>&1 || {
  echo "wasm-pack not on PATH (cargo install wasm-pack)" >&2
  exit 1
}

rm -rf "$OUT"
"$WASM_PACK" build "$ROOT/crates/perfscale-wasm" --release --target "$TARGET" \
  --out-dir "$OUT" --out-name perfscale_wasm --no-pack
rm -f "$OUT/.gitignore"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
if [[ "$TARGET" == nodejs ]]; then
  cp "$ROOT/crates/perfscale-wasm/js/cli.cjs" "$OUT/cli.cjs"
  cp "$ROOT/crates/perfscale-wasm/js/host.cjs" "$OUT/host.cjs"
  chmod +x "$OUT/cli.cjs"
  # `ws` is optional: with it the host bridge gives ws steps ping/pong,
  # handshake headers and skipTLSVerify; without it, the global WebSocket.
  BIN='"bin": { "perfscale-wasm": "cli.cjs" }, "optionalDependencies": { "ws": "^8.18.0" },'
  MAIN='"main": "perfscale_wasm.js",'
else
  BIN=''
  MAIN='"type": "module", "module": "perfscale_wasm.js",'
fi
cat >"$OUT/package.json" <<JSON
{
  "name": "@perfscale/perfscale-wasm-$TARGET",
  "version": "$VERSION",
  "description": "perfscale native step engine as WebAssembly — $TARGET target",
  "license": "MIT OR Apache-2.0",
  "repository": { "type": "git", "url": "https://github.com/Perfscale/perfscale.git" },
  "publishConfig": { "registry": "https://npm.pkg.github.com" },
  $MAIN
  $BIN
  "types": "perfscale_wasm.d.ts",
  "files": ["*.js", "*.cjs", "*.wasm", "*.d.ts"]
}
JSON

tar -C "$TARGET_DIR" -czf "$TARGET_DIR/$NAME.tar.gz" "$NAME"
echo "$OUT"
