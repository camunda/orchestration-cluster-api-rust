#!/usr/bin/env bash
# Run the cross-SDK conformance behaviour phase against this checkout.
#
#   CONFORMANCE_DIR  checkout of camunda/camunda-sdk-conformance-test
#                    (default: target/conformance; fetched with `gh` if missing)
#   CONTRACT_DIR     the Ada contract's spec/ dir (camunda/orchestration-cluster-api-ada)
#                    (default: target/ada-contract/spec; fetched with `gh` if missing)
#
# The contract repo is passed with --contract-dir so the run judges against the
# real traces (spec/traces/poll.json, auth.json, ...). Without it the runner falls
# back to provisional stand-ins and silently skips cases such as
# poll:auth-rejection-holds-transient-streak.
#
# Uses the committed spec bundle (--skip-build after a local `cargo build`): the
# runner's own build step re-bundles from upstream, which CI and releases never do.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CONFORMANCE_DIR="${CONFORMANCE_DIR:-$ROOT/target/conformance}"
CONTRACT_DIR="${CONTRACT_DIR:-$ROOT/target/ada-contract/spec}"

# Resolve caller-relative paths to absolute ones now: the script later cds into
# CONFORMANCE_DIR and adapters/rust, where relative paths would point elsewhere.
abspath() { mkdir -p "$1" && (cd "$1" && pwd); }
CONFORMANCE_DIR="$(abspath "$CONFORMANCE_DIR")"
CONTRACT_DIR="$(abspath "$CONTRACT_DIR")"
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  CARGO_TARGET_DIR="$(abspath "$CARGO_TARGET_DIR")"
  export CARGO_TARGET_DIR
fi

fetch() { # <owner/repo> <dest>
  mkdir -p "$2"
  gh api "repos/$1/tarball/main" | tar xz -C "$2" --strip-components 1
}

# Fetch the contract into a scratch dir and copy its spec/ into CONTRACT_DIR, so
# the traces land there whatever the directory is called.
fetch_contract() {
  local tmp
  tmp="$(mktemp -d)"
  if fetch camunda/orchestration-cluster-api-ada "$tmp" && [ -f "$tmp/spec/decisions.json" ]; then
    cp -R "$tmp/spec/." "$CONTRACT_DIR/"
    rm -rf "$tmp"
  else
    rm -rf "$tmp"
    echo "could not fetch the Ada contract's spec/ into $CONTRACT_DIR" >&2
    return 1
  fi
}

[ -f "$CONFORMANCE_DIR/package.json" ] || fetch camunda/camunda-sdk-conformance-test "$CONFORMANCE_DIR"
[ -f "$CONTRACT_DIR/decisions.json" ] || fetch_contract

(cd "$ROOT" && cargo build)

cd "$CONFORMANCE_DIR"
[ -d node_modules ] || npm ci --no-audit --no-fund --ignore-scripts

# The runner spawns adapters/rust/target/release/...; honour a redirected target dir.
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  (cd adapters/rust && cargo build --release)
  mkdir -p adapters/rust/target/release
  cp "$CARGO_TARGET_DIR/release/conformance-adapter-rust" adapters/rust/target/release/
fi

npm run conformance -- --rust-path "$ROOT" --phase behaviour --skip-build --contract-dir "$CONTRACT_DIR"
