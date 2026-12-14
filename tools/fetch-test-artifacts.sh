#!/usr/bin/env bash
# Fetch the pinned local-replica inputs into an ignored directory.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
out="$root/target/pocketic-artifacts"
ic_commit=$(cat "$root/ledger/.ic-commit")
pocket_ic_version=9.0.3

case "$(uname -m)" in
  arm64|aarch64) arch=arm64 ;;
  x86_64) arch=x86_64 ;;
  *) echo "unsupported arch $(uname -m)" >&2; exit 1 ;;
esac
case "$(uname -s)" in
  Darwin) os=darwin ;;
  Linux) os=linux ;;
  *) echo "unsupported os $(uname -s)" >&2; exit 1 ;;
esac
mkdir -p "$out"
stage=$(mktemp -d "$out/fetch.XXXXXX")
trap 'rm -rf "$stage"' EXIT

curl --fail --silent --show-error --location -o "$stage/pocket-ic.gz" \
  "https://github.com/dfinity/pocketic/releases/download/$pocket_ic_version/pocket-ic-$arch-$os.gz"
gzip -dc "$stage/pocket-ic.gz" > "$stage/pocket-ic"
chmod +x "$stage/pocket-ic"
[[ $("$stage/pocket-ic" --version) == "pocket-ic-server $pocket_ic_version" ]]

curl --fail --silent --show-error --location -o "$stage/ic-icrc1-ledger.wasm.gz" \
  "https://download.dfinity.systems/ic/$ic_commit/canisters/ic-icrc1-ledger.wasm.gz"
gzip -t "$stage/ic-icrc1-ledger.wasm.gz"
mv "$stage/pocket-ic" "$stage/ic-icrc1-ledger.wasm.gz" "$out/"
shasum -a 256 "$out/pocket-ic" "$out/ic-icrc1-ledger.wasm.gz"
echo "Run tools/run-pocketic-e2e.sh smoke."
