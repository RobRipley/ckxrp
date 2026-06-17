# ckXRP Minter Implementation Plan

> **For agentic workers:** Execute task-by-task under TDD (write the failing test,
> see it fail, implement minimally, see it pass, commit). Steps use checkbox
> (`- [ ]`) syntax. Behavior is specified by
> [the design doc](../specs/2026-06-16-ckxrp-minter-design.md); this plan is the
> task decomposition, file map, and test list. Each task ends green + committed.

**Goal:** A 1:1 chain-key wrapped-XRP minter on the IC: deposit native XRP → mint
ckXRP; burn ckXRP → withdraw native XRP, backed 1:1 by threshold-custodied XRP.

**Architecture:** Two canisters — a stock `ic-icrc1-ledger` (minting account = the
minter) and the minter canister. The minter ports golden-vector-locked XRPL
primitives (`xrpl-core`) and layers IC machinery: threshold Ed25519, rippled HTTPS
outcalls, an ICRC ledger client, event-sourced stable state, and the
deposit/withdraw state machines, all behind `RippledClient`/`LedgerClient` trait
seams for unit-testing.

**Tech Stack:** Rust, `ic-cdk` 0.17, `ic-stable-structures`, `candid`,
`icrc-ledger-types`, `serde_json`; PocketIC for e2e; `xrpl` (xrpl.js) for the KAT.

---

## File structure

| File | Responsibility |
|------|----------------|
| `crates/xrpl-core/src/{address,codec,sign}.rs` | ✅ pure primitives + KAT (P0, done) |
| `crates/minter/src/xrpl/{config,ted25519,rpc}.rs` | ✅ IC-coupled XRPL glue (P0, done) |
| `crates/minter/src/clients.rs` | `RippledClient` + `LedgerClient` traits + prod impls |
| `crates/minter/src/state/mod.rs` | stable memory layout, `MemoryManager`, accessors |
| `crates/minter/src/state/events.rs` | event enum + pure replay fold |
| `crates/minter/src/state/registry.rs` | tag↔Account bijection (StableBTreeMap) |
| `crates/minter/src/state/invariant.rs` | invariant terms, reconcile, halt decision |
| `crates/minter/src/guard.rs` | deposit-by-hash CAS guard + custody signing lock + Sequence allocator |
| `crates/minter/src/deposit.rs` | deposit FSM (pure core + async driver) |
| `crates/minter/src/withdraw.rs` | withdraw FSM (pure core + async driver) |
| `crates/minter/src/management.rs` | timers: reconcile, confirm, retry, saga-resume |
| `crates/minter/src/dashboard.rs` | metrics/http (no registry leakage) |
| `crates/minter/src/lib.rs` | endpoints, `#[init]`/`#[post_upgrade]`, transform shims |
| `crates/minter/ckxrp_minter.did` | candid interface |
| `ledger/init-args.did` + `dfx.json`/`icp.yaml` | ledger config + deploy |
| `crates/minter/tests/*.rs` | PocketIC e2e |

Two-layer FSM pattern (keeps logic unit-testable): each FSM is a **pure decision
function** (`fn decide(state, input) -> Vec<Effect>`) plus a thin **async driver**
that performs the effects (outcalls/ledger calls) and applies events. Tests drive
the pure core directly and the driver with fake clients.

---

## P0 — primitives (DONE ✅)

Workspace scaffolded; `address`/`codec`/`sign` ported into `xrpl-core` (golden
vectors regenerate byte-for-byte from xrpl.js); `ted25519`/`rpc`/`config` ported
into the minter de-Rumi'd; `delivered_amount` parsing added to **the transform and
the parser** (partial-payment / issued-currency / `"unavailable"` / absent all
non-creditable); codec canonical-order + no-`Flags`/`SendMax` guard. `cargo test`
46 green; wasm32 build clean. Commit: "P0: port + verify XRPL primitives".

---

## P1 — ledger config, minter skeleton, custody & tag registry

### Task 1.1 — ckXRP ledger init args + deploy config
**Files:** Create `ledger/README.md`, `ledger/init-args.example.did`; `dfx.json`.
- [ ] Document the `ic-icrc1-ledger` init: 6 decimals, symbol `ckXRP`, name
  `Chain-Key XRP`, `minting_account = minter`, transfer fee (config), feature
  flags ICRC-2 on, archive options. Note the **fee-exempt minting-account
  assertion** (D-review §"confirm fee-exempt") to verify in P4 e2e.
- [ ] `dfx.json` with `ckxrp_ledger` (type custom, downloaded wasm) + `ckxrp_minter`
  (rust). Commit.

### Task 1.2 — stable memory scaffolding
**Files:** Create `state/mod.rs`; modify `lib.rs`. Test: `state/mod.rs` unit tests.
- [ ] `MemoryManager` with `MemoryId`s for: event log, seen-set, tag registry,
  reverse registry, withdrawals, quarantine, config/cell.
- [ ] `Config` cell (CandidType): `governance_principal`, `ledger_id`, key name,
  `fee_drops`, `min_deposit_drops`, mint caps (`max_mint_per_tx`,
  `max_mint_per_window` + window), reconcile cadence, `custody_index`.
- [ ] Test: round-trip a `Config` through the stable cell. Commit.

### Task 1.3 — event enum + pure replay fold
**Files:** Create `state/events.rs`. Test: same file.
- [ ] `enum Event { TagAssigned, DepositSeen, DepositMinted, Quarantined,
  WithdrawalRequested, BurnAccepted, WithdrawalSigned, WithdrawalSubmitted,
  WithdrawalConfirmed, WithdrawalRetried, WithdrawalRefunded, WithdrawalFailed,
  Halted, Resumed, ReserveToppedUp, ... }` (CandidType, stable-encodable).
- [ ] `fn replay(events: impl Iterator<Item=Event>) -> DerivedState` — **pure**, no
  time/RNG/outcalls, deterministic (sorted iteration).
- [ ] Tests: replay is deterministic; replaying `[TagAssigned]` rebuilds the
  bijection; replay of a withdrawal lifecycle reaches the right terminal state.
  Commit.

### Task 1.4 — tag registry (atomic, idempotent, stable)
**Files:** Create `state/registry.rs`. Test: same file.
- [ ] `assign_tag(account) -> u32`: synchronous read-and-increment, idempotent per
  `(owner, subaccount)`, counter starts at 1, **tag 0 never assigned**, no await
  before persist. `lookup(tag) -> Option<Account>`. Per-principal cap.
- [ ] Tests (the bijection lock):
  - same `(owner, subaccount)` → same tag (idempotent, no new tag burned)
  - distinct accounts → distinct tags; tag 0 never returned
  - bijection survives replay (assign, snapshot events, replay, re-lookup equal)
  - per-principal cap rejects beyond limit (anti-enumeration)
  Commit.

### Task 1.5 — custody derivation + genesis activation plan
**Files:** Modify `xrpl/ted25519.rs` (already has `custody_derivation_path`);
create `withdraw.rs` skeleton with `build_custody_payment` reserve math (pure).
- [ ] Pure `required_reserve(base, owner_inc, owner_count)` + a
  `build_custody_payment(...)` returning a `xrpl_core::Payment` for a send, with
  reserve+fee check (`balance ≥ send + fee + required_reserve`), `MAX_DROPS` guard,
  `LastLedgerSequence = ledger + buffer`. (Ported/reworked from the reference
  adapter, minus Rumi coupling.)
- [ ] Tests: reserve respected incl. `owner_count>0`; zero/over-max rejected;
  unfunded rejected; happy path sets sequence/LLS/fee/tag. Commit.

### Task 1.6 — minter skeleton endpoints + anonymous rejection
**Files:** Modify `lib.rs`; create `guard.rs` (caller checks). Test: `lib.rs`.
- [ ] `#[init]` stores `Config` (governance principal etc.). `#[post_upgrade]`
  guarded replay. `require_caller_not_anonymous()` helper. Stubs:
  `get_deposit_info`, `notify_deposit`, `withdraw_xrp`, `get_withdrawal_status`,
  query `get_minter_info`. Transform `#[query]` shims wiring `rpc::transform_*`.
- [ ] Test: anonymous caller is rejected by the helper. `candid-extractor` emits
  the `.did`. Commit.

---

## P2 — deposit notify-then-verify → mint + invariant

### Task 2.1 — client trait seams
**Files:** Create `clients.rs`. Test: a `FakeRippled`/`FakeLedger` in `#[cfg(test)]`.
- [ ] `trait RippledClient { async fn deposit_tx(&self, hash) -> Result<XrpTxOutcome>;
  async fn account_info(&self, addr) -> Result<XrpAccountInfo>; async fn
  reserve_state(&self) -> Result<ReserveState>; async fn submit(&self, blob) ->
  Result<String>; async fn tx_status(&self, hash) -> Result<XrpTxStatus>; }`
  (`?Send`, `async_trait`). `trait LedgerClient { async fn mint(&self, to, amount,
  memo) -> Result<u64/*block*/>; async fn burn_from(&self, from, amount, memo) ->
  Result<u64>; async fn total_supply(&self) -> Result<u128>; }`. Prod impls wrap
  `rpc`/inter-canister; fakes are programmable. Commit.

### Task 2.2 — deposit pure decision core
**Files:** Create `deposit.rs`. Test: same file.
- [ ] `fn decide_deposit(custody_addr, registry_lookup, min_drops, tx: XrpTxOutcome)
  -> DepositDecision` where `DepositDecision ∈ { Pending, Credit{account, drops},
  Quarantine{reason, drops}, Reject{reason} }`.
- [ ] Tests (the trap matrix): partial payment credits `delivered` not `Amount`;
  issued-currency/`unavailable`/absent → quarantine/reject; wrong destination →
  reject; non-Payment → reject; failed engine → reject; below-min → quarantine;
  unknown/absent/`Some(0)` tag → quarantine; happy path → `Credit`. Commit.

### Task 2.3 — deposit async driver (exactly-once + idempotent mint)
**Files:** Modify `deposit.rs`, `guard.rs`. Test: `deposit.rs` with fakes.
- [ ] `notify_deposit` flow: **synchronous CAS** insert `tx_hash` (PendingVerify)
  before any await; rate-limit/cap; `deposit_tx` outcall; `decide_deposit`; on
  `Credit` call `mint` with **memo/created_at_time derived from tx_hash**; **first
  trap-free action after await = `DepositMinted` write**; credited amount from the
  returned block delta. On `Quarantine` emit `Quarantined`.
- [ ] Tests: concurrent double-notify mints once (simulate interleave); re-notify
  after success is a no-op returning prior outcome; mint failure leaves it
  retryable, not double-minted; quarantine path mints nothing. Commit.

### Task 2.4 — invariant + reconcile + halt
**Files:** Create `state/invariant.rs`; modify `management.rs`. Test: invariant.rs.
- [ ] Pure `fn safety_ok(custody, operator_capital, supply) -> bool` (the
  inequality) and `fn reconcile(snapshot) -> ReconcileVerdict ∈ { Ok, Halt{reason},
  AlarmSurplus }`. Three-way (custody vs ledger supply vs derived supply); surplus
  beyond tolerance alarms; under-backing must persist N cycles to halt.
- [ ] Tests: balanced → Ok; shortfall persisting N cycles → Halt; transient
  one-cycle shortfall → no halt; unexplained surplus → AlarmSurplus; owed-unsent +
  quarantine + pending terms accounted. Commit.

### Task 2.5 — wire deposit endpoint + halt gating
- [ ] `notify_deposit`/`get_deposit_info` real impls; halt blocks new mints; mint
  cap enforced. e2e deferred to P4. Commit.

---

## P3 — burn → withdraw + sequence guard + refund

### Task 3.1 — durable Sequence allocator + custody signing lock
**Files:** Modify `guard.rs`, `state/mod.rs`. Test: `guard.rs`.
- [ ] `SequenceAllocator`: durable counter, init-once from `account_info`,
  `next() -> u32` increment-and-commit, guarded downward reconcile in a no-signing
  window. One signing lock covering **all** custody txs.
- [ ] Tests: monotonic allocation; lock is single-flight; downward reconcile only
  when idle; allocation persists across replay. Commit.

### Task 3.2 — withdraw pure decision core
**Files:** Modify `withdraw.rs`. Test: same.
- [ ] `decide_withdraw_confirm(tx_status, lls, current_ledger, attempts) ->
  ConfirmDecision ∈ { Confirmed, RetrySameSequence, RefundTerminal{reason},
  StillPending }`. tec classification (permanent → refund; transient → fresh-seq
  obligation gated once); past-LLS → retry SAME sequence only with positive
  original-absent evidence; max-attempts → refund.
- [ ] Tests: tesSUCCESS→Confirmed; permanent tec→Refund; transient tec→gated retry;
  past-LLS+absent→RetrySameSequence; past-LLS+unsure→StillPending (no retry on
  bare txnNotFound); attempts exhausted→Refund. Commit.

### Task 3.3 — withdraw async driver (validate→intent→burn ordering)
**Files:** Modify `withdraw.rs`. Test: with fakes.
- [ ] `withdraw_xrp`: all fallible compute (decode dest, `send=amount-fee`, bounds)
  **before** burn; durable `WithdrawalRequested` committed **before**
  `transfer_from`; burn; `BurnAccepted` first-after-await; build payment; durable
  `WithdrawalSigned{seq,LLS,local_hash}` **before** submit; submit once;
  `WithdrawalSubmitted`.
- [ ] Tests: dust/invalid-dest rejected before any burn; burn-then-trap leaves a
  recoverable owed record (no lost obligation); supply delta drives the obligation;
  submit recorded with local hash. Commit.

### Task 3.4 — confirm/retry/refund driver + timer
**Files:** Modify `withdraw.rs`, `management.rs`. Test: with fakes.
- [ ] Confirm timer applies `decide_withdraw_confirm`; retry reuses SAME sequence
  (bump LLS/fee); refund **re-mints full `amount`** (not `amount-fee`), idempotent,
  `WithdrawalRefunded`. Poison guard → `NeedsOperator` after N traps.
- [ ] Tests: confirmed path; same-sequence retry; terminal refund re-mints exactly
  `amount` once; double-refund prevented; poison step quarantined. Commit.

---

## P4 — reconciliation/recovery endpoints + PocketIC e2e

### Task 4.1 — governance-gated admin endpoints
**Files:** Modify `lib.rs`, `state/invariant.rs`. Test: `lib.rs`.
- [ ] `halt`/`resume`/`force_reconcile`/`recover_quarantine{tx_hash, action}` gated
  on `caller == governance_principal`. `attribute-and-mint` requires source-control
  proof + caps at verified `delivered_amount`; quarantine record consumable once;
  refund-to-source default.
- [ ] Tests: non-governance rejected; controllers ≠ governance; attribute cap
  enforced; double-consume prevented. Commit.

### Task 4.2 — saga resume on upgrade
**Files:** Modify `management.rs`, `lib.rs`. Test: replay tests.
- [ ] Post-replay timer reconciles in-flight withdrawals against XRPL
  (account Sequence + tx-by-local-hash) before signing; `Signed/SubmitUnknown` →
  confirm-by-hash, never auto-resign.
- [ ] Tests: a `WithdrawalSigned`-but-unconfirmed across upgrade resumes to
  confirm, not resign. Commit.

### Task 4.3 — mock rippled canister + PocketIC harness
**Files:** Create `crates/mock-rippled/` (canister), `crates/minter/tests/e2e.rs`.
- [ ] Mock rippled canister: programmable `tx`/`account_info`/`server_state`/
  `submit` JSON responses. PocketIC harness installs ledger + minter + mock, sets
  config. Fetch the PocketIC binary in CI.
- [ ] Commit.

### Task 4.4 — e2e: deposit and withdraw round-trips
**Files:** `crates/minter/tests/e2e.rs`.
- [ ] e2e deposit: get_deposit_info → mock validated Payment (incl. a partial
  payment crediting `delivered`) → notify → assert ckXRP minted to the right
  account, **burn/mint decreases/increases `total_supply` by exactly the amount**
  (fee-exempt assertion), invariant Ok.
- [ ] e2e withdraw: approve → withdraw → mock submit+validated → assert
  user paid `amount-fee`, supply burned, invariant Ok; and a terminal-tec path
  re-mints (refund). Commit.

---

## P5 — threat model, hardening, audit prep

### Task 5.1 — threat model doc
**Files:** Create `docs/THREAT_MODEL.md`.
- [ ] Full writeup: single-cluster trust (headline), reconciliation staleness,
  non-Payment inbound XRP, global-guard DoS, quarantine attribution binding,
  idempotency-window stalls, dust, tag-counter exhaustion, fee-exempt assumption,
  partial-payment trap. Each: risk, scenario, mitigation, residual + phase. Commit.

### Task 5.2 — hardening pass
- [ ] Audit every `await` callback for the validate-before-mutate + no-unwrap rule;
  confirm poison guards; confirm all caps/alarms wired; cycle-balance alarm. Run an
  adversarial-review workflow over the diff; fix confirmed findings. Commit.

### Task 5.3 — audit-prep checklist
**Files:** Create `docs/AUDIT_PREP.md`.
- [ ] Build/repro instructions, the golden-vector lock, the invariant statement,
  the trust assumptions, known Phase-1 limitations + caps, test coverage map,
  endpoint authz table. Commit.

---

## Self-review

- **Spec coverage:** every design §2 decision (D1–D14) maps to a task: custody/tag
  (1.4–1.5), quarantine (2.2/4.1), notify-then-verify (2.x), decimals/fee (1.1/3.3),
  ICRC-2 (3.3), anonymous reject (1.6), governance authz (4.1), fee policy (3.3/3.4),
  attribution proof (4.1), insolvency/halt (2.4/4.1), min deposit (2.2), risk caps
  (2.5/4.1). FSMs (§5/§6), invariant (§7), persistence/replay (§8/4.2), robustness
  (§9 cross-cutting), Phase-1 controls (§10/2.5/4.1), threat model (§13/5.1). No gaps.
- **Placeholders:** none — every task names files + concrete test cases.
- **Type consistency:** `XrpTxOutcome`/`DeliveredAmount`/`Payment`/`XrpAccountInfo`
  reused from `xrpl/rpc.rs` + `xrpl-core`; `Event`/`Config`/`Account` defined in 1.2–1.3
  and referenced consistently downstream.
