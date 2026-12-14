# ckXRP audit-prep

This packet maps the ckXRP minter's controls to source and recorded evidence as of
13 December 2026 Pacific time. ckXRP is a 1:1 chain-key wrapped XRP minter on the
IC (deposit XRP → mint ckXRP; burn → withdraw). **Not for real funds until
independently audited.**

## Build & verify (reproducible)

Run from the repository root with cached dependencies. The workspace declares
Rust 1.85 as its minimum; recorded PocketIC builds used Rust 1.92.0. Build the
default Wasm with `wasm32-unknown-unknown` installed. `didc` compares the exported
interface structurally.

```sh
cargo test --offline --locked -j 2 --workspace
cargo test --offline --locked -j 2 -p ckxrp-minter --lib --features independent-verification
cargo test --offline --locked -j 2 -p ckxrp-minter --lib --features independent-verification cycle_alarm
python3 -B tools/testnet/resilience/matrix.py
cargo build --offline --locked -j 2 --release --target wasm32-unknown-unknown -p ckxrp-minter
ckxrp_audit_did=$(mktemp)
candid-extractor target/wasm32-unknown-unknown/release/ckxrp_minter.wasm > "$ckxrp_audit_did"
didc check --strict "$ckxrp_audit_did" crates/minter/ckxrp_minter.did
```

**Golden-vector lock (the byte-level integration anchor):** the XRPL signing/codec/
address primitives are locked against `xrpl.js`. Re-verify:

```sh
cd tools/xrp-kat
npm ci
ckxrp_kat=$(mktemp)
node index.mjs > "$ckxrp_kat"
diff <(jq -S . "$ckxrp_kat") <(jq -S . ../../crates/xrpl-core/src/testdata/xrp_kat.json)
```

## Recorded evidence and reproduction

Use the pinned stock ledger and PocketIC server from the [local suite setup](POCKETIC_E2E.md#run-the-local-suite).
The commands build the current checkout. The linked evidence records the inputs
and artifact hashes for each historical run.

| Command from repository root | Recorded result and scope |
| --- | --- |
| `./tools/run-pocketic-e2e.sh` (or `upgrade` for XRP-04 only) | Five default cases passed with stock ledger and mocked XRPL. Includes exact burn/payout or refund and two post-submission, same-Wasm upgrade continuations. [Upgrade evidence](POCKETIC_E2E.md#xrp-04-upgrade-observations) |
| `./tools/run-pocketic-e2e.sh independent` and `./tools/run-pocketic-e2e.sh reserve-replay` | Paired evidence rejects disagreements and permits a matching retry. Captured reserve replay checks the numeric ledger pin and one-drop disagreement through both manual and timer reconciliation. [XRP-09](POCKETIC_E2E.md#xrp-09-independent-verification) · [XRP-11](POCKETIC_E2E.md#xrp-11-captured-reserve-replay) |
| `./tools/run-pocketic-e2e.sh caller-limit` | XRP-19 verified eight admitted notifications, suppression of further HTTP reads for that caller, progress for a second caller, and retry at 60 seconds with the stock ledger. [Frozen inputs and trace](POCKETIC_E2E.md#xrp-19-public-per-caller-deposit-limiter) |
| `./tools/pocketic/run_reserve_snapshot.sh` | XRP-23 verified anonymous query, failure and stale states, halt preservation, and same-Wasm upgrade in separate default and paired builds. All XRPL responses were mocked. [Frozen inputs and trace](POCKETIC_E2E.md#xrp-23-public-reserve-snapshot) |
| `python3 -B tools/testnet/resilience/matrix.py` | XRP-16 used saved provider evidence and native minter tests for missing, stale and conflicting responses, recovery without double credit and retained breach history. Its synthetic history window is separate from the later diagnostic run. [Offline evidence](../tools/testnet/resilience/README.md) |

**Testnet provider evidence.** Saved public [deposit](../tools/testnet/deposit/README.md),
[reserve](../tools/testnet/reserve/README.md) and [provider](../tools/testnet/providers/README.md)
samples show agreement at particular ledgers. The later direct canister diagnostics
ran from disposable local builds. Ripple returned the validated 9,897-drop payment
and XRPL Labs returned `txnNotFound`. Ripple plus Tatum later accepted the same
payment, and Ripple plus Honeycluster agreed on the public genesis account balance.
The separately authorized live reproduction uses
`./tools/testnet/outcalls/run.sh --live-testnet` for the original pair or
`./tools/testnet/outcalls/run.sh --live-testnet-tatum` for the alternate deposit
pair. Both commands make live Testnet reads. Prerequisites and logs are in the
[live outcall notes](../tools/testnet/outcalls/README.md#staged-per-origin-follow-up).
These probes checked evidence with zero new supply or ledger entries. They establish
compatibility for the observed reads. Actual custody, live minting on this checkout,
backend independence, and sustained provider availability remain unverified. The
June Testnet round trip reported in commit `25f222a` is earlier evidence from a
different revision (`git show -s --format=%B 25f222a`).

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

The implemented floor is `custody_balance ≥ operator_capital + ledger_supply +
quarantined + owed_unsent`. Actual ICRC supply is compared with the event-derived
tally. Only actual supply above derived supply plus tolerance counts as a supply
mismatch. Ledger-burned fees can legitimately put actual supply below that tally.
Two breached reconciliations trigger auto-halt. A clean verdict clears the streak;
surplus and skipped evidence preserve it. Governance must separately resume the
minter. [Invariant](../crates/minter/src/state/invariant.rs) · [Reconcile driver](../crates/minter/src/management.rs)

## Reading a local reserve snapshot

On an existing local replica, read the snapshot without triggering a new
reconciliation or a provider request:

```sh
dfx canister call ckxrp_minter get_reserve_snapshot '()' --network local
```

1. **Check evidence and halt separately.** Read `evidence_status`, `source_mode`,
   and `halted` first. `NoObservation` means there is no completed reading to use.
   `Unavailable`, `Disputed`, or `Stale` means any `last_completed` figures are
   historical. `Observed` gives you a completed check to examine. It can still
   carry a breach verdict. `SingleSource` identifies the default build’s source
   mode. `PairedSources` indicates paired readings in the opt-in build, with no
   claim about backend independence. Record `last_attempt_at_nanos`,
   `last_completed.observed_at_nanos`, and `last_completed.inputs.ledger_index`
   so you can tell whether a later query shows a new check. The timestamp records
   when the minter received the custody reading and uses Unix nanoseconds.
   [Public fields](../crates/minter/ckxrp_minter.did#L75)
2. **Interpret `inputs.pending_mints: 0` as unmeasured.** Custody can already
   contain the delivered XRP before ckXRP enters `ledger_supply`. That deposit can
   appear in `UnexplainedSurplus`. Once the ledger applies the mint,
   `ledger_supply` can rise before the minter records the `DepositMinted` event
   that raises `derived_supply`. This timing gap can produce `SupplyMismatch`
   even when the custody balance covers current liabilities. Two such checks
   before the callback can halt the minter. The mint-window counter is a cap
   reservation total and stays the same through these phases in XRP-33.
3. **Compare a fresh completed observation after settlement.** Use the known
   local ledger mint transaction and, if available, the original recorded
   `Minted` reply. Then read the next completed timer check or a separately
   authorized governance reconcile. The reserve query contains aggregate figures
   and cannot look up either transaction record or reply.
   In `last_completed.inputs`, compare `custody_balance` against
   `operator_capital + ledger_supply + quarantined + owed_unsent_withdrawals`.
   Compare `ledger_supply` and `derived_supply` using the reported
   `last_completed.tolerance_drops`. Actual supply can be lower when the ledger
   burns fees. XRP fees are already reflected in the observed custody balance.
   Compare the new `verdict` and current `halted` flag independently. An `Ok`
   verdict clears the breach streak but leaves an existing halt in place.
4. **Keep the result inconclusive when the evidence is incomplete.** A stale or
   failed check, a missing mint result, or a mismatch that persists after
   settlement leaves the cause unresolved. Matching aggregate deltas alone cannot
   identify a mint in mixed traffic. Record the observations and the available
   transaction evidence for governance. `UnderBacked` reports a shortfall against
   the current liability floor. Pending deposits are no basis for discounting it.
   Resume remains a separate governance action.

### XRP-33 example

The host regression used 8,000,000 drops of observed custody, 1,000,000 drops of
operator capital, no quarantine or withdrawals owed, and a 2,000,000-drop mint.
It held the actual deposit driver at two fake-ledger boundaries. All values below
are integer drops or ckXRP base units.

| Phase | `ledger_supply` | `derived_supply` | Recorded verdict |
| --- | ---: | ---: | --- |
| XRP delivered, mint not yet applied | 5,000,000 | 5,000,000 | `UnexplainedSurplus` of 2,000,000. The fixture identifies the deposit that explains it. |
| Ledger applied the mint, minter awaiting reply | 7,000,000 | 5,000,000 | `SupplyMismatch`. Two checks in this phase trigger a halt despite full backing. |
| Minter recorded the successful mint | 7,000,000 | 7,000,000 | `Ok`, with `halted: true`. |

The test passed in both host build profiles. It controlled callback timing and
did not measure how often two checks can land before the reply on a replica.
The one-drop deficit control remained `UnderBacked` with or without a pending
allowance. A test-only pending amount explained the pre-mint surplus and did
not change the post-mint `SupplyMismatch`. [XRP-33 regression](../crates/minter/src/management.rs#L540)

To reproduce XRP-33 offline from the repository root:

```sh
cargo test --offline --locked -j 2 -p ckxrp-minter --lib pending_mint_reconciliation
cargo test --offline --locked -j 2 -p ckxrp-minter --lib --features independent-verification pending_mint_reconciliation
```

## Endpoint authorization

| Endpoint | Auth |
|---|---|
| `get_deposit_info`, `notify_deposit`, `withdraw_xrp` | non-anonymous caller |
| `get_minter_info`, `get_reserve_snapshot` | public aggregate reads (no registry contents) |
| `get_withdrawal_status` | owner or governance only |
| `halt`, `resume`, `force_reconcile`, `drive_withdrawals`, `recover_quarantine`, `list_quarantine`, `reset_runtime_guards` | **governance principal** (NOT controllers) |
| `xrp_transform_*` | query shims (consensus transforms) |

## Trust assumptions

The IC subnet executes the minter and holds the threshold keys. The ICRC ledger
must correctly mint and burn. The default build relies on **one rippled source**
for both deposit verification and custody reconciliation. The opt-in
`independent-verification` build requires two matching deposit observations and
pins the second reserve check to the primary XRPL ledger index. The regular
opt-in build uses mock URLs for those reads. Only the disposable Testnet profiles
substituted live providers, and withdrawal signing and confirmation still use
the original XRPL client. [Threat model](THREAT_MODEL.md#2-headline-risk--single-cluster-trust-phase-1)

## Implemented limits and remaining risks

- **Deposit admission.** Eight verification starts per authenticated caller per
  60 seconds, up to 4,096 active caller entries and 20 verification flows in
  flight globally. Excess calls return `Pending` before an XRP read. Cached
  results and a full global guard consume no caller allowance. The caller table
  is volatile. At capacity, new callers wait for entries to expire. This limits
  work per principal and is not a Sybil defense. [Caller guard](../crates/minter/src/guard.rs) · [Notify driver](../crates/minter/src/deposit.rs)
- **Automatic mint limits.** `Config::default` sets 1,000,000 XRP per transaction
  and 5,000,000 XRP in a 3,600-second reservation window. These are implementation
  defaults, not approved production parameters. The cap fields are not exposed
  in `InitArg` or by a runtime setter. The minter reserves allowance before the
  ledger call. If either cap denies a deposit still in `Verifying`, the minter
  can quarantine it because no mint request has been bound or dispatched. This
  includes a reclaimed verification with that phase recorded. A deposit with a
  `Bound` request stays `Pending` when a cap denies admission. Its original
  request remains in place and no new mint or quarantine record is created.
  The XRP-34 host tests recovered the original mint block after admission became
  available, with no increase in supply. A cap denial cannot establish whether
  that earlier mint landed. A legacy pending claim with no recorded phase is
  held before the cap checks. [Window cap test](../crates/minter/src/deposit.rs#L1647) · [Per-transaction cap test](../crates/minter/src/deposit.rs#L1740)

  Governance attribution uses a separate path capped by the quarantined amount.
  In `list_quarantine`, `resolved: true` only establishes that the claim is held
  or completed and both recovery actions are blocked. It does not prove a mint
  or refund settled. XRP-36 keeps the claim held after an ambiguous ledger call
  and records no success event. This prevents a second mint with changed transfer
  arguments or a refund after an earlier mint may have applied. A definite
  ledger transfer or timestamp rejection reopens the claim for recovery.
  [Quarantine fields](../crates/minter/ckxrp_minter.did#L67) · [Lost reply tests](../crates/minter/src/recovery.rs#L302) · [Definite rejection tests](../crates/minter/src/recovery.rs#L407)

  For attribution, reconcile the original attempt against the ICRC ledger mint
  record. Match its recipient, amount, memo and timestamp where available, and
  verify the block if the minter returned one. For a refund, use the withdrawal
  ID returned at enqueue to check `get_withdrawal_status`. A `Submitted` record
  or enqueue reply is not settlement. Match the `Confirmed` hash and ledger
  index to the validated XRPL payment. The quarantine listing contains neither
  the mint block nor the refund ID. If the evidence cannot identify the original
  transaction, leave settlement unknown. Aggregate balances do not resolve it,
  and the recovery endpoint provides no way to clear an ambiguous claim.
  [Ledger mint record](../ledger/ledger.did#L269) · [Withdrawal status fields](../crates/minter/ckxrp_minter.did#L150)

  XRP-28 reproduced and fixed an expired reservation reducing the newer
  window's charge. Each release now
  consumes its own reservation and restores allowance only in that window. The
  state tests cover rollover, release within a window and reuse of a start
  timestamp. Run the native minter suite with the `mint_window` filter in both
  build profiles to reproduce these checks.
  [Configuration and reservations](../crates/minter/src/state/mod.rs) · [Governance recovery](../crates/minter/src/recovery.rs)
- **Mint retry identity and expiry.** XRP-29 reproduced a duplicate credit in the
  default host test. Both profiles now preserve the original timestamp through
  pending evidence, and old verification replies leave newer claims intact.
  In the XRP-30 stock-ledger fixture, exact replay returned a duplicate of block 0
  with supply at 8,000,000 drops. Changing only the timestamp produced block 1
  and raised supply to 16,000,000 drops. XRP-31 host tests cover timestamp rejections
  after a newer attempt has recorded the credit or reclaimed the claim. A
  reclaimed attempt whose timestamp is rejected holds the original pending
  claim for governance review. This reply establishes only that retry's
  outcome. Recovery still requires a ledger record check for the earlier mint.
  [Deposit driver and host tests](../crates/minter/src/deposit.rs) · [Stock ledger evidence](../tools/pocketic/evidence/xrp30-2026-12-13.log)

  **XRP-37 retry binding.** Before the first ledger call, the minter persists
  the ledger ID, recipient and subaccount, drops, memo, original timestamp and
  tag. Reverification must produce the same request before it can be replayed.
  A changed request or evidence that would otherwise reject or quarantine the
  deposit leaves the bound claim pending. The binding records the request and
  does not prove ledger application. [Stored mint intent](../crates/minter/src/state/mod.rs#L200) · [Host regressions](../crates/minter/src/deposit.rs#L1093)

  **Recognizing a legacy hold.** An existing `notify_deposit` reply for a known
  hash can report `legacy pending deposit has unresolved mint history;
  governance review required` once its five-minute claim lease has expired.
  This means the stored pending claim has no phase marker and this call stopped
  before XRP verification or minting. The original call may have stopped before
  minting or may have applied a mint whose reply was lost. Before expiry, the
  same claim can return ordinary `Pending`. The interface has no read-only
  per-hash status or list of pending deposits, bindings or legacy holds.
  `list_quarantine` lists a different record type, and an empty list or a clean
  aggregate reserve snapshot cannot rule out these holds. `notify_deposit`
  is a state-changing call, so use recorded replies for diagnosis.
  [Legacy hold regression](../crates/minter/src/deposit.rs#L1291) · [Public interface](../crates/minter/ckxrp_minter.did#L187)

  **Rollback evidence.** Code from before XRP-37 does not enforce the separate
  mint phase. The existing `Pending` format is still readable, so an earlier
  build can retry claims that this build holds or binds. Before treating a
  rollback as safe for deposit operations, account for outstanding claims and
  match each original request against its ledger outcome and the corresponding
  minter result. For an applied mint, verify the ledger ID and block, recipient,
  amount, memo and timestamp against the original request and the minter's
  recorded credit. For an unapplied request, establish that it was never sent
  or obtain definitive evidence of non-application for that original request.
  A later rejection or a missing entry in incomplete history leaves the original
  outcome unknown. Without evidence covering the outstanding claims, the public
  interface cannot establish rollback safety. [Ledger mint record](../ledger/ledger.did#L269)

  **Evidence scope.** The XRP-37 handoff records passing local library tests in
  both build profiles. The paired XRP-39 development run used the frozen XRP-32
  source. The revised-source PocketIC run is tracked separately under XRP-39
  and exercises a same-Wasm upgrade. Neither the host evidence nor that
  upgrade fixture establishes rollback safety. [XRP-37 regression tests](../crates/minter/src/deposit.rs#L1093) · [XRP-39 evidence](POCKETIC_E2E.md#xrp-39-paired-mint-intent-across-upgrade-and-conflicting-evidence) · [XRP-41 forward upgrade](POCKETIC_E2E.md#xrp-41-forward-upgrade-with-a-legacy-pending-mint)
- **Cycle warning.** The existing reconciliation timer reads local IC status and
  logs one warning on entering low balance and one on recovery, with hysteresis.
  The local margin is the larger of one hour of idle burn or the attached cycles
  for a full permitted deposit batch. Missing metrics are reported as unknown.
  A sudden drain or disabled timer can prevent a warning. Boundary and recovery
  checks passed in host tests for both profiles. [Timer and warning](../crates/minter/src/management.rs)
- `attribute-and-mint` proof-of-control is an off-chain governance procedure
  (on-chain: governance-only + cap + consumable-once); cryptographic binding is
  Phase 2.
- **Upgrade recovery.** `post_upgrade` preserves stable obligations, sequence,
  and in-flight withdrawal state, clears transient guards and restarts the timers.
  Pending submissions are checked by saved hash before new signing. Caller quota,
  cycle-warning state and reserve observation history reset on upgrade. The
  recorded upgrade tests cover same-Wasm continuation, not cross-version stable
  schema migration. [Lifecycle](../crates/minter/src/lib.rs) · [PocketIC upgrade evidence](POCKETIC_E2E.md#xrp-04-upgrade-observations)
- Single custody account → global signing guard; rotating-pool seam in place for
  Phase 2.
- **Evidence age.** The reconcile driver rejects a regressing XRPL index but can
  act on a repeated index. `get_reserve_snapshot` marks old or stuck evidence stale
  for display without changing halt policy. A failed check retains the preceding
  figures as historical evidence. [Reserve snapshot](POCKETIC_E2E.md#xrp-23-public-reserve-snapshot)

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

The remaining holds are independent audit, fixes and re-audit; end-to-end XRPL
Testnet validation of the release candidate; approval of production risk caps and
provider architecture, including multi-node agreement and a separate reserve
source; and verification of `asfRequireDest` on the intended custody account.
The local limiter, upgrade timer, reserve readback and cycle alarm are available
for review within the evidence limits above. [Pre-mainnet checklist](THREAT_MODEL.md#9-pre-mainnet-checklist)
