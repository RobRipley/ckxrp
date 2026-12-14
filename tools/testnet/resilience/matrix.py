#!/usr/bin/env python3
"""Run the ckXRP provider resilience checks against saved evidence and host tests."""

import hashlib
import json
import re
import subprocess
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
TESTNET = ROOT / "tools/testnet"
CAPTURES = (
    "deposit/capture.json",
    "reserve/capture-466184.json",
    "providers/xrp-12-2026-12-13.json",
    "outcalls/xrp-15-2026-12-13.log",
)

GROUPS = {
    "verification_experiments::xrp_07": (
        "disputes_and_malformed_evidence_remain_retryable",
        "missing_response_stays_pending_then_retries_and_deduplicates",
    ),
    "xrpl::rpc::independent_deposit::testnet_replay": (
        "xrp_10_accepts_agreed_testnet_payment_evidence",
        "xrp_10_keeps_paired_testnet_payment_pending_on_amount_mismatch",
    ),
    "reserve_verification::tests": (
        "testnet_reserve_capture_agrees_and_a_one_drop_change_is_disputed",
        "either_source_must_return_validated_evidence_for_the_requested_account",
        "secondary_must_match_the_primary_ledger_and_balance",
    ),
    "management::tests": (
        "missing_or_disputed_reserve_evidence_preserves_the_breach_streak",
        "reconcile_skips_when_validated_ledger_regresses",
        "surplus_does_not_clear_the_underbacking_streak",
    ),
}


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def reported_ranges(complete_ledgers):
    if complete_ledgers in (None, "empty"):
        return []
    ranges = []
    for part in complete_ledgers.split(","):
        match = re.fullmatch(r"([0-9]+)(?:-([0-9]+))?", part)
        require(match is not None, f"unrecognized complete_ledgers range: {part!r}")
        low, high = int(match[1]), int(match[2] or match[1])
        require(0 < low <= high, f"invalid complete_ledgers range: {part!r}")
        ranges.append((low, high))
    return ranges


def history_check(deposit, providers, live_log):
    payment_index = deposit["ledger_index"]
    print(f"Saved complete_ledgers coverage for the XRP-10 payment ({payment_index}):")
    coverage = {}
    labs = None
    for sample in providers["server_info"]:
        operator = sample["operator"]
        info = sample["info"]
        require(info["network_id"] == deposit["network_id"] == 1, "expected XRPL Testnet")
        ranges = reported_ranges(info.get("complete_ledgers"))
        coverage[operator] = any(low <= payment_index <= high for low, high in ranges)
        label = "covered" if coverage[operator] else "outside reported coverage"
        print(f"  {operator}: {label} ({info['complete_ledgers']})")
        if operator == "XRPL Labs":
            labs = ranges

    require(labs is not None and len(labs) == 1, "expected the recorded XRPL Labs window")
    require(coverage["Ripple"] and coverage["XRPL Labs"], "original deposit pair lacked coverage")
    require(
        f'live_deposit Err("pending for {deposit["transaction_hash"]}:' in live_log,
        "expected the XRP-15 pending verdict for this payment",
    )
    live_reserve = re.search(
        r'^XRP-15 live_reserve Ok\(".+ ledger_index=(\d+) ', live_log, re.M
    )
    require(live_reserve is not None, "expected the XRP-15 corroborated reserve ledger")
    live_index = int(live_reserve[1])
    low, high = labs[0]
    observed_width = high - low + 1
    projected_low = live_index - observed_width + 1
    require(projected_low > payment_index, "fixed-width rolling-window control should miss payment")
    print(f"XRP-15 reserve height {live_index}: payment was {live_index - payment_index} ledgers older.")
    print(
        f"Synthetic history gap: rolling the observed {observed_width}-ledger XRPL Labs width "
        f"to {live_index} would start at {projected_low}, above the payment."
    )
    print("XRP-15 did not measure XRPL Labs' live range or record its response; the cause is unknown.")


def run_group(test_filter, expected):
    command = [
        "cargo", "test", "--offline", "--locked", "-j", "2", "-p", "ckxrp-minter",
        "--lib", "--features", "independent-verification", "--color", "never", test_filter,
    ]
    print(f"\n$ {' '.join(command)}", flush=True)
    result = subprocess.run(
        command, cwd=ROOT, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT
    )
    print(result.stdout, end="", flush=True)
    result.check_returncode()
    # Cargo exits successfully even with zero matching tests. Require the named cases.
    for name in expected:
        require(f"test {test_filter}::{name} ... ok" in result.stdout, f"missing passing test: {name}")


def main():
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    print(f"Source HEAD {revision}; tests use the current checkout, including local changes.")
    captured = {}
    for name in CAPTURES:
        captured[name] = (TESTNET / name).read_bytes()
        print(f"{hashlib.sha256(captured[name]).hexdigest()}  tools/testnet/{name}")
    history_check(
        json.loads(captured[CAPTURES[0]]),
        json.loads(captured[CAPTURES[2]]),
        captured[CAPTURES[3]].decode(),
    )
    for test_filter, names in GROUPS.items():
        run_group(test_filter, names)
    print("XRP-16 offline matrix passed.")


if __name__ == "__main__":
    main()
