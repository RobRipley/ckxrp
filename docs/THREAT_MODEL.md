# ckXRP threat model

> ckXRP is a **1:1 chain-key wrapped-XRP minter** — the highest-stakes canister
> class (it custodies real XRP). This document is written for an external security
> audit and is published with the code. **Not for real funds until independently
> audited.**

It was developed adversarially: an initial **design review** (78 findings across
five lenses → a prioritized must-fix list, folded into
[the design](superpowers/specs/2026-06-16-ckxrp-minter-design.md)) and **two code
reviews** of the committed implementation — the deposit/invariant/async layer
(10 confirmed findings) and the withdraw/recovery/sequence layer (9 confirmed,
including two critical recovery races). The control descriptions below reflect
the local checkout and recorded evidence as of 13 December 2026 Pacific time.

---

## 1. Assets, actors, trust boundaries

**Assets:** the XRP custodied on the XRP Ledger; the ckXRP supply (must stay
1:1-backed); the threshold Ed25519 custody key (held by the IC subnet); the
tag↔principal registry (deanonymization risk) and the event log.

**Actors:** depositors/withdrawers (authenticated IC principals); a **governance
principal** (halt/resume/recover/reconcile); IC node operators (run the subnet);
the **rippled cluster** (the single XRPL data source in Phase 1); XRPL participants
(can send to / receive from custody).

**Trust boundaries:** (a) the IC subnet — trusted for execution + threshold keys
(same trust as ckBTC/ckETH); (b) the **rippled cluster — the critical Phase-1
trust** (see §2); (c) the ICRC ledger canister — trusted to mint/burn faithfully
and treat minting-account transfers as fee-exempt (asserted, validated in the
PocketIC e2e); (d) the management canister — trusted for `schnorr_public_key` /
`sign_with_schnorr`.

---

## 2. Headline risk — single-cluster trust (Phase 1)

In the default build a **single rippled cluster** both *authorizes mints* (deposit evidence:
`validated` / `tesSUCCESS` / `delivered_amount` / `Destination`) **and** *computes
the safety invariant* (the custody `Balance` for reconciliation). A compromised or
lying endpoint can therefore both **fabricate a deposit** (mint unbacked ckXRP) and
**inflate the reported custody balance** so the under-backing halt never fires — a
same-source authorization-and-audit coupling, i.e. a **total-loss single point**,
not merely "a weaker assumption."

Implemented mitigations:

- **Automatic mint limits.** `max_mint_per_tx_drops` and
  `max_mint_per_window_drops` default to 1,000,000 and 5,000,000 XRP, with a
  3,600-second reservation window. The minter reserves synchronously before the
  ledger call. A cap denial can quarantine a deposit still in the pre-mint
  `Verifying` phase. A denied `Bound` deposit stays pending with its original
  request because that mint may have applied. These are source
  defaults. `InitArg` and the current update methods do not expose these caps.
  Each release uses the reservation's transient window identity. Late releases
  leave the newer window's counter intact even if it reused a start timestamp.
  Releases within the current window restore the reserved amount. The stable
  accounting layout and cap policy are unchanged. [Reservation code](../crates/minter/src/state/mod.rs#L672)
- **Consensus-safe outcalls:** every replica issues the same request; the
  `transform_*` functions pin the HTTP status to 200 and project only stable
  fields. This removes known volatile fields. Replicas can still disagree when
  their observations differ. Reads retry up to three attempts for transient IC
  failure, timeout or consensus loss. `submit` makes one attempt.

The opt-in `independent-verification` build requires matching validated payment
facts from two sources. The paired reserve path checks identity and balance, and
pins the second read to the primary XRPL index. Missing or conflicting deposit
evidence stays pending. Missing or conflicting reserve evidence skips the
verdict. Ordinary opt-in verification uses mock hosts. Disposable Testnet probes
verified one payment with Ripple and Tatum after XRPL Labs returned `txnNotFound`,
and one public balance with Ripple and Honeycluster. Neither pairing establishes
backend independence or sustained availability. Withdrawal signing and
confirmation still use the legacy XRPL client. The pre-mainnet provider design
still calls for multi-node agreement, a reserve source separate from mint evidence,
and approved risk-cap numbers including the manual review threshold.
[Local and provider evidence](AUDIT_PREP.md#recorded-evidence-and-reproduction)

---

## 3. XRPL protocol traps

| Trap | Mitigation | Where |
|------|------------|-------|
| **Partial payment** (`tfPartialPayment`: `Amount` ≠ delivered) | Credit `meta.delivered_amount` only; `Amount` is never read on the credit path | `xrpl/rpc.rs` transform+parser, `deposit.rs` |
| `delivered_amount` edge cases (issued-currency object, `"unavailable"`, absent) | Only a supported native drops amount can credit. Legacy parsing distinguishes rejected and quarantined cases; the paired verifier leaves missing or unparseable successful payment evidence pending | `rpc::classify_delivered`, `decide_deposit`, `independent_deposit` |
| **Outbound partial payment** (a withdrawal under-delivering) | The Payment codec emits NO `Flags`/`SendMax` — structurally impossible; locked by a canonical-order regression test | `xrpl-core/codec.rs` |
| **Base reserve / activation** | The driver requires a funded custody account and checks `balance ≥ send + fee + base_reserve`. It supplies zero owner objects in the Phase 1 wrapper | `withdraw::build_custody_payment`, `withdraw::sign_and_submit` |
| **Destination tags** (missing/wrong/zero) | Absent / `Some(0)` / unknown → quarantine (never mis-credited); `asfRequireDest` to be set on custody so the ledger rejects untagged deposits; out-of-`u32` tags rejected (no silent truncation) | `decide_deposit`, `rpc::parse_deposit_tx` |
| **X-addresses** (tag-bearing format) | The classic-address decoder rejects them (a destination never silently loses its tag) | `xrpl-core/address.rs` |
| **Sequence collisions / gaps** | One durable canister-owned `Sequence` counter + a single in-flight slot (full serialization, gap-free); reused on a never-landed refund, advanced on a consumed (tes/tec) tx | `state`, `withdraw::drive_once` |
| **`tec` lands** (consumes sequence + fee, delivers nothing) | A distinct confirm branch: refund (re-mint) + advance sequence + record the destroyed fee | `decide_withdraw_confirm`, `withdraw::confirm_in_flight` |
| **`LastLedgerSequence` replay** | On a missing lookup, refund only after the current ledger exceeds `LastLedgerSequence` plus margin and the account sequence has not advanced. If the sequence advanced, poll by the saved hash and escalate unresolved cases to an operator hold | `decide_withdraw_confirm` |
| **`terQUEUED`/`terPRE_SEQ`** | Confirmation requires a *validated* `tesSUCCESS` tx-by-local-hash; a submit ack is never treated as final | `confirm_in_flight` |
| **Local tx hash** | `SHA512Half(TXN\0 ‖ blob)` computed locally; the RPC's reported hash is never trusted | `xrpl-core/sign.rs` |
| **Non-Payment inbound XRP** (`EscrowFinish`/`PaymentChannelClaim`/`AccountDelete` sweep) | Increases custody with no mint provenance → surfaces as **unexplained surplus** (alarmed, not silently normal); recovery requires a verifiable Payment with `delivered_amount` + tag | `state/invariant.rs`, threat note below |

---

## 4. Internet-Computer / async-safety

- **Deposit idempotency:** the driver claims the hash synchronously before the XRP
  verification await. It uses a transaction-hash memo and a `created_at_time`
  fixed at first claim. The terminal CAS (`finish_deposit_if_pending`) prevents a
  duplicate `DepositMinted` event if two attempts finalize the same pending record.
  XRP-29 verified that both build profiles preserve the timestamp when pending
  evidence follows an uncertain mint and that delayed verification replies leave
  newer claims intact. In XRP-30, replaying the original request on the pinned stock
  ledger returned a duplicate of block 0. Changing only the timestamp produced a
  second mint in block 1. [Deposit driver](../crates/minter/src/deposit.rs) · [Stock ledger run](../tools/pocketic/evidence/xrp30-2026-12-13.log)
- **Retry binding and legacy holds.** XRP-37 durably binds the ledger ID,
  recipient and subaccount, amount, memo, original timestamp and tag before the
  first mint call. A retry must verify back to that request. A different request
  or contradictory evidence leaves the hold in place and cannot authorize a
  different mint or quarantine recovery. A pre-binding pending record has no
  phase marker. After its lease expires, an eligible `notify_deposit` returns
  the legacy pending governance-review error. That response establishes the
  hold and leaves the earlier mint outcome unknown. Before expiry the reply can
  be ordinary `Pending`. The public interface cannot enumerate these claims or
  read a stored mint binding. The paired integration has its own XRP-39 record,
  separate from the host regressions. [Retry tests](../crates/minter/src/deposit.rs#L1093) · [Legacy hold regression](../crates/minter/src/deposit.rs#L1291) · [Integration evidence](POCKETIC_E2E.md#xrp-39-paired-mint-intent-across-upgrade-and-conflicting-evidence)
- **Dedup-window edge:** the ledger maps `TooOld` or `CreatedInFuture` to
  `TimestampOutOfWindow`. A rejection establishes the outcome of that ledger call.
  XRP-31 verified that both profiles leave the newer outcome intact when the
  callback has lost its claim. A reclaimed attempt with an unresolved prior mint
  keeps the original pending record and timestamp and reports governance review.
  A first-attempt timestamp rejection can still enter governance quarantine.
  Any recovery of an unresolved prior mint requires ledger reconciliation.
  [Expiry callback and host regression cases](../crates/minter/src/deposit.rs)
- **Burn ordering:** the withdrawal intent is committed **synchronously** (no
  await) before any burn. The ledger burn uses the committed intent and deduplication
  inputs. The callback then records accepted burn and owed XRP.
- **Halt re-check:** halt is re-checked after the verify await and before the mint
  commit (it may flip mid-saga); the withdraw engine blocks new burns/signs while
  halted but keeps confirm/refund running (the halt matrix).
- **Concurrency controls:** global in-flight verification cap (cycle-drain guard);
  one withdrawal in flight at a time; the reconcile timer has a single-flight guard
  so overlapping cycles can't double-count breaches. The withdraw burn step is a
  **CAS** (`burn_withdrawal_cas`) so a concurrent tick can't double-count `owed` or
  the burn tally; a persistently-failing burn is bounded (`MAX_BURN_ATTEMPTS`) so it
  can't pin the engine head; a sequence anomaly (chain sequence advanced past ours,
  tx not found) sets a durable **operator hold** + re-syncs the local Sequence
  rather than stranding the queue (*code-review fixes*).
- **Guard trap-leak:** IC traps don't run `Drop`, so a trap can leave a transient
  guard set after an await. `post_upgrade` and the governance `reset_runtime_guards`
  endpoint clear `reconcile_running`, `drive_running`, and the verification
  counter. The withdrawal slot is durable and stays in place. Guard reset is an
  operator recovery action; it does not establish the outcome of an XRP payment
  or ledger call.
- **Untrusted responses:** transforms reduce XRP response bodies to fields used
  by the minter. Unparseable bodies become error markers or missing evidence,
  depending on the path.
- **Upgrades:** stable records persist and `post_upgrade` restarts the timers
  without reinitializing or replaying the event log. The driver can reconstruct
  an absent slot from a submitted record before signing another withdrawal.
  PocketIC exercised same-Wasm upgrade after submit, followed by delayed success
  or a definitive failure and one refund. Cross-version stable schema migration
  and interruption at other await points remain unverified by that fixture.
  Caller quota, cycle warning state and public reserve observation history are
  volatile. [Upgrade evidence](POCKETIC_E2E.md#xrp-04-upgrade-observations)
- **Rollback exposure.** The new mint phase is stored separately from the
  existing `SeenState`. A build without binding enforcement can read the older
  pending format and act without that protection. Before rollback with deposit
  operations available, the evidence must cover outstanding claims and identify
  their original ledger outcome. Compare the exact request with the ledger mint
  record and the minter's credit record, or establish that the original request
  did not apply. A later failure and an empty quarantine listing do not establish
  this. [Stable mint phase](../crates/minter/src/state/mod.rs#L211) · [Operator evidence](AUDIT_PREP.md#implemented-limits-and-remaining-risks)

---

## 5. Supply invariant & reconciliation

The implemented check requires `custody ≥ operator_capital + ledger_supply +
quarantined + owed_unsent`. The surplus comparison adds the `pending_mints`
input, which is currently an unmeasured placeholder reported as zero. A verified
deposit can explain surplus while its amount is outside `ledger_supply`. Once
the ledger mints it, that amount belongs in actual supply. Adding it to a pending
allowance at that point would count it twice. The code uses observed custody with
XRPL fees already reflected there. `FeeDestroyed` records fees for operator
review. The code does not subtract them separately from obligations.
[Invariant](../crates/minter/src/state/invariant.rs) · [Snapshot inputs](../crates/minter/src/management.rs)

The supply comparison is one-sided: actual ledger supply above event-derived
supply plus tolerance counts as a breach. Actual supply may be lower because
ICRC fees can be burned without a minter event. If the ledger applies a mint and
the callback is delayed, `ledger_supply` can lead `derived_supply` even with
full backing. XRP-33 modeled that interleaving: two checks before the callback
triggered a halt. After settlement, the next check returned `Ok` and cleared the
breach streak. The halt stayed set. A pending amount would not prevent that halt
because the supply comparison precedes the surplus allowance. Unexplained surplus
and skipped checks preserve an existing breach streak. `resume` is a governance
decision and clears halt and the withdrawal operator hold without running a
fresh reconciliation. [XRP-33 regression](../crates/minter/src/management.rs#L540) · [Governance controls](../crates/minter/src/lib.rs#L405)

The driver rejects regressing XRPL indexes. The paired reserve reader checks two
responses at the same XRPL index. The ICRC supply read and event tally can still
observe different phases of a mint or burn. Repeated high custody readings at a
nondecreasing but old index can mask a shortfall. The public query marks a stuck
or old observation stale after two reconcile intervals for display. That status
does not change which observations the driver acts on. Unavailable or disputed
evidence leaves the last completed figures available as historical context.
Neither fresh-looking aggregates nor an `Ok` verdict can prove which specific
mint settled. Compare a fresh observation with local transaction evidence before
attributing a discrepancy to timing. [Public reserve evidence](POCKETIC_E2E.md#xrp-23-public-reserve-snapshot) · [Operator guidance](AUDIT_PREP.md#reading-a-local-reserve-snapshot)

---

## 6. Authorization & abuse

- **Anonymous principal rejected** on every state-mutating / tag-issuing endpoint.
- **Governance principal** (stored at init, NOT the canister controllers) gates
  halt/resume/recover/force-reconcile/drive/reset-guards. A cap denial can send an
  unbound `Verifying` deposit to quarantine. Denied `Bound` mints retain their
  original request and stay pending, preserving the XRP-34 protection for an
  uncertain prior mint. Legacy records without a phase marker are held before
  any mint cap decision. [Cap-denial tests](../crates/minter/src/deposit.rs#L1647)
- **Quarantine claim and settlement.** Attribution is capped by the quarantined
  amount. The minter claims the record synchronously before a mint or refund
  enqueue. `list_quarantine` reports `resolved: true` for that claim as well as
  for a completed recovery. XRP-36 keeps the claim held after an ambiguous ledger
  call, so neither a fresh attribution nor a refund can follow a possibly applied
  mint. It records no success event. A definite ledger transfer or timestamp
  rejection reopens the record. Establish attribution from the matching ledger
  mint record, or refund from a confirmed withdrawal and its validated XRP
  payment. The flag alone confirms neither. [Lost reply tests](../crates/minter/src/recovery.rs#L302) · [Definite rejection tests](../crates/minter/src/recovery.rs#L407) · [Operator guidance](AUDIT_PREP.md#implemented-limits-and-remaining-risks)
- **Deposit crediting keys off the on-chain DestinationTag registry**, never the
  caller — so one user cannot notify another's tx hash to credit themselves.
- **Registry privacy:** `get_deposit_info` returns only the caller's own tag; the
  tag↔principal map is never exposed via query/dashboard; the event log does not
  co-locate principal and tag. `get_withdrawal_status` is owner/governance-gated.
- **Tag-counter / registry-growth:** per-principal tag cap bounds
  subaccount-enumeration; tags allocated atomically (no await before persist).
- **Cycle-drain:** deposit verification has a cheap hash-shape check, a global
  cap of 20 in-flight flows and a local limit of eight starts per caller in 60
  seconds. The per-caller table holds at most 4,096 active entries. At capacity,
  new callers wait for a slot to expire. A denied attempt returns `Pending`
  without a further XRP read, and completed results remain readable. Many distinct
  principals can still compete for the finite table. [Limiter evidence](POCKETIC_E2E.md#xrp-19-public-per-caller-deposit-limiter)
- **Cycle warning:** the reconciliation timer uses local IC status, idle burn and
  reserved cycles to estimate the freezing floor of the main balance. It logs at
  entry to the warning zone and again on recovery above a higher threshold.
  Unavailable metrics are reported as unknown. This warning assumes at least one
  scheduled tick runs before depletion. It has no funding or halt side effect.
  Its boundaries, repeat suppression and recovery passed host tests in both
  builds. [Warning implementation](../crates/minter/src/management.rs#L270) · [Host reproduction](AUDIT_PREP.md#build--verify-reproducible)

**Residual (hardening / Phase 2):** **proof-of-control** binding for
`attribute-and-mint` (today an off-chain governance procedure — the on-chain code
enforces governance-only + cap + consumable-once; the cryptographic source↔principal
binding, e.g. a signed challenge or a follow-up memo tx from the source, is hardened
on-chain in Phase 2).

---

## 7. Liveness / operational

- A committed withdrawal can stay pending, become confirmed or refunded, or
  require operator review. The unresolved-sequence branch holds further signing.
  `Failed` for that anomaly does not discharge the owed amount.
- The single-custody-account signing guard is effectively global: one stuck
  withdrawal can hold signing for the LLS window (~75 ledgers). The
  expiry rule bounds the never-landed case when the chain sequence remains
  unconsumed. Missing confirmation after sequence consumption can persist under
  operator hold. The **rotating-account pool**
  (the `custody(index)` seam is already in place) is the Phase-2 throughput/blast-
  radius mitigation. *(Residual: a bounded FIFO so a single tx never starves the
  queue is a hardening follow-up.)*
- Quarantine attribution requires governance evidence; refund-to-source is the
  default low-risk path and re-opens on a failed delivery for retry.

---

## 8. Out of scope (Phase 2+)

Production multi-node rippled consensus; dynamic open-ledger fees (Phase 1 uses a conservative
fixed fee the user bears); issued tokens / trust lines; the XRPL DEX; the
auto-scanning deposit observer (Phase 1 is notify-then-verify, so un-notified
deposits legitimately sit in custody as surplus); a rotating custody-account pool;
SNS/NNS decentralization (only after the system is credible and audited).

---

## 9. Pre-mainnet checklist

Independent audit, fixes and re-audit; end-to-end validation of the release
candidate on XRPL Testnet; approval of production risk caps and provider design,
including multi-node agreement and a secondary reserve source; and verification
of `asfRequireDest` on the intended custody account. The per-caller limit,
withdrawal resume timer and cycle warning are implemented locally. Their evidence
and limitations are recorded in [audit preparation](AUDIT_PREP.md).
