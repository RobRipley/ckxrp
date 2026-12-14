#!/usr/bin/env python3
"""Read and compare public XRPL Testnet server_info and ledger headers."""

import json
import os
import re
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

PROVIDERS = (
    ("Ripple", "https://s.altnet.rippletest.net:51234/"),
    ("Honeycluster", "https://testnet.honeycluster.io/"),
    ("XRPL Labs", "https://testnet.xrpl-labs.com/"),
    ("Tatum", "https://ripple-testnet.gateway.tatum.io"),
)
HEADERS = {"server", "via", "age", "x-cache", "retry-after", "ratelimit", "x-ratelimit-limit", "x-ratelimit-remaining"}
TESTNET_ID = 1


def utc_now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def rpc(provider, method, params):
    operator, url = provider
    call = {"method": method, "params": [params]}
    capture = {"request_utc": utc_now(), "operator": operator, "url": url, "request": call}
    with tempfile.TemporaryDirectory() as directory:
        body = Path(directory, "body")
        headers = Path(directory, "headers")
        response = subprocess.run(
            [
                "curl", "--disable", "--silent", "--show-error", "--proto", "=https",
                "--tlsv1.2", "--connect-timeout", "6", "--max-time", "12",
                "--max-filesize", "65536", "--header", "Content-Type: application/json",
                "--output", str(body), "--dump-header", str(headers),
                "--write-out", "%{http_code}\t%{http_version}\t%{ssl_verify_result}\t"
                "%{content_type}\t%{remote_ip}\t%{size_download}",
                "--data-binary", json.dumps(call, separators=(",", ":")), url,
            ],
            capture_output=True, text=True, check=False,
        )
        fields = ("http_status", "http_version", "tls_verify_result", "content_type", "remote_ip", "response_bytes")
        capture.update(zip(fields, response.stdout.split("\t")))
        capture["completed_utc"] = utc_now()
        capture["curl_exit"] = response.returncode
        if response.returncode:
            capture["transport_error"] = response.stderr.strip()[:300]
            return capture, {}
        if headers.exists():
            capture["edge_headers"] = {
                name.lower(): value.strip()
                for line in headers.read_text(errors="replace").splitlines()
                if ":" in line
                for name, value in [line.split(":", 1)]
                if name.lower() in HEADERS
            }
        try:
            payload = json.loads(body.read_bytes())
        except (OSError, ValueError):
            capture["rpc_error"] = "response is not JSON"
            return capture, {}
    if not isinstance(payload, dict):
        capture["rpc_error"] = "response is not a JSON object"
        return capture, {}
    capture["top_level_keys"] = sorted(payload)
    result = payload.get("result")
    result = result if isinstance(result, dict) else {}
    error = payload.get("error") or result.get("error")
    if error:
        capture["rpc_error"] = str(error)[:300]
    if capture.get("http_status") != "200" or error or result.get("status") not in (None, "success"):
        return capture, {}
    capture["result_status"] = result.get("status")
    return capture, result


def positive_int(value):
    if type(value) is int or isinstance(value, str) and re.fullmatch(r"[0-9]{1,10}", value):
        return int(value) if int(value) > 0 else None
    return None


def server_info(provider):
    capture, response = rpc(provider, "server_info", {})
    info = response.get("info")
    if isinstance(info, dict):
        capture["info"] = {
            field: info[field]
            for field in (
                "network_id", "build_version", "clio_version", "rippled_version", "hostid",
                "pubkey_node", "server_state", "complete_ledgers", "validated_ledger",
            )
            if field in info
        }
    return capture


def eligible_network(info):
    network = info.get("network_id")
    return network is None or positive_int(network) == TESTNET_ID


def common_index(infos):
    """Find a historical height in the reported complete-ledger ranges."""
    ranges = []
    for observation in infos:
        info = observation.get("info", {})
        validated = info.get("validated_ledger", {})
        if not isinstance(validated, dict):
            continue
        height = positive_int(validated.get("seq"))
        if not height or height <= 1 or not eligible_network(info):
            continue
        history = []
        for entry in str(info.get("complete_ledgers", "")).split(","):
            match = re.fullmatch(r"(\d+)(?:-(\d+))?", entry)
            if match:
                start, end = int(match[1]), int(match[2] or match[1])
                if start <= min(end, height - 1):
                    history.append((start, min(end, height - 1)))
        if not history and info.get("complete_ledgers") in (None, ""):
            history = [(1, height - 1)]
        if history:
            ranges.append(history)
    if len(ranges) < 2:
        return None
    # The latest common point, when one exists, is an upper bound of one range.
    candidates = {end for history in ranges for _, end in history}
    return max(
        (index for index in candidates if all(any(start <= index <= end for start, end in history) for history in ranges)),
        default=None,
    )


def ledger(provider, index):
    capture, result = rpc(provider, "ledger", {"ledger_index": index, "transactions": False, "expand": False})
    if result:
        nested = result.get("ledger")
        nested = nested if isinstance(nested, dict) else {}
        outer_index = result.get("ledger_index")
        inner_index = nested.get("ledger_index")
        outer_hash = result.get("ledger_hash")
        inner_hash = nested.get("ledger_hash")
        indexes = [value for value in (outer_index, inner_index) if value is not None]
        hashes = [value for value in (outer_hash, inner_hash) if value is not None]
        capture["ledger"] = {
            "validated": result.get("validated"),
            "outer_index": outer_index,
            "inner_index": inner_index,
            "outer_hash": outer_hash,
            "inner_hash": inner_hash,
            "parent_hash": nested.get("parent_hash"),
            "close_time_human": nested.get("close_time_human"),
        }
        if (
            result.get("validated") is True
            and indexes and all(positive_int(value) == index for value in indexes)
            and hashes and all(isinstance(value, str) and re.fullmatch(r"[0-9A-Fa-f]{64}", value) for value in hashes)
            and len({value.upper() for value in hashes}) == 1
        ):
            capture["validated_hash_at_requested_index"] = hashes[0].upper()
    return capture


def main():
    started = utc_now()
    with ThreadPoolExecutor(max_workers=2) as pool:
        infos = list(pool.map(server_info, PROVIDERS))
        index = common_index(infos)
        eligible = [
            provider for provider, observation in zip(PROVIDERS, infos)
            if eligible_network(observation.get("info", {}))
            and observation.get("http_status") == "200"
            and not observation.get("curl_exit")
        ]
        ledgers = list(pool.map(lambda provider: ledger(provider, index), eligible)) if index else []
    groups = {}
    for observation in ledgers:
        digest = observation.get("validated_hash_at_requested_index")
        if digest:
            groups.setdefault(digest, []).append(observation["operator"])
    report = {
        "started_utc": started,
        "finished_utc": utc_now(),
        "proxy_environment_present": any(
            os.environ.get(key) for key in ("HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy")
        ),
        "server_info": infos,
        "requested_overlapping_index": index,
        "ledger_headers": ledgers,
        "validated_hash_groups": groups,
    }
    print(json.dumps(report, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
