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
incl. **2 critical recovery races**) — **all fixed**. Findings and their
dispositions are referenced inline below.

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

In Phase 1 a **single rippled cluster** both *authorizes mints* (deposit evidence:
`validated` / `tesSUCCESS` / `delivered_amount` / `Destination`) **and** *computes
the safety invariant* (the custody `Balance` for reconciliation). A compromised or
lying endpoint can therefore both **fabricate a deposit** (mint unbacked ckXRP) and
**inflate the reported custody balance** so the under-backing halt never fires — a
same-source authorization-and-audit coupling, i.e. a **total-loss single point**,
not merely "a weaker assumption."

Phase-1 mitigations (all governance-tunable, named in `Config`):
- **Per-tx mint ceiling** `max_mint_per_tx_drops` and **rolling-window ceiling**
  `max_mint_per_window_drops` (reserved synchronously before the mint, so
  concurrent in-flight mints cannot collectively exceed it). Over-cap deposits
  quarantine for manual review rather than auto-minting.
- **Consensus-safe outcalls:** every replica issues the same request; the
  `transform_*` functions pin the HTTP status to 200 and project only stable
  fields, so a round-robin cluster cannot void consensus or leak a volatile field.
- Reads are consensus-retry-wrapped; `submit` is single-attempt (never
  blind-resubmit).

Pre-mainnet (Phase 2): **multi-node rippled agreement** for the reconcile and the
deposit-verification reads, an **independent secondary balance source** distinct
from the mint-evidence source, and a manual-review threshold above a configured
value. The audit will expect named numbers here, not "Phase 2 will fix it."

---

## 3. XRPL protocol traps

| Trap | Mitigation | Where |
|------|------------|-------|
| **Partial payment** (`tfPartialPayment`: `Amount` ≠ delivered) | Credit `meta.delivered_amount` only; `Amount` is never read on the credit path | `xrpl/rpc.rs` transform+parser, `deposit.rs` |
| `delivered_amount` edge cases (issued-currency object, `"unavailable"`, absent) | Issued-currency / absent → reject; `"unavailable"` → quarantine; only a native drops string credits | `rpc::classify_delivered`, `decide_deposit` |
| **Outbound partial payment** (a withdrawal under-delivering) | The Payment codec emits NO `Flags`/`SendMax` — structurally impossible; locked by a canonical-order regression test | `xrpl-core/codec.rs` |
| **Base reserve / activation** | Custody pre-funded from operator capital at genesis (excluded from backing); withdrawals reserve-check `balance ≥ send + fee + base + owner_count·inc` | `withdraw::build_custody_payment`, `ledger/README.md` |
| **Destination tags** (missing/wrong/zero) | Absent / `Some(0)` / unknown → quarantine (never mis-credited); `asfRequireDest` to be set on custody so the ledger rejects untagged deposits; out-of-`u32` tags rejected (no silent truncation) | `decide_deposit`, `rpc::parse_deposit_tx` |
| **X-addresses** (tag-bearing format) | The classic-address decoder rejects them (a destination never silently loses its tag) | `xrpl-core/address.rs` |
| **Sequence collisions / gaps** | One durable canister-owned `Sequence` counter + a single in-flight slot (full serialization, gap-free); reused on a never-landed refund, advanced on a consumed (tes/tec) tx | `state`, `withdraw::drive_once` |
| **`tec` lands** (consumes sequence + fee, delivers nothing) | A distinct confirm branch: refund (re-mint) + advance sequence + record the destroyed fee | `decide_withdraw_confirm`, `withdraw::confirm_in_flight` |
| **`LastLedgerSequence` replay** | Submit-once + refund-on-expiry: once `current_ledger > LLS` the tx can never apply, so refund + reuse the unconsumed sequence is collision-free (no LLS-bumped rehash → no confirm-by-hash ambiguity) | `decide_withdraw_confirm` |
| **`terQUEUED`/`terPRE_SEQ`** | Confirmation requires a *validated* `tesSUCCESS` tx-by-local-hash; a submit ack is never treated as final | `confirm_in_flight` |
| **Local tx hash** | `SHA512Half(TXN\0 ‖ blob)` computed locally; the RPC's reported hash is never trusted | `xrpl-core/sign.rs` |
| **Non-Payment inbound XRP** (`EscrowFinish`/`PaymentChannelClaim`/`AccountDelete` sweep) | Increases custody with no mint provenance → surfaces as **unexplained surplus** (alarmed, not silently normal); recovery requires a verifiable Payment with `delivered_amount` + tag | `state/invariant.rs`, threat note below |

---

## 4. Internet-Computer / async-safety

- **Deposit exactly-once:** a synchronous compare-and-set claim of the tx hash
  BEFORE any await; the idempotent mint (memo = decoded tx hash + a `created_at_time`
  fixed at first claim) is the backstop; the durable terminal write is a **CAS**
  (`finish_deposit_if_pending`) so a stale-reclaim of a slow-but-successful mint
  cannot double-append `DepositMinted` (which previously over-counted the tally and
  tripped a spurious halt — *code-review fix*).
- **24h dedup-window edge:** an aged-out `created_at_time` (`TooOld`/
  `CreatedInFuture`) is surfaced as `LedgerError::TimestampOutOfWindow` and routes
  the deposit to **quarantine** (still backed, recover via fresh-timestamp
  attribute-and-mint) rather than looping forever on a stale timestamp
  (*code-review fix*).
- **Burn ordering:** the withdrawal intent is committed **synchronously** (no
  await, no trap window) before any burn; the burn is then driven idempotently, so
  a callback trap can never leave a burned-but-unrecorded (owed-but-lost)
  withdrawal.
- **Halt re-check:** halt is re-checked after the verify await and before the mint
  commit (it may flip mid-saga); the withdraw engine blocks new burns/signs while
  halted but keeps confirm/refund running (the halt matrix).
- **Single-flight everywhere:** in-flight verification cap (cycle-drain guard);
  one withdrawal in flight at a time; the reconcile timer has a single-flight guard
  so overlapping cycles can't double-count breaches. The withdraw burn step is a
  **CAS** (`burn_withdrawal_cas`) so a concurrent tick can't double-count `owed` or
  the burn tally; a persistently-failing burn is bounded (`MAX_BURN_ATTEMPTS`) so it
  can't pin the engine head; a sequence anomaly (chain sequence advanced past ours,
  tx not found) sets a durable **operator hold** + re-syncs the local Sequence
  rather than stranding the queue (*code-review fixes*).
- **Guard trap-leak:** IC traps don't run `Drop`, so a trap/upgrade mid-cycle could
  leak a transient single-flight guard. The transient guards (`reconcile_running`,
  the verification counter) are reset in `post_upgrade` and via a governance
  `reset_runtime_guards` endpoint (the in-flight WITHDRAWAL slot is NOT reset — it
  tracks a real submitted tx the confirm path reconciles) (*code-review fix*).
- **Untrusted responses:** outcall/ledger data is parsed with total functions
  (no `unwrap`/`expect` on external data); the consensus transforms collapse
  unparseable bodies to a `parse_error` that fails closed.
- **Upgrades:** authoritative state lives in `StableBTreeMap`s/cells and persists
  directly (no full event-log replay — replay-at-scale would brick upgrades); the
  event log is an audit trail. `post_upgrade` does not re-run init. *(Residual:
  the post-replay saga-resume timer that reconciles in-flight withdrawals against
  XRPL before signing is specified (design §8) and is a P4/hardening follow-up.)*

---

## 5. Supply invariant & reconciliation

Safety floor (always): `custody ≥ operator_capital + supply + quarantined +
owed_unsent`. Full identity for surplus detection adds `pending_mints` and nets
`destroyed_fees`. The reconcile is a **three-way** check (custody vs ledger
`total_supply` vs the event-derived running tally); a divergence in either
direction is acted on — under-backing/supply-mismatch auto-halt after a **persistent
breach** (two consecutive cycles, so a single transient interleaving doesn't
spuriously halt), and an unexplained surplus alarms (it can mask a shortfall) and
does **not** clear the breach streak (*code-review fix*). Snapshots require a
**monotonic non-decreasing validated ledger index** (a regressed single-cluster
read is skipped) (*code-review fix*).

Notes / residuals: reconciliation-read staleness is **fail-dangerous in one
direction** (custody stale-high masks a shortfall) — mitigated by the monotonic
guard + persistence requirement; pinning both reads to one ledger index is a
hardening follow-up. Destroyed fees (a landed `tec`/failed refund burns the XRPL
fee with no offsetting burn) lower custody and must be replenished from an operator
fee buffer; they are tracked (`FeeDestroyed` events / the tally) for operator
visibility.

---

## 6. Authorization & abuse

- **Anonymous principal rejected** on every state-mutating / tag-issuing endpoint.
- **Governance principal** (stored at init, NOT the canister controllers) gates
  halt/resume/recover/force-reconcile/drive/reset-guards. Recovery mints are capped
  at the verified `delivered_amount` and **consumable exactly once** (refund XOR
  attribute) — the consumable-once lock is claimed **synchronously before** the mint
  await (mirroring the deposit FSM), so a concurrent / retried recovery cannot
  double-mint or both-refund-and-attribute (*code-review critical fix*).
- **Deposit crediting keys off the on-chain DestinationTag registry**, never the
  caller — so one user cannot notify another's tx hash to credit themselves.
- **Registry privacy:** `get_deposit_info` returns only the caller's own tag; the
  tag↔principal map is never exposed via query/dashboard; the event log does not
  co-locate principal and tag. `get_withdrawal_status` is owner/governance-gated.
- **Tag-counter / registry-growth:** per-principal tag cap bounds
  subaccount-enumeration; tags allocated atomically (no await before persist).
- **Cycle-drain:** the verify outcall is behind the in-flight cap + the non-anonymous
  gate + a cheap hash-shape check.

**Residuals (hardening / Phase 2):** a **per-caller** rate limit on `notify_deposit`
(today only a global in-flight cap is enforced); **proof-of-control** binding for
`attribute-and-mint` (today an off-chain governance procedure — the on-chain code
enforces governance-only + cap + consumable-once; the cryptographic source↔principal
binding, e.g. a signed challenge or a follow-up memo tx from the source, is hardened
on-chain in Phase 2); a cycle-balance alarm above the freezing threshold.

---

## 7. Liveness / operational

- A withdrawal whose burn committed is durable; it is delivered (confirmed),
  re-minted (refunded), or marked `Failed`/`NeedsOperator` (never silently lost).
- The single-custody-account signing guard is effectively global: one stuck
  withdrawal can hold signing for the LLS window (~75 ledgers). The
  submit-once/refund-on-expiry policy bounds this, and the **rotating-account pool**
  (the `custody(index)` seam is already in place) is the Phase-2 throughput/blast-
  radius mitigation. *(Residual: a bounded FIFO so a single tx never starves the
  queue is a hardening follow-up.)*
- Quarantine attribution requires governance evidence; refund-to-source is the
  default low-risk path and re-opens on a failed delivery for retry.

---

## 8. Out of scope (Phase 2+)

Multi-node rippled consensus; dynamic open-ledger fees (Phase 1 uses a conservative
fixed fee the user bears); issued tokens / trust lines; the XRPL DEX; the
auto-scanning deposit observer (Phase 1 is notify-then-verify, so un-notified
deposits legitimately sit in custody as surplus); a rotating custody-account pool;
SNS/NNS decentralization (only after the system is credible and audited).

---

## 9. Pre-mainnet checklist

Independent audit → fix → re-audit; prove end-to-end on **XRPL altnet** (testnet)
via the PocketIC + mocked-outcall harness and a live altnet run; set the Phase-1
risk-cap numbers; bring forward multi-node rippled agreement + the secondary
reconcile source; wire the per-caller rate limit, the saga-resume timer, the cycle
alarm, and `asfRequireDest` on custody. See [AUDIT_PREP.md](AUDIT_PREP.md).
