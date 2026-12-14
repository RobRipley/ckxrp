# XRP-15 disposable Testnet canister outcalls

Use Rust 1.92.0 with the `wasm32-unknown-unknown` target, the cached dependencies used by the regular PocketIC tests, and the pinned PocketIC 9.0.3 and stock ledger artifacts. The runner checks the local artifacts before staging and builds offline with two Cargo jobs.

```sh
tools/testnet/outcalls/run.sh --live-testnet
```

This explicit opt-in starts a fresh application subnet and makes real Testnet requests. PocketIC's replica HTTP adapter performs them in automatic progress mode. The host test submits ingress to its loopback control endpoint, and it observes pending canister outcalls and reads the canister replies. It creates no HTTP gateway for the canisters. The runner ends automatic progress before the existing withdrawal timer is due and deletes the staged workspace and Wasm on exit. [PocketIC live outcall behavior](https://github.com/dfinity/ic/blob/master/packages/pocket-ic/HOWTO.md#live-mode-1)

The staging script copies the workspace manifests, known minter and XRPL core sources, the two governance-only probe modules, and the pinned host test inputs. It adds the two module declarations and substitutes the four exact URLs below in the disposable sources. The regular source keeps its `.invalid` addresses, and the regular replay harness keeps its mocked responses. The live test uses synthetic local principals and hard-codes `test_key_1` for initialization. It checks the governance guard on both probes before enabling automatic progress.

| Read | Primary | Second reader | Fixed public input |
| --- | --- | --- | --- |
| Historical deposit `tx` | Ripple `s.altnet.rippletest.net:51234` | XRPL Labs `testnet.xrpl-labs.com` | XRP-10 payment in validated ledger 466,193, expected 9,897 drops delivered |
| Reserve `account_info` | Ripple `s.altnet.rippletest.net:51234` | Honeycluster `testnet.honeycluster.io` | XRP-11 public protocol genesis account. Read the current validated index from Ripple and pin the Honeycluster read to that index. |

The two probes call the feature-enabled verification functions directly. Their results are evidence verdicts. The driver compares public minter state and stock ledger supply, log length, and balances before and after the live window.

## Observed run

The sole live window ran on **14 December 2026, 00:55:32–00:55:35 UTC** (13 December Pacific). The installed Wasm SHA256 was `0a142dd9e250f430f404986d29dd1a200350b8e34ec28cb8cb89a0886814784a` from HEAD `1ecc5d96375160e651de05157142488477aaba82` plus the local source recorded in the log. PocketIC client 9.0.2 used server 9.0.3. The two local canisters were minter `lxzze-o7777-77777-aaaaa-cai` and ledger `lqy7q-dh777-77777-aaaaq-cai`. [Build inputs and run log](xrp-15-2026-12-13.log)

| Probe | Canister result |
| --- | --- |
| Reserve | **Passed.** Ripple and Honeycluster agreed on validated ledger **469,874** and **184,927,982 drops** for the fixed public genesis account. The verifier requires both validated reads to agree at the same index. |
| Deposit | **Pending.** The live verifier could not establish two matching validated observations of the fixed XRP-10 payment in ledger **466,193**. The overall run exited as failed because it requires both paths to pass. |

Both unauthorized ingress calls were rejected. The live window closed before the withdrawal timer. Public minter state stayed unchanged, with zero tags and events. The stock ledger retained zero supply, zero minting and governance balances, and an empty transaction log. Both authorized ingress calls returned. The passive pending-request sample was empty, so the run records the configured route and the final verifier results, without per-origin raw HTTP responses.

The historical payment was **3,681 ledgers** behind the reserve sample when the first live probes ran. XRPL Labs had previously advertised about 1,751 complete ledgers, so historical retention was a plausible cause. The XRP-10 host capture also explicitly requested API v2 from XRPL Labs, while the staged minter uses its regular `tx` request with the server's default API version. The first live result exposed only the combined pending verdict. [Provider history ranges](../providers/README.md#public-observations) · [Historical transaction capture](../deposit/capture.json)

## Staged per-origin follow-up

The current runner reproduces the original pair with `--live-testnet`. The staged diagnostics use the same `tx` request builder, normalizer and agreement function as the minter. A separate transform context wraps the original normalized bytes with the HTTP status, response body size, RPC error code, validation and response shape. The disposable update logs those details and returns the original normalized bytes to the agreement function. It records disagreements by field. If the verifier stops on the primary result, it reads the skipped origin solely for diagnostics and keeps the original verdict. The wrapper is local instrumentation and its diagnostic fields are not part of the verifier comparison.

`--live-testnet-tatum` is a separate opt-in profile for checking the same fixed historical payment against Ripple and Tatum. The only route change is the second deposit origin. Ripple and Honeycluster remain the reserve pair. Tatum previously reported wider Testnet ledger coverage and publishes a five-request-per-minute anonymous limit. [Provider observations](../providers/README.md#public-observations) · [Tatum Testnet endpoint and limit](https://freerpc.com/ripple)

### Original pair reproduced

On **14 December 2026 at 01:29:40–01:29:42 UTC** (13 December Pacific), the staged Wasm `6527a98ab9cc2c8a3c9b040eabfc6e9e57766fec92bfd7567c3b4940c80d94e8` returned pending through the same verifier path. Ripple returned HTTP 200, 1,605 bytes, and matching validated evidence for **9,897 drops** at ledger **466,193**. XRPL Labs returned HTTP 200, 234 bytes, and RPC `txnNotFound`. Its response produced no normalized evidence. Both bodies were within the 65,536-byte cap. The verifier consumed both reads and withheld acceptance. The capture establishes that XRPL Labs could not find this transaction during the run. It leaves the underlying retention or backend cause unresolved. Ripple and Honeycluster agreed on **184,927,982 drops** in the public genesis account at ledger **470,542**. [Original-pair diagnostic log](xrp-15-original-diagnostics-2026-12-13.log)

### Alternate pair passed

On **14 December 2026 at 01:32:25–01:32:27 UTC** (13 December Pacific), staged Wasm `8e66d4d2d36cea5a9daa78f5c4f66e04f51af98984592316017093e8c421daf0` accepted the same payment through Ripple and Tatum. Both live responses returned HTTP 200 with 1,605-byte bodies. Both normalized to validated evidence matching the requested hash at ledger **466,193**, with **9,897 drops** delivered, `tesSUCCESS`, and agreement on all payment fields. Ripple and Honeycluster also agreed on **184,927,982 drops** at validated ledger **470,594**. The paired Testnet check passed. The build input hashes match the original diagnostic run and the staged second deposit URL is the only route difference. [Alternate-pair diagnostic log](xrp-15-tatum-diagnostics-2026-12-13.log)

Each run confirmed both governance guards and ended automatic progress before the withdrawal timer. Minter status was unchanged with zero tags and events. Both freshly installed stock ledgers retained zero supply, zero minting and governance balances, and empty transaction logs. The alternate result verifies the live evidence check for one historical payment. Backend independence, sustained availability, actual custody, minting, and deployed-canister behavior remain unverified.
