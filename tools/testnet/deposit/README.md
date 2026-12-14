# XRP-10 Testnet deposit-verifier capture

On 2026-12-13 from 21:44:51 to 21:45:13 UTC, Ripple and XRPL Labs both returned a validated native XRP Payment that delivered **9,897 drops** with `tesSUCCESS`. Both operators reported network ID 1 and returned the same validated ledger, including the payment's transaction hash. The endpoints are listed in the [XRPL public server directory](https://xrpl.org/docs/tutorials/public-servers).

| Evidence | Value |
| --- | --- |
| Transaction | `306A6A8623516A9099F82FA83BBC7C82E85EEE121E98D61D751DE06086002F02` |
| Ledger index | `466193` |
| Ledger hash | `1A49F980933528D6F960B7DE059C4046DCC95F06C2CB4ABF1E53ED9B29A3CE21` |
| Ledger close | 2026-12-13 21:44:30 UTC |
| Destination tag | Absent in both responses |

[capture.json](capture.json) records the endpoint, operator, UTC request time, request body, HTTP status and original response body SHA-256 for each paired read. Its two `tx.response` entries keep the original API v1 flat and API v2 nested shapes and the payment fields needed for replay. Ledger and server information are excerpts. Ripple's `tx` response omitted the ledger hash. Both operators returned it in the separately pinned `ledger` reads, with the transaction included. See the [`tx` reference](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/transaction-methods/tx) and [`ledger` reference](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/ledger-methods/ledger).

Discovery used a validated ledger read followed by one Ripple `tx_history` request for the latest page. It selected a Payment with a native amount from that public history. Each operator then received one `tx`, one pinned `ledger`, and one `server_info` request. Both responded successfully, so the Tatum fallback was unused. [`tx_history` reference](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/transaction-methods/tx_history) · [`server_info` reference](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/server-info-methods/server_info)

## Offline replay

Run from the repository root.

```sh
cargo test --offline --locked -j 2 -p ckxrp-minter --lib --features independent-verification xrp_10 -- --nocapture
```

The replay runs the opt-in transaction transform and agreement check against the saved HTTP bodies. The original pair returns validated evidence for 9,897 drops. Changing the XRPL Labs response to 9,898 drops in memory returns pending. Both tests passed on the local worktree based on `1ecc5d96375160e651de05157142488477aaba82`.

This historical payment was unrelated to ckXRP custody, and the replay stopped at the evidence verdict. The pinned-ledger comparison was performed during capture. The Rust verifier compares the transaction hash and ledger index. One sample from two named endpoints leaves backend independence, availability over time, and live canister outcall behavior unverified.

## XRP-15 host investigation

The disposable canister returned pending for the XRP-10 payment during the earlier run. The host checks below ran separately on December 14, 2026, from 01:24:47 to 01:25:18 UTC. The default request matched the minter's JSON-RPC body with just `binary:false` and `transaction` under `params`. The v2 request added `api_version:2`. All three endpoints reported network ID 1. [Canister run log](../outcalls/xrp-15-2026-12-13.log) · [Host requests and response excerpts](host-check-2026-12-14.json)

| Testnet operator | Default request | Explicit v2 | Reported complete ledgers |
| --- | --- | --- | --- |
| Ripple | Validated flat response | Validated nested response | 16200–470447 |
| XRPL Labs | `txnNotFound` | `txnNotFound` | 468550–470447 |
| Honeycluster | Validated flat response | Validated nested response | 32570–470448 |

Ripple and Honeycluster both matched the original payment facts and returned the original ledger hash in v2. XRPL Labs also returned `lgrNotFound` for a `ledger` request pinned to 466193. Taken together, the host responses support unavailable history at XRPL Labs at the time of the checks. Switching its transaction request to v2 did not recover the sample. HTTP transport succeeded for all these reads. The canister run has its own evidence and the host results cannot identify which source or stage made that earlier ingress return pending. [XRPL transaction lookup reference](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/transaction-methods/tx) · [Retained ledger ranges](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/server-info-methods/server_info)

## Select a recent sample

Run once from the repository root just before staging the disposable probe.

```sh
python3 tools/testnet/deposit/select_recent.py
```

The selector reads one public Ripple history page, tries at most three native XRP Payment candidates with the default transaction request, and requires both Ripple and XRPL Labs to return identical validated payment facts. It pins each source to the selected ledger, checks transaction membership and ledger hash agreement, and requires the ledger to have closed within the last 15 minutes. It stops after at most nine requests with no retries. Each response is limited to 64 KiB, with a 5-second connection timeout and a 12-second request timeout. JSON goes to stdout. A failed selection exits nonzero without a usable sample.

At 01:26:39 UTC the selector produced a pair for ledger **470474** and **2,500,000 drops**. Use a fresh selector result immediately before the next run to keep Ripple and XRPL Labs as the deposit pair. Ripple and Honeycluster also corroborated the old sample from the host if retaining the fixed hash matters for a separate disposable run. [Recent payment capture](recent-2026-12-14.json)
