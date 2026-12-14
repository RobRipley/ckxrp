#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
minter_target="$root/target"
harness_target="$root/target/pocketic"
minter_feature=''
harness_feature=''
suite="${1:-all}"
case "$suite" in
  all) filter='' ;;
  smoke) filter=xrp02 ;;
  accounting) filter=xrp03 ;;
  upgrade) filter=xrp04 ;;
  independent|reserve-replay|caller-limit)
    case "$suite" in
      independent) filter=xrp09 ;;
      reserve-replay) filter=xrp11 ;;
      caller-limit) filter=xrp19 ;;
    esac
    minter_target="$root/target/pocketic-independent-minter"
    minter_feature=independent-verification
    harness_feature=independent-acceptance
    ;;
  *) echo "usage: $0 [all|smoke|accounting|upgrade|independent|reserve-replay|caller-limit]" >&2; exit 2 ;;
esac

artifacts="$root/target/pocketic-artifacts"
if [[ -z ${POCKET_IC_BIN:-} ]]; then
  POCKET_IC_BIN="$artifacts/pocket-ic"
  if [[ ! -x $POCKET_IC_BIN ]]; then
    POCKET_IC_BIN="$HOME/.cache/pocketic/9.0.3/pocket-ic"
  fi
fi
if [[ -z ${CKXRP_LEDGER_WASM:-} ]]; then
  CKXRP_LEDGER_WASM="$root/ledger/ic-icrc1-ledger.wasm.gz"
  if [[ ! -f $CKXRP_LEDGER_WASM ]]; then
    CKXRP_LEDGER_WASM="$artifacts/ic-icrc1-ledger.wasm.gz"
  fi
fi

[[ -x $POCKET_IC_BIN && -f $CKXRP_LEDGER_WASM ]] || {
  echo "Set POCKET_IC_BIN and CKXRP_LEDGER_WASM, or run tools/fetch-test-artifacts.sh." >&2
  exit 1
}
# Cargo runs integration tests from the test crate, so pass absolute paths.
POCKET_IC_BIN="$(cd "$(dirname "$POCKET_IC_BIN")" && pwd)/$(basename "$POCKET_IC_BIN")"
CKXRP_LEDGER_WASM="$(cd "$(dirname "$CKXRP_LEDGER_WASM")" && pwd)/$(basename "$CKXRP_LEDGER_WASM")"
export POCKET_IC_BIN CKXRP_LEDGER_WASM
server_version=$("$POCKET_IC_BIN" --version)
[[ $server_version == "pocket-ic-server 9.0.3" ]] || {
  echo "Expected PocketIC 9.0.3 for Rust client 9.0.2, found $server_version." >&2
  exit 1
}

cd "$root"
ledger_revision=$(cat ledger/.ic-commit)
ledger_hash=$(shasum -a 256 "$CKXRP_LEDGER_WASM" | awk '{print $1}')
[[ $ledger_revision == "93274f1726d9575389004069c4a46a32084051f5" &&
   $ledger_hash == "f4582af3f64829ea137fa2e9d8a2af81d6e366ca8ae8ee825c608ac0de8fc6ef" ]] || {
  echo "Ledger revision or Wasm differs from the fixture pin. Revision $ledger_revision, SHA256 $ledger_hash." >&2
  exit 1
}

printf 'Ledger revision %s\nPocketIC Rust client 9.0.2, %s\n' "$ledger_revision" "$server_version"
if [[ $suite == caller-limit ]]; then
  frozen=$(mktemp -d "${TMPDIR:-/tmp}/ckxrp-pocketic-xrp19.XXXXXX")
  trap 'rm -rf "$frozen"' EXIT
  set -- "$frozen/source"
  if [[ -n ${CKXRP_FROZEN_SOURCE_OUT:-} ]]; then
    set -- "$@" "$CKXRP_FROZEN_SOURCE_OUT"
  fi
  python3 -I "$root/tools/pocketic/freeze_inputs.py" "$@"
  cp -p "$POCKET_IC_BIN" "$frozen/pocket-ic"
  cp "$CKXRP_LEDGER_WASM" "$frozen/ledger.wasm.gz"
  export POCKET_IC_BIN="$frozen/pocket-ic"
  export CKXRP_LEDGER_WASM="$frozen/ledger.wasm.gz"
  [[ $("$POCKET_IC_BIN" --version) == "$server_version" ]]
  [[ $(shasum -a 256 "$CKXRP_LEDGER_WASM" | awk '{print $1}') == "$ledger_hash" ]]
  shasum -a 256 "$POCKET_IC_BIN" "$CKXRP_LEDGER_WASM"
  minter_target="$frozen/minter-target"
  harness_target="$frozen/harness-target"
  cd "$frozen/source"
else
  printf 'Source HEAD %s\n' "$(git rev-parse HEAD)"
  git status --short -- Cargo.toml Cargo.lock crates ledger/.ic-commit ledger/ledger.did
  printf 'Tracked build input diff SHA256 %s\n' \
    "$(git -c color.ui=false diff --binary HEAD -- Cargo.toml Cargo.lock crates | shasum -a 256 | awk '{print $1}')"
  git ls-files --others --exclude-standard -z -- crates | while IFS= read -r -d '' source_file; do
    shasum -a 256 "$source_file"
  done
fi
rustc --version
printf 'Minter build features %s\n' "${minter_feature:-default}"
CARGO_TARGET_DIR="$minter_target" cargo build --offline --locked -j 2 \
  --release --target wasm32-unknown-unknown -p ckxrp-minter --features "$minter_feature"
export CKXRP_MINTER_WASM="$minter_target/wasm32-unknown-unknown/release/ckxrp_minter.wasm"
shasum -a 256 "$CKXRP_MINTER_WASM" "$CKXRP_LEDGER_WASM" "$POCKET_IC_BIN" \
  ledger/ledger.did crates/minter/ckxrp_minter.did Cargo.lock tools/pocketic/Cargo.lock

# Explicitly pass a test filter string, including the empty filter for all tests.
CARGO_TARGET_DIR="$harness_target" cargo test --offline --locked -j 2 \
  --manifest-path tools/pocketic/Cargo.toml --features "$harness_feature" --test e2e "$filter" \
  -- --nocapture --test-threads=1
