#!/usr/bin/env python3
"""Copy the audited inputs and patch only disposable XRP-15 sources."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
OUTCALLS = Path("tools/testnet/outcalls")
CORE = Path("crates/minter/src")
RIPPLE = "https://s.altnet.rippletest.net:51234/"
LABS = "https://testnet.xrpl-labs.com/"
HONEYCLUSTER = "https://testnet.honeycluster.io/"
TATUM = "https://ripple-testnet.gateway.tatum.io"
ROUTES = {
    CORE / "xrpl/rpc/independent_deposit.rs": [
        ("FIRST_URL", "https://deposit-a.invalid/", RIPPLE),
        ("SECOND_URL", "https://deposit-b.invalid/", LABS),
    ],
    CORE / "reserve_verification.rs": [
        ("PRIMARY_URL", "https://reserve-primary.invalid/", RIPPLE),
        ("SECONDARY_URL", "https://reserve-c.invalid/", HONEYCLUSTER),
    ],
}
PEERS = ("live_deposit", "live_reserve")


def check_capture_routes(profile):
    deposit = json.loads((ROOT / "tools/testnet/deposit/capture.json").read_bytes())
    assert deposit["network_id"] == 1
    assert [(row["operator"], row["endpoint"]) for row in deposit["sources"]] == [
        ("Ripple", RIPPLE), ("XRPL Labs", LABS),
    ]
    reserve = json.loads((ROOT / "tools/testnet/reserve/capture-466184.json").read_bytes())
    assert reserve["network"] == "XRPL Testnet"
    assert (reserve["primary"]["operator"], reserve["primary"]["endpoint"]) == ("Ripple", RIPPLE)
    assert (reserve["secondary"]["operator"], reserve["secondary"]["endpoint"]) == (
        "Honeycluster", HONEYCLUSTER,
    )
    if profile == "tatum":
        providers = json.loads((ROOT / "tools/testnet/providers/xrp-12-2026-12-13.json").read_bytes())
        tatum, = [row for row in providers["server_info"] if row["operator"] == "Tatum"]
        assert tatum["url"] == TATUM and tatum["info"]["network_id"] == 1


def replace_once(path, original, replacement):
    text = path.read_text()
    if text.count(original) != 1:
        raise SystemExit(f"Expected one exact substitution in {path}: {original}")
    path.write_text(text.replace(original, replacement))


def stage_diagnostics(destination):
    rpc = destination / CORE / "xrpl/rpc.rs"
    replace_once(
        rpc,
        "pub(crate) mod independent_deposit;",
        "pub(crate) mod independent_deposit;\npub(crate) mod deposit_diagnostics;",
    )
    replace_once(
        rpc,
        "pub fn transform_tx(args: TransformArgs) -> HttpResponse {",
        """pub fn transform_tx(args: TransformArgs) -> HttpResponse {
    if args.context == deposit_diagnostics::CONTEXT {
        return deposit_diagnostics::transform(args);
    }""",
    )
    replace_once(
        rpc,
        """    Ok(independent_deposit::fetch(tx_hash, |url| {
        let mut request = tx_request(&xrp_schnorr_key_name(), tx_hash);
        request.url = url.into();
        if let Some(transform) = request.transform.as_mut() {
            transform.context = independent_deposit::TRANSFORM_CONTEXT.to_vec();
        }
        outcall_read(request, TX_CYCLES)
    })
    .await)
}""",
        """    Ok(independent_deposit::fetch(tx_hash, |url| {
        outcall_read(independent_deposit_request(tx_hash, url), TX_CYCLES)
    })
    .await)
}

fn independent_deposit_request(tx_hash: &str, url: &str) -> CanisterHttpRequestArgument {
    let mut request = tx_request(&xrp_schnorr_key_name(), tx_hash);
    request.url = url.into();
    if let Some(transform) = request.transform.as_mut() {
        transform.context = independent_deposit::TRANSFORM_CONTEXT.to_vec();
    }
    request
}""",
    )
    deposit = destination / CORE / "xrpl/rpc/independent_deposit.rs"
    replace_once(deposit, "const SECOND_URL:", "pub(super) const SECOND_URL:")


def copy_inputs(destination, mapping):
    for source, staged in sorted(mapping.items()):
        read_from = ROOT / source
        if not read_from.is_file() or read_from.resolve() != read_from:
            raise SystemExit(f"Missing or linked input: {source}")
        data = read_from.read_bytes()
        write_to = destination / staged
        write_to.parent.mkdir(parents=True, exist_ok=True)
        write_to.write_bytes(data)
        print(f"input {hashlib.sha256(data).hexdigest()} {source}")


def stage(destination, profile):
    check_capture_routes(profile)
    tracked = subprocess.check_output(
        ["git", "ls-files", "-z", "--", "Cargo.toml", "Cargo.lock", "crates/minter", "crates/xrpl-core"],
        cwd=ROOT,
    ).decode().split("\0")
    inputs = {Path(path): Path(path) for path in tracked if path}
    for path in (*ROUTES, CORE / "verification_experiments.rs"):
        inputs[path] = path
    for module in PEERS:
        inputs[OUTCALLS / f"{module}.rs"] = CORE / f"{module}.rs"
    inputs[OUTCALLS / "deposit_diagnostics.rs"] = CORE / "xrpl/rpc/deposit_diagnostics.rs"
    for name in ("Cargo.toml", "Cargo.lock"):
        input_path = Path("tools/pocketic") / name
        inputs[input_path] = input_path
    inputs[OUTCALLS / "driver.rs"] = Path("tools/pocketic/tests/live.rs")
    copy_inputs(destination, inputs)

    for filename, replacements in ROUTES.items():
        path = destination / filename
        text = path.read_text()
        for name, previous, target in replacements:
            if profile == "tatum" and name == "SECOND_URL":
                target = TATUM
            original = f'const {name}: &str = "{previous}";'
            if text.count(original) != 1:
                raise SystemExit(f"Expected one exact substitution for {filename} {name}")
            text = text.replace(original, f'const {name}: &str = "{target}";')
            print(f"outcall route {filename} {name} {target}")
        path.write_text(text)

    root = destination / CORE / "lib.rs"
    lib = root.read_text()
    for module in PEERS:
        assert f"mod {module};" not in lib
        source = (destination / CORE / f"{module}.rs").read_text()
        assert f"async fn {module}() -> Result<String, String>" in source
        assert "#[ic_cdk::update]" in source and "crate::require_governance()?;" in source
    key_config = (destination / CORE / "xrpl/config.rs").read_text()
    assert 'pub fn xrp_schnorr_key_name() -> String {\n    "test_key_1".to_string()\n}' in key_config
    assert 'const WITHDRAW_DRIVE_INTERVAL_SECS: u64 = 15;' in lib
    anchor = "pub mod clients;\n"
    assert lib.count(anchor) == 1
    root.write_text(lib.replace(anchor, "mod live_deposit;\nmod live_reserve;\n" + anchor))
    stage_diagnostics(destination)
    print("staged two guarded no-argument entry points with test_key_1")


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[2] not in ("original", "tatum"):
        raise SystemExit("usage: stage.py <new workspace directory> <original|tatum>")
    workspace = Path(sys.argv[1])
    workspace.mkdir(mode=0o700, exist_ok=False)
    stage(workspace, sys.argv[2])
