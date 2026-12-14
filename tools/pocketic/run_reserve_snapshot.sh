#!/usr/bin/env bash
set -euo pipefail
umask 077

case $#:${1:-xrp23} in
  0:xrp23|1:xrp23) evidence_id=xrp23 ;;
  1:xrp26|1:xrp30|1:xrp32|1:xrp39|1:xrp41) evidence_id=$1 ;;
  *) echo "Usage: $0 [xrp23|xrp26|xrp30|xrp32|xrp39|xrp41]" >&2; exit 2 ;;
esac
label=$(printf '%s' "$evidence_id" | sed 's/^xrp/XRP-/')

root=$(cd "$(dirname "$0")/../.." && pwd)
default_server="$root/target/pocketic-artifacts/pocket-ic"
default_ledger="$root/target/pocketic-artifacts/ic-icrc1-ledger.wasm.gz"
server="${POCKET_IC_BIN:-$default_server}"
ledger="${CKXRP_LEDGER_WASM:-$default_ledger}"
[[ -x $server && -f $ledger ]] || {
  echo "Supply the pinned PocketIC server and stock ledger Wasm." >&2
  exit 1
}

frozen=$(mktemp -d "${TMPDIR:-/tmp}/ckxrp-pocketic-$evidence_id.XXXXXX")
trap 'rm -rf "$frozen"' EXIT
# Use the existing pinned cache files directly, without copying runtime artifacts.
export POCKET_IC_BIN="$(cd -P "$(dirname "$server")" && pwd)/$(basename "$server")"
export CKXRP_LEDGER_WASM="$(cd -P "$(dirname "$ledger")" && pwd)/$(basename "$ledger")"
server_version=$("$POCKET_IC_BIN" --version)
[[ $server_version == "pocket-ic-server 9.0.3" ]]
[[ $(shasum -a 256 "$CKXRP_LEDGER_WASM" | awk '{print $1}') == f4582af3f64829ea137fa2e9d8a2af81d6e366ca8ae8ee825c608ac0de8fc6ef ]]

set -- "$frozen/source"
if [[ -n ${CKXRP_FROZEN_SOURCE_OUT:-} ]]; then
  set -- "$@" "$CKXRP_FROZEN_SOURCE_OUT"
fi
printf '%s start UTC %s, PocketIC Rust client 9.0.2, %s\n' "$label" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$server_version"
python3 -I "$root/tools/pocketic/freeze_inputs.py" "$@" --evidence-id "$evidence_id"

cd "$frozen/source"
[[ $(cat ledger/.ic-commit) == 93274f1726d9575389004069c4a46a32084051f5 ]]
shasum -a 256 "$CKXRP_LEDGER_WASM" "$POCKET_IC_BIN" ledger/ledger.did crates/minter/ckxrp_minter.did
rustc --version

run_test() {
  local harness_feature=$1
  CARGO_TARGET_DIR="$frozen/harness-target" cargo test --offline --locked -j 2 --quiet \
    --manifest-path tools/pocketic/Cargo.toml --features "$harness_feature" --test e2e "$evidence_id" \
    -- --nocapture --test-threads=1
}

build_minter() {
  local minter_feature=$1 target_dir=${2:-"$frozen/minter-target"}
  CARGO_TARGET_DIR="$target_dir" cargo build --offline --locked -j 2 --quiet \
    --release --target wasm32-unknown-unknown -p ckxrp-minter --features "$minter_feature"
  export CKXRP_MINTER_WASM="$target_dir/wasm32-unknown-unknown/release/ckxrp_minter.wasm"
  shasum -a 256 "$CKXRP_MINTER_WASM"
}

run_profile() {
  local profile=$1 minter_feature=$2 harness_feature=$3
  printf '\n%s profile %s\n' "$label" "$profile"
  build_minter "$minter_feature"
  run_test "$harness_feature"
}

build_mint_reply_relay() {
  local minter_feature=$1
  # The minter is already built. Register only the relay example in the frozen,
  # disposable Cargo manifest to reuse the existing Wasm dependency lock.
  cat <<'EOF' >> crates/minter/Cargo.toml

[[example]]
name = "lost_mint_reply"
path = "../../tools/pocketic/fixtures/lost_mint_reply.rs"
crate-type = ["cdylib"]
EOF
  shasum -a 256 crates/minter/Cargo.toml
  CARGO_TARGET_DIR="$frozen/minter-target" cargo build --offline --locked -j 2 --quiet \
    --release --target wasm32-unknown-unknown -p ckxrp-minter --features "$minter_feature" \
    --example lost_mint_reply
  export CKXRP_MINT_REPLY_RELAY_WASM="$frozen/minter-target/wasm32-unknown-unknown/release/examples/lost_mint_reply.wasm"
  shasum -a 256 "$CKXRP_MINT_REPLY_RELAY_WASM" "$CKXRP_MINTER_WASM"
}

run_lost_mint_reply() {
  local profile=$1 minter_feature=$2 harness_features=$3
  printf '\n%s %s minter with isolated mint-reply relay\n' "$label" "$profile"
  build_minter "$minter_feature"
  build_mint_reply_relay "$minter_feature"
  run_test "$harness_features"
}

run_legacy_pending_upgrade() {
  printf '\nXRP-41 pre-binding paired minter from XRP-32\n'
  cd "$frozen/legacy-source"
  build_minter independent-verification "$frozen/legacy-target"
  local legacy_wasm=$CKXRP_MINTER_WASM
  printf '%s  %s\n' 92a76b1eb85ce141d0a98acaa1d95305e831f772c2e0103192442a3e0d4dd956 "$legacy_wasm" | shasum -a 256 -c

  printf '\nXRP-41 revised paired minter and relay from XRP-39\n'
  cd "$frozen/source"
  build_minter independent-verification
  build_mint_reply_relay independent-verification
  printf '%s  %s\n' 33a786a51ef9dbdfa63b2a2e6408b7f124e34ef35723d63d8f14a70a49986675 "$CKXRP_MINTER_WASM" | shasum -a 256 -c
  printf '%s  %s\n' 11c50ca2b4631204af3df95f00c9fc367204214f277892f104248ea1f282a48f "$CKXRP_MINT_REPLY_RELAY_WASM" | shasum -a 256 -c
  export CKXRP_UPGRADE_MINTER_WASM="$CKXRP_MINTER_WASM"
  export CKXRP_MINTER_WASM="$legacy_wasm"
  run_test independent-acceptance,mint-reply-acceptance
}

if [[ $evidence_id == xrp30 ]]; then
  unset CKXRP_MINTER_WASM
  printf '\n%s stock ledger only\n' "$label"
  run_test ""
elif [[ $evidence_id == xrp32 ]]; then
  run_lost_mint_reply default "" mint-reply-acceptance
elif [[ $evidence_id == xrp39 ]]; then
  run_lost_mint_reply paired independent-verification independent-acceptance,mint-reply-acceptance
elif [[ $evidence_id == xrp41 ]]; then
  run_legacy_pending_upgrade
else
  if [[ $evidence_id == xrp23 ]]; then
    run_profile single "" ""
  fi
  run_profile paired independent-verification independent-acceptance
fi
