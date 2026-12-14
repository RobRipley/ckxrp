#!/usr/bin/env python3
"""Select one recent XRPL Testnet payment corroborated by Ripple and XRPL Labs."""

from datetime import datetime, timezone
from hashlib import sha256
import json
import re
import subprocess
import sys


RIPPLE = ("Ripple", "https://s.altnet.rippletest.net:51234/")
XRPL_LABS = ("XRPL Labs", "https://testnet.xrpl-labs.com/")
MAX_CANDIDATES = 3
MAX_AGE_SECONDS = 900
MAX_RESPONSE_BYTES = 65_536
HASH = re.compile(r"[0-9a-fA-F]{64}")
ADDRESS = re.compile(r"r[1-9A-HJ-NP-Za-km-z]{24,34}")
DROPS = re.compile(r"[1-9][0-9]{0,19}")


def read_rpc(provider, method, **params):
    operator, url = provider
    request = {"method": method, "params": [params]}
    started = datetime.now(timezone.utc).isoformat(timespec="seconds")
    result = subprocess.run(
        [
            "curl", "--disable", "--silent", "--show-error", "--proto", "=https",
            "--tlsv1.2", "--connect-timeout", "5", "--max-time", "12",
            "--max-filesize", str(MAX_RESPONSE_BYTES),
            "--header", "Content-Type: application/json",
            "--data", json.dumps(request, separators=(",", ":"), sort_keys=True),
            "--write-out", "\n%{http_code}", url,
        ],
        capture_output=True,
    )
    if result.returncode:
        message = result.stderr.decode(errors="replace").strip()
        raise ValueError(f"{operator} {method} transport failed ({result.returncode}): {message}")
    body, _, status = result.stdout.rpartition(b"\n")
    if status != b"200":
        raise ValueError(f"{operator} {method} returned HTTP {status.decode(errors='replace')}")
    if len(body) > MAX_RESPONSE_BYTES:
        raise ValueError(f"{operator} {method} exceeded the response limit")
    response = json.loads(body)["result"]
    if not isinstance(response, dict):
        raise ValueError(f"{operator} {method} did not return a result object")
    if response.get("status") != "success" and not (
        method == "tx" and response.get("error") == "txnNotFound"
    ):
        raise ValueError(f"{operator} {method} returned {response.get('error', 'no success status')}")
    record = {
        "operator": operator,
        "endpoint": url,
        "requested_at_utc": started,
        "request": request,
        "http_status": 200,
        "raw_body_sha256": sha256(body).hexdigest(),
    }
    return response, record


def candidates(history):
    seen = set()
    for item in history[:20]:
        tx_hash = item.get("hash", "")
        amount = item.get("Amount")
        if (
            item.get("TransactionType") == "Payment"
            and isinstance(amount, str) and DROPS.fullmatch(amount)
            and isinstance(tx_hash, str) and HASH.fullmatch(tx_hash)
            and tx_hash.upper() not in seen
        ):
            seen.add(tx_hash.upper())
            yield tx_hash.upper()
            if len(seen) == MAX_CANDIDATES:
                return


def payment(result, expected_hash):
    if result.get("validated") is not True or result.get("status") != "success":
        return None
    fields = result.get("tx_json", result)
    meta = result.get("meta", {})
    if not isinstance(fields, dict) or not isinstance(meta, dict):
        return None
    actual_hash = result.get("hash", fields.get("hash", ""))
    index = result.get("ledger_index")
    tag = fields.get("DestinationTag")
    amount = meta.get("delivered_amount")
    if (
        not isinstance(actual_hash, str) or actual_hash.upper() != expected_hash
        or type(index) is not int or not 0 < index < (1 << 32)
        or fields.get("TransactionType") != "Payment"
        or not all(
            isinstance(fields.get(field), str) and ADDRESS.fullmatch(fields[field])
            for field in ("Account", "Destination")
        )
        or ("DestinationTag" in fields and (type(tag) is not int or not 0 <= tag < (1 << 32)))
        or meta.get("TransactionResult") != "tesSUCCESS"
        or not isinstance(amount, str) or not DROPS.fullmatch(amount)
    ):
        return None
    return {
        "hash": expected_hash,
        "ledger_index": index,
        "validated": True,
        **{field: fields[field] for field in ("TransactionType", "Account", "Destination")},
        **({"DestinationTag": tag} if "DestinationTag" in fields else {}),
        "meta": {"TransactionResult": "tesSUCCESS", "delivered_amount": amount},
    }


def pinned_ledger(provider, facts):
    result, record = read_rpc(
        provider, "ledger", api_version=2, ledger_index=facts["ledger_index"],
        transactions=True, expand=False,
    )
    ledger = result["ledger"]
    ledger_hash = result.get("ledger_hash", "")
    if (
        result.get("validated") is not True
        or result.get("ledger_index") != facts["ledger_index"]
        or not isinstance(ledger_hash, str) or not HASH.fullmatch(ledger_hash)
        or ledger.get("ledger_hash") != ledger_hash
        or facts["hash"] not in ledger.get("transactions", [])
    ):
        raise ValueError(f"{provider[0]} did not corroborate the transaction's validated ledger")
    closed_at = datetime.fromisoformat(ledger["close_time_iso"])
    age = (datetime.now(timezone.utc) - closed_at).total_seconds()
    if not -30 <= age <= MAX_AGE_SECONDS:
        raise ValueError(f"ledger {facts['ledger_index']} close is outside the 15-minute sample window")
    record["response_excerpt"] = {
        "validated": True,
        "ledger_index": facts["ledger_index"],
        "ledger_hash": ledger_hash,
        "close_time_iso": ledger["close_time_iso"],
        "matched_transaction": facts["hash"],
    }
    return record


def tx_excerpt(result):
    identity = ("hash", "validated", "ledger_index", "ledger_hash")
    fields = ("TransactionType", "Account", "Destination", "DestinationTag", "Amount", "DeliverMax")
    excerpt = {key: result[key] for key in identity + fields if key in result}
    if "tx_json" in result:
        excerpt["tx_json"] = {
            key: result["tx_json"][key] for key in identity + fields if key in result["tx_json"]
        }
    excerpt["meta"] = {
        key: result["meta"][key] for key in ("TransactionResult", "delivered_amount")
    }
    return {"result": excerpt}


def select():
    history, discovery = read_rpc(RIPPLE, "tx_history", api_version=1, start=0)
    for tx_hash in candidates(history["txs"]):
        ripple, first = read_rpc(RIPPLE, "tx", binary=False, transaction=tx_hash)
        facts = payment(ripple, tx_hash)
        if facts is None:
            continue
        labs, second = read_rpc(XRPL_LABS, "tx", binary=False, transaction=tx_hash)
        if payment(labs, tx_hash) != facts:
            continue
        ledgers = [pinned_ledger(provider, facts) for provider in (RIPPLE, XRPL_LABS)]
        first_ledger, second_ledger = (record["response_excerpt"] for record in ledgers)
        if first_ledger != second_ledger:
            raise ValueError("providers disagree on the validated ledger hash or close time")
        for result, record in ((ripple, first), (labs, second)):
            record["response_excerpt"] = tx_excerpt(result)
        return {
            "network": "XRPL Testnet",
            "payment": facts,
            "discovery": discovery,
            "transactions": [first, second],
            "ledgers": ledgers,
        }
    raise ValueError("no corroborated native XRP Payment among the bounded recent candidates")


if __name__ == "__main__":
    try:
        print(json.dumps(select(), indent=2))
    except (KeyError, TypeError, ValueError, OSError) as error:
        sys.exit(f"No sample selected: {error}")
