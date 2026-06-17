# ckXRP bridge console (frontend)

A Vite + React + TypeScript dapp for the ckXRP minter. Internet Identity login, `@dfinity/agent`
actors against the minter + ICRC ledger, deployed as an asset canister.

The UI is a single **crossing rail** showing value's position `XRP·XRPL → [custody] → ckXRP·IC`,
lit by the real on-chain FSM states. It flips direction for mint vs. withdraw.

## Flows

- **Deposit → Mint:** show the custody address + your destination tag → you send native XRP from
  your own wallet with that tag → paste the tx hash → `notify_deposit` verifies it against a
  validated ledger and mints ckXRP 1:1 (auto-polls while `Pending`).
- **Burn → Withdraw:** `icrc2_approve` the minter, then `withdraw_xrp`; the canister's timer drives
  burn → sign → submit → confirm; the UI polls `get_withdrawal_status`. The destination receives
  `amount − fee_drops` (the minter's XRPL network fee).

## Run locally

From the repo root (a local replica + the ledger/minter/II canisters must be deployed first):

```bash
dfx start --background
dfx deploy internet_identity --argument '(null)'   # local II (dev build, ii/)
dfx deploy ckxrp_ledger
dfx deploy ckxrp_minter
dfx generate ckxrp_minter ckxrp_ledger             # candid bindings → src/declarations/
cd frontend && npm install && npm run build
cd .. && dfx deploy ckxrp_frontend
```

Open the printed `ckxrp_frontend` URL (e.g. `http://127.0.0.1:4943/?canisterId=<frontend-id>`).
Canister IDs + `DFX_NETWORK` are read from the dfx-written `.env` at build time (see
`vite.config.ts`); the agent host + II provider switch between local and `ic` automatically
(`src/config.ts`).

`npm run dev` serves a hot-reloading dev server on `:5173` (still talks to the local replica on
`:4943`). Appending `?preview` renders a local-only design harness with mock data — it is compiled
out on mainnet (`DFX_NETWORK=ic`).

> The Internet Identity dev wasm (`ii/internet_identity_dev.wasm.gz`) is git-ignored; re-fetch it
> from the [internet-identity releases](https://github.com/dfinity/internet-identity/releases).
