#!/usr/bin/env bash
# Fetch the artifacts the real-replica PocketIC end-to-end test needs:
#   - the PocketIC server binary (arm64/x86_64 darwin/linux)
#   - a stock ic-icrc1-ledger wasm + candid (the ckXRP ledger)
#
# The network-free CI guard is the fakes-based flow in `crates/minter/src/e2e.rs`
# (runs under plain `cargo test`). THIS script + the PocketIC harness validate the
# minter against a REAL ic-icrc1-ledger (the fee-exempt-minting-account and candid
# assertions in ledger/README.md) before testnet/mainnet — part of audit prep.
#
# Pin the versions you audit; do not float them.
set -euo pipefail

POCKET_IC_VERSION="${POCKET_IC_VERSION:-14.0.0}"
IC_COMMIT="${IC_COMMIT:?set IC_COMMIT to a pinned dfinity/ic release commit}"
OUT="$(cd "$(dirname "$0")/.." && pwd)/.test-artifacts"
mkdir -p "$OUT" "ledger"

# --- platform ---
case "$(uname -m)" in
  arm64|aarch64) ARCH=arm64 ;;
  x86_64) ARCH=x86_64 ;;
  *) echo "unsupported arch $(uname -m)"; exit 1 ;;
esac
case "$(uname -s)" in
  Darwin) OS=darwin ;;
  Linux) OS=linux ;;
  *) echo "unsupported os $(uname -s)"; exit 1 ;;
esac

# --- PocketIC server binary ---
echo "Fetching pocket-ic $POCKET_IC_VERSION ($ARCH-$OS)…"
curl -sSL -o "$OUT/pocket-ic.gz" \
  "https://github.com/dfinity/pocketic/releases/download/${POCKET_IC_VERSION}/pocket-ic-${ARCH}-${OS}.gz"
gunzip -f "$OUT/pocket-ic.gz"
chmod +x "$OUT/pocket-ic"
echo "POCKET_IC_BIN=$OUT/pocket-ic"

# --- ic-icrc1-ledger (the ckXRP ledger) ---
echo "Fetching ic-icrc1-ledger @ $IC_COMMIT…"
curl -sSL -o "ledger/ic-icrc1-ledger.wasm.gz" \
  "https://download.dfinity.systems/ic/${IC_COMMIT}/canisters/ic-icrc1-ledger.wasm.gz"
curl -sSL -o "ledger/ledger.did" \
  "https://raw.githubusercontent.com/dfinity/ic/${IC_COMMIT}/rs/ledger_suite/icrc1/ledger/ledger.did"

echo
echo "Done. Run the real-replica e2e with:"
echo "  POCKET_IC_BIN=$OUT/pocket-ic cargo test -p ckxrp-minter --features pocketic_e2e -- --ignored"
