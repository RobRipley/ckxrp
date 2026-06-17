# ckXRP minter — design

Status: **approved (2026-06-16), implementation in progress.** This document is
the implementation north-star and an audit artifact. It extends
[`docs/SPEC.md`](../../SPEC.md) (architecture + traps + phases) with the resolved
open decisions and the hardening from an adversarial design review (78 findings →
prioritized must-fixes, validated against the ported reference code). Where this
document and `SPEC.md` differ, this document wins.

> **Not for real funds until independently audited.** This is a 1:1 minter that
> custodies real XRP — the highest-stakes canister class. Build for the audit.

---

## 1. Overview & scope

ckXRP wraps native XRP 1:1 on the Internet Computer. Deposit native XRP → mint
ckXRP; burn ckXRP → withdraw native XRP. Real XRP is custodied on the XRP Ledger
at a single threshold-Ed25519 account whose keys are held by the IC subnet (no
bridge, no off-chain custodian). **No CDP, no collateral ratio, no liquidation** —
ckXRP is a faithful wrapper. It mirrors ckBTC/ckETH: a `minter` canister plus a
stock `ic-icrc1-ledger` whose minting account is the minter.

**In scope (P0–P5):** address/codec/sign primitives (ported, golden-vector
locked), threshold custody, deposit notify-then-verify → mint, burn → withdraw,
the supply invariant + reconciliation + halt, quarantine + governance recovery,
PocketIC end-to-end against a mock rippled, threat model + audit prep.

**Out of scope (Phase 2+):** multi-node rippled consensus, dynamic open-ledger
fees, issued tokens / trust lines, the XRPL DEX, an auto-scanning deposit
observer, a rotating custody-account pool (the seam is built; the move is later).

---

## 2. Resolved decisions

| # | Decision | Choice |
|---|----------|--------|
| D1 | Custody model | **Single** threshold-derived custody account + per-user **destination tags** (exchange model). Abstracted behind a `custody(index)` derivation path so a rotating pool is a localized later change. |
| D2 | Unmatched / missing-tag deposits | **Quarantine + governance recovery.** Never auto-move funds. |
| D3 | Deposit detection | **Notify-then-verify** (user submits tx hash). Auto-scan observer is Phase 2. |
| D4 | Decimals | **6** (1 ckXRP base unit ≡ 1 drop). Minting is exact; no rounding. |
| D5 | Withdrawal fee | **User bears it** — `send = burn_amount − fee_drops`. Preserves 1:1 exactly. |
| D6 | Withdraw authz | **ICRC-2** approve + `withdraw_xrp`; minter `icrc2_transfer_from`s the burn. |
| D7 | Network | testnet altnet first (`test_key_1`); mainnet (`key_1`) config present, dormant. Single rippled cluster in Phase 1 (documented trust assumption). |
| D8 | Caller authz | **Reject the anonymous principal** on every state-mutating endpoint. |
| D9 | Privileged authz | A **governance principal** (stored at init), NOT canister controllers, gates recovery / halt / resume / force-reconcile. |
| D10 | Fee policy (Phase 1) | Conservative **fixed** fee, configurable, set above historical p99 (user over-charge documented); retry path may escalate fee on queue-eviction. Dynamic fee is Phase 2. |
| D11 | Quarantine attribution | **Refund-to-source is the default.** `attribute-and-mint` is the exceptional path: requires proof of control of the source XRPL account + governance approval; capped at the verified `delivered_amount`; each quarantine record consumable once. |
| D12 | Insolvency policy | On genuine under-backing: **freeze + governance resolution** (e.g. pro-rata), never first-come. |
| D13 | Minimum creditable deposit | Configurable `MIN_DEPOSIT_DROPS`; below it → quarantine (bounds dust). |
| D14 | Phase-1 risk caps | Per-tx and per-rolling-window **mint ceilings**, an **independent secondary** reconciliation source, and a manual-review threshold — all governance-tunable, named in config. |

---

## 3. Architecture & code layout

Two canisters:

1. **ckXRP ledger** — DFINITY's stock `ic-icrc1-ledger` (ICRC-1/2/3), 6 decimals,
   minting account = the minter. Config only.
2. **ckXRP minter** — the new work.

```
ckxrp/
  crates/
    xrpl-core/        PURE, no IC deps — golden-vector lock (address, codec, sign + KAT)
    minter/           the canister
      src/
        lib.rs        endpoints + heartbeat/timers + transform #[query] shims
        xrpl/         IC-coupled XRPL glue: config, ted25519, rpc (delivered_amount)
        state/        events, registry, invariant — stable, event-sourced
        deposit.rs    deposit FSM (notify-then-verify → mint)
        withdraw.rs   withdraw FSM (burn → sign → submit → confirm/refund)
        ledger_client.rs   ICRC-1/2 to the ckXRP ledger
        guard.rs      single-flight guards (deposit-by-hash, custody signing lock)
        management.rs timers: reconcile, confirm, retry, saga-resume
        dashboard.rs  metrics / http (no registry leakage)
  ledger/             ic-icrc1-ledger wasm + init args
  tools/xrp-kat/      ported KAT generator (regenerates the golden vectors)
```

**Mock seams:** `trait RippledClient` and `trait LedgerClient` let the FSMs be
unit-tested with fakes (no network, no replica). Production impls wrap the
outcalls / inter-canister calls.

---

## 4. Custody account & tag registry

- One custody account, derivation path `[chain_id=144 LE, "custody", index=0 LE]`.
  `index` is the pool seam.
- **Pre-funded at genesis** by operator/treasury capital to activate it and seed
  the base reserve. This reserve is **`operator_capital`**, excluded from user
  backing and never recovery-mintable. A first user deposit can never strand the
  account or trip a day-one halt (review §"pre-fund").
- Set **`asfRequireDest`** on the custody account so the ledger itself rejects
  untagged deposits, shrinking the quarantine surface.
- **Tag registry**: `tag (u32) ↔ Account{owner: Principal, subaccount: Option<[u8;32]>}`
  in a `StableBTreeMap` (not heap; not full-replay-rebuilt).
  - `get_deposit_info({subaccount?})` allocates a tag by **read-and-increment with
    no await before the persist** (atomic), idempotent per `(principal, subaccount)`
    (checked synchronously first so retries don't burn tags). Counter starts at
    **1**; **tag 0 is permanently unassignable**.
  - The bijection is **never reassigned** across `(principal, subaccount)`, even
    across upgrades (a replay test locks this).
  - Anonymous callers rejected (D8). Per-principal tag cap + counter-exhaustion
    alarm guard against subaccount-enumeration registry bloat.
  - `get_deposit_info` returns **only the caller's own** assignment; the registry
    is never exposed via any query/dashboard/event (no principal↔tag co-location).

---

## 5. Deposit FSM (notify-then-verify → mint)

```
get_deposit_info → user sends XRP (tag) → notify_deposit(tx_hash) → verify → mint | quarantine
```

1. `notify_deposit({tx_hash})` — **non-anonymous caller required.**
2. **Exactly-once, synchronously, before any await:** look up `tx_hash` in a
   durable seen/processing set; if present (any state), return its prior outcome
   (no second outcall). Otherwise insert it as `PendingVerification`. This is a
   compare-and-set that closes the concurrent-`notify_deposit` double-mint window.
   Cheap shape-validate the hash and apply a per-caller + global **rate limit /
   in-flight cap before the outcall** (cycle-drain DoS guard).
3. Verify via rippled `tx` (`fetch_deposit_tx`), requiring **all**:
   - `validated == true` (else stay pending, retry later)
   - `meta.TransactionResult` in the `tes` class
   - `TransactionType == "Payment"`
   - `Destination ==` our custody account
   - `delivered_amount` is a **native-XRP drops string** → credit that. The
     parser yields `Drops(d)` only for a parsed integer drops string; an
     **issued-currency object**, the **`"unavailable"`** sentinel, an unparsable
     string, or **absence** → never credited (and **never** fall back to
     `Amount` — the partial-payment trap). `delivered_amount` is projected by the
     **transform itself** (consensus runs over the transformed body), and a
     truncated/unparseable body fails closed.
   - `delivered_drops ≥ MIN_DEPOSIT_DROPS` (else quarantine as dust).
4. **Tag lookup** against the registry:
   - present + registered + unique → mint. Both **absent** and **`Some(0)`** and
     unknown tags → **quarantine** (`Quarantined{tx_hash, drops, source, tag}`),
     mint nothing.
5. **Mint** via `LedgerClient` with an **idempotency key deterministically derived
   from `tx_hash`** (`created_at_time` + memo) so the ledger dedups a retry inside
   its transaction window. **After the mint await returns, the first trap-free
   action is the durable `DepositMinted` write**, with NO fallible work between the
   await and that write (lost-callback double-mint guard). Build the credited
   amount from the **actual ledger supply delta / returned block**, not the
   request, in case the ledger ever charges a mint fee (it must not — asserted).

The same idempotency key guards the governance `attribute-and-mint` path so a
quarantined deposit cannot be minted twice, and a quarantine record is consumable
exactly once (refunded XOR attributed).

---

## 6. Withdraw FSM (burn → sign → submit → confirm/refund)

```
icrc2_approve → withdraw_xrp → [validate] → [durable intent] → burn → sign → submit → confirm | retry | refund
```

1. `withdraw_xrp({amount, destination, destination_tag?})` — **non-anonymous.**
2. **All fallible computation BEFORE the burn:** decode `destination` (reject
   X-address / bad checksum / non-classic), compute `send = amount − fee_drops`
   (reject dust where `amount ≤ fee_drops`), bound `amount`. Allocate a
   deterministic `withdrawal_id`. **Append a durable `WithdrawalRequested` intent
   and commit it before calling `transfer_from`** (so a post-burn trap can never
   lose the owed obligation).
3. **Burn = commit point:** `icrc2_transfer_from(user → minting account)`. Build
   the owed obligation from the **actual supply delta**. First trap-free action
   after the await is the durable `BurnAccepted{withdrawal_id}` write.
4. **One signing lock + one Sequence allocator for the custody account** covers
   **every** custody tx (withdrawals, refunds, activation, future AccountSet /
   key-rotation). The **Sequence is a durable canister-owned counter** (init once
   from `account_info`; increment-and-commit before each sign; reconcile downward
   only in a guarded no-signing window). The lock is *Sequence-safety*, not user
   fairness — withdrawals are a bounded FIFO the confirm/retry timer drains, so one
   stuck tx cannot hold the lock for the whole LLS window (DoS mitigation).
5. Build the `Payment`: `send` drops, **full dynamic reserve** = `base_reserve +
   owner_count * owner_reserve_inc` read live (assert `owner_count == 0`),
   `LastLedgerSequence = validated_ledger + buffer`. **Append a durable
   `WithdrawalSigned{withdrawal_id, sequence, LLS, local_tx_hash}` BEFORE the
   submit outcall.** Sign `STX\0 ‖ blob`, insert `TxnSignature`, compute the
   **local** tx hash.
6. **Submit once** (never blind-resubmit). Confirm on a timer via `tx`:
   - `validated + tesSUCCESS` → `Confirmed`.
   - **Validated `tec*`** → **terminal** (Sequence already consumed, fee burned,
     nothing delivered). Classify: permanent (`tecNO_DST*`, `tecDST_TAG_NEEDED`,
     `tecNO_PERMISSION`) → route to **refund**; transient (e.g. `tecUNFUNDED_PAYMENT`
     from a momentary dip) → a new obligation under a **fresh** sequence, gated so
     the user is paid exactly once. Record every destroyed fee in the accounting.
   - **Past LLS without landing** → safe to retry — but the retry **reuses the
     SAME Sequence N** (bump only LLS/fee), so XRPL guarantees at most one of
     {original, retry} applies. Before retrying, positively confirm the original is
     absent from validated ledgers (tx-by-local-hash) AND `account.Sequence` has
     not advanced past N AND current validated ledger exceeds LLS by a margin.
     Single-cluster `txnNotFound` is **insufficient** evidence to retry.
   - A per-withdrawal **max-attempt counter** bounds any loop; exhaustion → refund.
7. **Refund (terminal-failure path):** re-mint the **full burned `amount`** (not
   `amount − fee`, since nothing landed) back to the user, idempotent against the
   event log, emit `WithdrawalRefunded`. This is the mechanism behind "an owed
   withdrawal is never lost."

`terQUEUED`/`terRETRY` from submit = *pending, watch* (not success). `terPRE_SEQ`
= a construction bug → alarm. The outbound codec carries **no `Flags`/`SendMax`**
(locked by a regression test), so `tfPartialPayment` is structurally impossible on
withdrawals.

---

## 7. Supply invariant, reconciliation & halt

**Safety condition (must always hold):**
```
custody_balance  ≥  operator_capital + ckXRP_total_supply
```
**Full accounting identity (for reconciliation):**
```
custody_balance ==
    operator_capital
  + ckXRP_total_supply
  + pending_mints
  + quarantined_drops
  + owed_unsent_withdrawals          (keyed by withdrawal_id, counted once
                                       regardless of submit/retry attempts)
  − destroyed_fees_offset            (tec/retry/refund fee burn, replenished
                                       from an operator fee buffer)
```

- **Three-way reconcile** on a timer: `custody_balance` (XRPL) vs the ledger's
  `icrc1_total_supply` vs the event-log-derived supply. **Any** divergence (a
  shortfall *or* an unexplained surplus beyond a small tolerance) alarms — surplus
  is not silently "normal" (it can mask a shortfall behind un-notified deposits,
  `AccountDelete` sweeps, or fee residue).
- Compute from a **consistent snapshot** at a specific validated `ledger_index` at
  or beyond all known-confirmed withdrawals; require `ledger_index` monotonic
  non-decreasing across runs; compare against the worst-case lowest-plausible
  balance. Require the under-backing condition to **persist across consecutive
  cycles** (absorbing in-flight interleavings) before halting, while still halting
  promptly on a genuine unexplained shortfall.
- Use the **full dynamic reserve** (base + `owner_count`·inc) in both the
  reserve-check and the invariant; alarm on any network reserve change or if the
  custody account unexpectedly acquires owned objects.

**Halt matrix:**
- Automatic halt on invariant breach (no human) **plus** governance manual halt.
- Halt **blocks all new commit points** — new mints AND new burns/withdrawals —
  but **keeps confirm/retry/refund running** so in-flight withdrawals still reach
  `Confirmed` or `Refunded`.
- Resume only via governance after the invariant is re-satisfied. A controller-only
  emergency path can drive specific in-flight withdrawals to refund while halted.

---

## 8. State, persistence & upgrades

- Event-sourced. The **seen-set, tag registry, and withdrawal/quarantine records
  live in `StableBTreeMap`** (not heap, not full-replay-rebuilt). Snapshot
  reconstructed state with a checksum and replay only the tail.
- **Replay is a pure, deterministic fold** — no outcalls, no `ic0.time()`, no RNG,
  deterministic iteration (sorted keys) — rebuilding only in-memory derived state.
- **Resuming async sagas happens in a timer AFTER replay**, and must **reconcile
  against the XRP Ledger** (`account_info.Sequence` + tx-by-local-hash for any
  recorded `WithdrawalSigned`) before signing anything new. Anything in
  `Signed`/`SubmitUnknown` goes to confirm-by-hash, never auto-resign while the
  recorded tx could still apply.
- **`post_upgrade` guards** so one bad event quarantines rather than bricks the
  canister; document a restore-from-snapshot + replay-tail runbook.
- **Persist `created_at_time`/dedup memo** in the durable intent so retries reuse
  the exact value; on ledger `TooOld` treat the op as definitively not-applied
  (only after proving the old one never applied); on `Duplicate` proceed
  idempotently. (The ledger dedup window ~24h interacts with long saga stalls.)

---

## 9. Robustness rules (apply everywhere)

- **All external responses are untrusted:** parse outcall/ledger data with total
  functions returning `Result`; **never `unwrap`/`expect`** on external data;
  validate-then-act with all fallible decoding before any state mutation.
- **Poison-message guard:** if the same saga step traps N times, move it to a
  `NeedsOperator` quarantine state instead of looping forever.
- **Cycle monitoring:** alarm above the freezing threshold; the deposit outcall is
  gated/rate-limited so it can't be used to bleed cycles.

---

## 10. Phase-1 trust & risk controls (named for the audit)

Single-cluster trust is the **headline custody risk**: in Phase 1 one rippled
cluster both *authorizes* mints (deposit evidence) and *computes* the safety
invariant (custody balance) — a lying node could mint unbacked ckXRP and mask the
shortfall. Mitigations, all governance-tunable:

- A hard **per-tx mint ceiling** and **per-rolling-window** mint ceiling.
- An **independent secondary** balance source for reconciliation, distinct from the
  mint-evidence source; require agreement before custodying material value.
- A **manual-review threshold** above which a deposit waits for human/multi-party
  confirmation.
- Values feeding signing (Sequence, LLS ledger index) are irreversible-payout
  inputs → safety margins and (pre-mainnet) multi-node agreement.

Phase 2 brings multi-node rippled agreement forward for the reconcile/verify reads.

---

## 11. Build phases (review items mapped)

- **P0** ✅ — workspace; port + re-verify primitives (golden vectors regenerate
  byte-for-byte); `delivered_amount` parsing in the transform + parser; codec
  canonical-order/no-Flags guard.
- **P1** — ledger init args + dfx/icp config; minter skeleton (init storing the
  governance principal, stable state, anonymous-rejection scaffolding); threshold
  key resolution; custody address derivation + genesis pre-fund/activation +
  `asfRequireDest`; atomic/idempotent tag registry in stable memory.
- **P2** — deposit FSM (synchronous exactly-once CAS, strict `delivered_amount`,
  destination match, quarantine, idempotent mint, rate-limit); event log; the
  inequality invariant + three-way reconcile + halt; `RippledClient`/`LedgerClient`
  trait seams + unit tests.
- **P3** — withdraw FSM (validate→intent→burn ordering, durable Sequence allocator
  + single signing lock, sign-intent-before-submit, confirm, **landed-tec branch**,
  **same-Sequence retry**, terminal **refund**, poison guard).
- **P4** — reconciliation + recovery/halt/resume endpoints (governance-gated,
  attribution proof-of-control, mint cap); mock rippled canister; PocketIC e2e
  deposit + withdraw against a real `ic-icrc1-ledger`.
- **P5** — full threat-model writeup (incl. the §10 single-cluster risk and the
  review's threat-model notes), hardening pass, audit-prep checklist.

---

## 12. Open decisions — resolved here

The review surfaced six product/security questions. Resolutions (governance-tunable
where noted): fee policy → **D10**; quarantine attribution proof → **D11**;
halt/insolvency → **D9 + D12**; single-account-with-FIFO acceptable for the audited
launch with the pool seam retained → **D1 + §6.4**; Phase-1 risk caps → **D14 +
§10**; minimum creditable deposit → **D13**.

---

## 13. Threat-model notes (carried to P5)

Single-cluster authorization/audit coupling (§10); reconciliation-staleness is
fail-dangerous in one direction (stale-high custody masks a shortfall); non-Payment
inbound XRP (`EscrowFinish`/`PaymentChannelClaim`/`AccountDelete`) inflates custody
with no provenance → unexplained-surplus alarm + quarantine; the global single-
account guard as a DoS surface; quarantine attribution needs a cryptographic
sender↔principal binding; idempotency-window vs long saga stalls; dust →
unwithdrawable backed dust + state churn; tag-counter exhaustion via subaccount
enumeration; confirm the ICRC ledger treats minting-account transfers as
fee-exempt. Each gets a full writeup + mitigation in the P5 threat model.
