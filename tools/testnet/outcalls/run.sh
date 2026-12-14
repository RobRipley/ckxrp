#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $# -ne 1 ]]; then set --; fi
case "${1:-}" in
  --live-testnet) profile=original ;;
  --live-testnet-tatum) profile=tatum ;;
  *) echo "Usage: $0 --live-testnet | --live-testnet-tatum" >&2; exit 2 ;;
esac

root=$(cd "$(dirname "$0")/../../.." && pwd)
server="${POCKET_IC_BIN:-$root/target/pocketic-artifacts/pocket-ic}"
ledger="${CKXRP_LEDGER_WASM:-$root/target/pocketic-artifacts/ic-icrc1-ledger.wasm.gz}"
[[ -x $server && -f $ledger ]] || { echo "Supply the pinned local PocketIC and ledger artifacts." >&2; exit 1; }
server="$(cd "$(dirname "$server")" && pwd)/$(basename "$server")"
ledger="$(cd "$(dirname "$ledger")" && pwd)/$(basename "$ledger")"
[[ $("$server" --version) == "pocket-ic-server 9.0.3" ]]
[[ $(shasum -a 256 "$ledger" | awk '{print $1}') == f4582af3f64829ea137fa2e9d8a2af81d6e366ca8ae8ee825c608ac0de8fc6ef ]]

stage=$(mktemp -d "${TMPDIR:-/tmp}/ckxrp-live-testnet.XXXXXX")
trap 'rm -rf "$stage"' EXIT
workspace="$stage/workspace"
mkdir "$stage/runtime"

printf 'XRP-15 Source HEAD %s\n' "$(git -C "$root" rev-parse HEAD)"
printf 'XRP-15 route profile %s\n' "$profile"
rustc --version
python3 -I "$root/tools/testnet/outcalls/stage.py" "$workspace" "$profile"

cd "$workspace"
CARGO_TARGET_DIR="$stage/wasm-target" cargo build --offline --locked -j 2 --quiet \
  --release --target wasm32-unknown-unknown -p ckxrp-minter --features independent-verification

export CKXRP_XRP15_LIVE_TESTNET=1
export CKXRP_XRP15_MINTER="$stage/wasm-target/wasm32-unknown-unknown/release/ckxrp_minter.wasm"
export CKXRP_XRP15_LEDGER="$ledger"
export CKXRP_XRP15_SERVER="$server"
export TMPDIR="$stage/runtime"
shasum -a 256 "$CKXRP_XRP15_MINTER" "$ledger" "$server"
CARGO_TARGET_DIR="$stage/host-target" cargo test --offline --locked -j 2 --quiet \
  --manifest-path tools/pocketic/Cargo.toml --test live -- --ignored --nocapture --test-threads=1
