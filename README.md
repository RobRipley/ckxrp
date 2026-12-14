# ckXRP

Chain-key wrapped XRP on the Internet Computer: a 1:1-backed ICRC-1/2/3 token
whose real XRP is custodied on the XRP Ledger by a minter canister using
threshold Ed25519 (no bridge, no off-chain custodian — the IC subnet holds the
keys).

- Deposit native XRP → mint ckXRP 1:1.
- Burn ckXRP → withdraw native XRP.
- That's it. **No CDP, no collateral ratio, no liquidation** — ckXRP is just a
  faithful wrapper. (Any protocol, including Rumi, can later use ckXRP as an
  ordinary ICRC token; this repo is independent of Rumi.)

Modeled on DFINITY's ckBTC / ckETH (a `minter` canister + a standard ICRC-1
`ledger` canister), adapted to the account-based XRPL.

See [docs/SPEC.md](docs/SPEC.md) for the architecture, the XRPL security traps,
the threat model, and the build phases.

## Status

**Experimental and unaudited. Do not send real funds.**

The default minter uses a single XRPL source. The opt-in
`independent-verification` feature compares two responses before crediting a
deposit. Agreement alone cannot establish that the providers have independent
upstreams.

- [Live Testnet reads](tools/testnet/outcalls/README.md) used a disposable local
  minter to check a historical payment and a public account balance.
- [Local ledger and upgrade tests](docs/POCKETIC_E2E.md) used mocked XRPL
  responses and a stock ICRC ledger. The tests cover conflicting payment
  amounts, simulated lost replies and recovery across upgrades. Legacy pending
  deposits with unknown mint history remain held for reconciliation.
- [Reserve display and local demo](frontend/README.md) show how to interpret
  reserve observations.

Run the minter library tests in both configurations with Cargo.

```sh
cargo test --locked -p ckxrp-minter --lib
cargo test --locked -p ckxrp-minter --lib --features independent-verification
```

Published test logs use `$REPO` and `$TMPDIR` for local paths. Frozen input
archives retain their original hashes.

- **Design + decisions:** [docs/superpowers/specs/2026-06-16-ckxrp-minter-design.md](docs/superpowers/specs/2026-06-16-ckxrp-minter-design.md)
- **Threat model:** [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md)
- **Audit prep / build & verify:** [docs/AUDIT_PREP.md](docs/AUDIT_PREP.md)

What's implemented: the golden-vector-locked XRPL primitives (`crates/xrpl-core`);
the minter (`crates/minter`) — threshold-Ed25519 custody, rippled HTTPS-outcall
client with `delivered_amount` (partial-payment) handling, the deposit
notify-then-verify→mint FSM (exactly-once + idempotent), the burn→withdraw FSM
(durable Sequence, single-in-flight, confirm/refund), the supply invariant +
reconciliation + auto-halt, governance quarantine recovery, and the ICRC ledger
config. Before real funds: independent audit, then prove on XRPL **altnet**
(testnet). See the security posture in the spec.
