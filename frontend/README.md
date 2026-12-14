# ckXRP bridge console (frontend)

A Vite + React + TypeScript dapp for the ckXRP minter. Internet Identity login, `@dfinity/agent`
actors against the minter + ICRC ledger, deployed as an asset canister.

The UI is a single **crossing rail** showing value's position `XRP·XRPL → [custody] → ckXRP·IC`,
lit by the real on-chain FSM states. It flips direction for mint vs. withdraw.

## Flows

- **Deposit → Mint:** show the custody address + your destination tag → you send native XRP from
  your own wallet with that tag → paste the tx hash → `notify_deposit` verifies it against a
  validated ledger and mints ckXRP 1:1. A pending deposit is rechecked at 15-second intervals,
  up to nine checks including the first. If checks pause or a request fails, use the same
  transaction hash to recheck after the cooldown. No second payment is needed.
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

## Offline demo and audit check

With the frontend dependencies already installed, run this from `frontend/`:

```sh
npm run dev -- --config demo/vite.config.ts
```

Open [the loopback demo](http://127.0.0.1:5186/). The **Simulated offline fixture** banner labels
all addresses, hashes, balances, and timestamps as test data. The demo uses the regular console UI,
local actor fakes, and Candid-encoded snapshot replies. It needs no replica, wallet, or account.
The fixture entry lives under `demo/`. The standard Vite build uses `frontend/index.html`.

- **Deposit recovery:** select **Pending, lost reply, recovery**, choose **Use fixture hash**,
  then **Check deposit**. The first reply is pending. After 15 seconds the next check simulates a
  lost reply. After the cooldown, **Recheck deposit** uses the original hash and shows a simulated
  8 ckXRP credit. **Always pending** pauses the automatic loop after nine calls.
- **Reserve evidence:** expand **Reserve coverage** and use **Refresh snapshot** after choosing
  a response. The paired fixture records 12.75 XRP in custody and 12.75 XRP of obligations.
  The total counts 10.125 ckXRP of ledger supply, 1.25 XRP of operator reserve, 0.5 XRP of
  quarantined deposits, and 0.875 XRP of withdrawals still owed once each. The fixture carries
  a separate 12 ckXRP event tally and 0.35 XRP of pending mints to catch accidental double counting.
  The single-source fixture lowers custody to 12.25 XRP and reports a 0.5 XRP shortfall and a halt.
- **Freshness:** the recorded custody read is 02:45:00 UTC on December 14, 2026. The disputed attempt
  is 02:46:01 UTC and retains the earlier values under **Historical observation**. The stale,
  unavailable, and failed query responses also retain explicitly historical data. The empty and
  older-interface cases show no amounts. The browser copy prompts for refresh after one minute.

For the automated check, pass the contents of [`demo/check.js`](demo/check.js) to Playwright’s
`browser_run_code_unsafe` as the `code` argument, or invoke the async function from a Playwright
runner with a fresh `page` argument. The check advances the browser clock, covers desktop and mobile, and rejects
requests outside the loopback demo. It checks the 15-second retry cadence, the four-call maximum
in a 60-second window, same-hash recovery, exact reserve totals, and evidence and halt labels.

> The Internet Identity dev wasm (`ii/internet_identity_dev.wasm.gz`) is git-ignored; re-fetch it
> from the [internet-identity releases](https://github.com/dfinity/internet-identity/releases).
