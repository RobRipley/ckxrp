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

Greenfield. The XRPL signing/codec/RPC primitives are being ported from a
tested, golden-vector-locked implementation; the minter state machine and the
ledger wiring are the new work. **Not for real funds until independently
audited** (see the security posture in the spec).
