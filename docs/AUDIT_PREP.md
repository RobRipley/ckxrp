# ckXRP audit-prep

Everything an external auditor needs to start. ckXRP is a 1:1 chain-key wrapped-XRP
minter on the IC (deposit native XRP → mint ckXRP; burn → withdraw). **Not for real
funds until independently audited.**

## Build & verify (reproducible)

```sh
rustc --version          # pinned: 1.85+ (developed on 1.92)
cargo test --workspace   # 127 tests: xrpl-core golden vectors + minter unit/e2e
cargo build --target wasm32-unknown-unknown --release -p ckxrp-minter
candid-extractor target/wasm32-unknown-unknown/release/ckxrp_minter.wasm \
  > /tmp/ckxrp_minter.did && diff /tmp/ckxrp_minter.did crates/minter/ckxrp_minter.did
```

**Golden-vector lock (the byte-level integration anchor):** the XRPL signing/codec/
address primitives are locked against `xrpl.js`. Re-verify:

```sh
cd tools/xrp-kat && npm install && node index.mjs > /tmp/kat.json
diff <(jq -S . /tmp/kat.json) <(jq -S . ../../crates/xrpl-core/src/testdata/xrp_kat.json)
```

## What to read, in order

1. [`docs/SPEC.md`](SPEC.md) — architecture, XRPL traps, custody/quarantine decisions.
2. [`docs/superpowers/specs/2026-06-16-ckxrp-minter-design.md`](superpowers/specs/2026-06-16-ckxrp-minter-design.md)
   — the hardened design (resolved decisions D1–D14, FSMs, invariant, the design
   review's must-fixes).
3. [`docs/THREAT_MODEL.md`](THREAT_MODEL.md) — full threat model + the headline
   single-cluster-trust risk + residuals.
4. Code: `crates/xrpl-core` (pure, golden-vector-locked) then `crates/minter`
   (`xrpl/`, `state/`, `deposit.rs`, `withdraw.rs`, `management.rs`, `recovery.rs`).

## Architecture & code map

| Crate / module | Responsibility |
|---|---|
| `xrpl-core` | PURE primitives: address (Base58Check RIPPLE), Payment codec, STX/TXN signing — golden-vector locked, no IC deps |
| `minter/xrpl/{config,ted25519,rpc}` | threshold Ed25519; rippled HTTPS outcalls + consensus-safe transforms + `delivered_amount` parsing |
| `minter/state` | stable-memory state (registry, seen-set, quarantine, withdrawals, audit log, tallies, runtime), the supply invariant + reconcile |
| `minter/deposit.rs` | deposit FSM (pure decision core + exactly-once idempotent driver) |
| `minter/withdraw.rs` | withdraw FSM (validate→intent→burn→sign→submit→confirm/refund) + durable Sequence allocator |
| `minter/{management,recovery,clients,guard}.rs` | reconcile/auto-halt; governance quarantine recovery; trait seams + prod impls + fakes; auth |
| `minter/lib.rs` | canister endpoints, lifecycle, timers, transform `#[query]` shims |

## The invariant (audit focus)

Safety floor: `custody_balance ≥ operator_capital + ckXRP_total_supply +
quarantined + owed_unsent`. Three-way reconcile (custody vs ledger `total_supply`
vs event-derived tally); auto-halt on persistent under-backing / supply mismatch;
alarm on unexplained surplus. The minter must NEVER mint unbacked ckXRP and must
HALT (not auto-correct) on a breach. See `state/invariant.rs` + `management.rs`.

## Endpoint authorization

| Endpoint | Auth |
|---|---|
| `get_deposit_info`, `notify_deposit`, `withdraw_xrp` | non-anonymous caller |
| `get_minter_info` | public (no registry contents) |
| `get_withdrawal_status` | owner or governance only |
| `halt`, `resume`, `force_reconcile`, `drive_withdrawals`, `recover_quarantine`, `list_quarantine`, `reset_runtime_guards` | **governance principal** (NOT controllers) |
| `xrp_transform_*` | query shims (consensus transforms) |

## Trust assumptions

IC subnet (execution + threshold keys); **a single rippled cluster** (Phase-1
headline risk — §2 of the threat model); the ICRC ledger (fee-exempt minting-account
transfers — verified by the PocketIC e2e); the management canister (Schnorr).

## Known Phase-1 limitations / residuals (deliberate, documented)

- Single rippled cluster (mint-authorization + audit coupled) — caps + Phase-2
  multi-node agreement.
- Per-caller `notify_deposit` rate limit (only a global in-flight cap today).
- `attribute-and-mint` proof-of-control is an off-chain governance procedure
  (on-chain: governance-only + cap + consumable-once); cryptographic binding is
  Phase 2.
- Saga-resume-on-upgrade timer (confirm in-flight withdrawals before signing) is
  specified, a hardening follow-up.
- Single custody account → global signing guard; rotating-pool seam in place for
  Phase 2.
- Reconcile reads not pinned to one ledger index (monotonic + persistence guards
  mitigate).

## Test coverage map

- `xrpl-core`: golden vectors (address/codec/sign), canonical-order/no-Flags guard.
- `minter/xrpl/rpc`: `delivered_amount` trap matrix (partial / issued-currency /
  unavailable / absent), consensus-transform convergence, tag range-check.
- `deposit`: full decision trap matrix; driver exactly-once, idempotent-mint,
  retry-without-double-mint, aged-out→quarantine, finalize-CAS, caps.
- `withdraw`: validate, confirm/refund decision (tec/expired/anomaly), driver
  burn→submit→confirm, refund (tec + expired), single-in-flight serialization.
- `state`: registry bijection (idempotent, tag-0-reserved, per-owner cap, replay),
  invariant verdicts, event tally fold.
- `management`: reconcile verdict→action, persistent-breach halt, monotonic-ledger
  skip, surplus-doesn't-clear-streak.
- `recovery`: attribute (capped, consumable-once), refund-to-source enqueue.
- `e2e`: full deposit→mint→reconcile→withdraw→confirm; quarantine→attribute;
  never-lands→refund — invariant asserted across each lifecycle.
- Real-replica PocketIC e2e: `docs/POCKETIC_E2E.md` (audit/testnet milestone).

## Before mainnet

Independent audit → fix → re-audit · prove on XRPL **altnet** · set risk-cap
numbers · Phase-2 multi-node rippled + secondary reconcile source · wire per-caller
rate limit, saga-resume timer, cycle alarm, `asfRequireDest` on custody.
