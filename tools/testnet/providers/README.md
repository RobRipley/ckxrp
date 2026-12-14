# XRP-12 public Testnet provider checkpoint

**13 December 2026 · 21:45:04–21:45:05 UTC**

For the next sparse Testnet fixture, use **Ripple and Honeycluster as the deposit pair** and **XRPL Labs as the separate pinned reserve reader** against the existing Ripple primary. Ripple and Honeycluster reported longer ledger history. XRPL Labs reported coverage at the recent heights a pinned reserve check would use. Use Tatum as a low-volume comparison candidate. Its anonymous limit is five requests per minute. The recommendation assumes the deposit pair can retrieve the same historical Payments and that XRPL Labs answers a numeric, pinned `account_info` read. Missing history, incompatible method responses or evidence of a shared upstream would change the recommendation. [XRPL public server directory](https://xrpl.org/docs/tutorials/public-servers) · [Tatum free Testnet limit](https://freerpc.com/ripple)

## Public observations

One anonymous `server_info` and one pinned `ledger` request per endpoint returned HTTP 200 with normal certificate verification. All four reported `network_id: 1`, the documented XRPL Testnet ID, and server state `full`. Their validated tips agreed at **466,204** with hash `7375B446A9CF6070531E4CFDEF0F50EBCDBC60487EDCAC5801498F96C45ABF75` and reported ages of 1–2 seconds. The probe selected overlapping ledger **466,203**, closed at 21:45:01 UTC. All four replies marked it validated and returned hash `F968DD1C2CFEEC1FC5CF5DFCAEF623DD16777A256C83D3B10770303DCD1BFCA7` and the same parent hash. [XRPL network IDs](https://xrpl.org/docs/references/protocol/transactions/common-fields#networkid-field) · [Captured observations](xrp-12-2026-12-13.json)

| Documented operator | Public Testnet HTTPS endpoint | Reported node | Reported complete ledgers | Transport and visible edge |
| --- | --- | --- | --- | --- |
| Ripple | `https://s.altnet.rippletest.net:51234/` | `3.5.0-rc6`, `CURD`, `n9K8mtp6…` | 16,111–466,204 | HTTP/1.1, `xrpld-json-rpc`. Connected to `54.200.63.177` for `server_info` and `44.231.75.19` for `ledger`. |
| Honeycluster | `https://testnet.honeycluster.io/` | `3.5.0-rc1`, `abby`, `n9JiNi46…` | 32,570–466,204 | HTTP/2, `edge-gateway-prod`, `51.81.81.218`. |
| XRPL Labs | `https://testnet.xrpl-labs.com/` | `3.5.0`, `FLAG`, `n9KQM8va…` | 464,454–466,204 | HTTP/2, Cloudflare, `104.26.3.156`. |
| Tatum | `https://ripple-testnet.gateway.tatum.io` | `3.5.0`, `us-west1-14`, `n9MaQTmR…` | 4–466,204 | HTTP/2, `Via: 1.1 google`, `34.160.43.88`. |

All returned the native XRPL `result` envelope with the minter's existing `method` and `params` request format. Each ledger response used a numeric top-level `ledger_index` and a string index inside `ledger`, consistent with the default API v1 shape. All eight response bodies were 2,020 bytes or smaller. These samples establish host-side TLS and response compatibility for the two methods probed. Historical `tx`, pinned `account_info`, and IC outcall behavior have separate acceptance checks. The history ranges are server reports. [XRPL server_info fields](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/server-info-methods/server_info) · [XRPL ledger response format](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/ledger-methods/ledger)

## Independence assessment

The four advertised peer node keys differ, and the observed IPs and edge responses differ across operators. That is evidence of diversity at the observed interfaces. An edge can forward or cache responses, and a node key advertised by `server_info` does not bind a subsequent RPC response to the same backend. The sample leaves shared upstreams, retry routing, infrastructure failover, and operator control unverified. Hash agreement confirms the same sampled chain and height. All readers still rely on the same Testnet consensus and reset epoch. [Node identity fields](https://xrpl.org/docs/references/http-websocket-apis/public-api-methods/server-info-methods/server_info) · [XRPL parallel networks](https://xrpl.org/docs/concepts/networks-and-servers/parallel-networks)

Honeycluster documents load balancing, shared peering within its infrastructure, and early funding and bootstrap support from Ripple. Separately, Ripple documented a single full-history Testnet server failure before the November 25 reset. These are reasons to keep the Ripple–Honeycluster pairing provisional and recheck history and upstream provenance if the roles move beyond this fixture. Tatum also documents gateway routing among nodes. [Honeycluster infrastructure history](https://press.honeycluster.io/blog/where-it-all-began) · [November 2026 Testnet reset](https://xrpl.org/blog/2026/testnet-devnet-reset) · [Tatum public gateway](https://freerpc.com/ripple)

## Reproduce

```sh
python3 tools/testnet/providers/probe.py
```

The probe uses Python 3 and curl. It performs at most eight Testnet HTTPS POSTs with no retry or redirect and keeps two requests in flight at most. It prints UTC times, selected transport metadata, the reported node fields, and the validated hash groups. Every ledger request pins the newest common historical index derived from the sample and omits transaction expansion. Keep this as a manually invoked checkpoint and allow a minute between runs for the shared anonymous Tatum quota. The preserved JSON is a field-filtered report from the original run.
