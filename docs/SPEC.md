# ckXRP — design + threat model

ckXRP is a **1:1 chain-key wrapped XRP** token on the Internet Computer. Deposit
native XRP, mint ckXRP; burn ckXRP, withdraw native XRP. The real XRP is held on
the XRP Ledger at addresses controlled by threshold Ed25519 (the IC subnet holds
the keys — no bridge, no custodian). This repo is **independent of Rumi**; Rumi
may later consume ckXRP as an ordinary ICRC token, nothing more.

**There is no CDP, no collateral ratio, and no liquidation in ckXRP.** Those are
concerns of a protocol that *uses* ckXRP as collateral, not of the wrapper.

## Architecture (mirrors ckBTC / ckETH)

Two canisters:

1. **ckXRP ledger** — DFINITY's standard `ic-icrc1-ledger` (ICRC-1/2/3). The
   minter is the ledger's minting account. This part is routine config.
2. **ckXRP minter** — the real work. Responsibilities:
   - Detect confirmed XRP deposits (HTTPS outcalls to a public `rippled` node —
     there is no XRP RPC canister on the IC, unlike BTC/ETH).
   - Mint ckXRP 1:1 to the depositor on a validated deposit.
   - On burn, threshold-sign + submit an XRPL `Payment` to withdraw native XRP.
   - Maintain and continuously check the supply invariant.

## Custody model (decision)

Each XRPL address requires a base reserve (~1 XRP) to exist, so per-user derived
addresses burn a reserve per user. **Recommended: a single custody account +
per-user destination tags** (the exchange model) — one funded account, no
per-user reserve, deposits routed by tag. Alternative: per-principal
threshold-derived addresses (simpler crediting, costlier). Pick the tag model
unless there's a reason not to; record the choice here.

> **Decision (recorded):** single custody account + per-user destination tags.
> With threshold Ed25519 the key security is identical regardless of account
> count; multiple accounts only spread blast-radius/operational risk at the cost
> of N `Sequence` counters. The custody account is abstracted behind a
> `custody(index)` derivation path so a rotating pool is a localized later change.
> The account is pre-funded from operator capital at genesis (its base reserve is
> `operator_capital`, excluded from user backing). See
> [the minter design](superpowers/specs/2026-06-16-ckxrp-minter-design.md).

## Deposit flow (notify-then-verify)

1. User is shown the custody address + their destination tag.
2. User sends XRP (must exceed the base reserve on first activation).
3. User notifies the minter (submits the tx hash), or an observer scans.
4. Minter verifies via `rippled` `tx`: `validated == true`, `tesSUCCESS`, and
   **credits `meta.delivered_amount`, NOT the `Amount` field** (see traps).
5. Minter mints `delivered_amount` of ckXRP to the depositor's principal.

## Withdraw flow

1. User burns ckXRP on the ledger (or approves the minter to).
2. Minter reads sequence/balance/reserve, builds a `Payment`, signs
   `STX\0 ‖ blob` with threshold Ed25519, inserts `TxnSignature`, submits.
3. Minter returns the locally computed tx hash (never trusts the RPC's).
4. One in-flight signed tx per account (sequence serialization; see traps).

## Supply invariant

`total ckXRP supply == XRP held across custody addresses − reserves`. Reconcile
on a timer; on divergence, **halt minting and alarm** (do not auto-correct).
Mirror the supply-reconcile + invariant pattern from the reference rail.

## XRPL security traps (the part that bites — review these first)

- **Partial payments.** `tfPartialPayment` lets `Amount` ≠ what actually arrived
  — the classic exchange-drainer. ALWAYS credit `meta.delivered_amount`, never
  `Amount`. (The reference rail's `tx` parser does NOT yet read delivered_amount;
  add it.)
- **Base reserve / activation.** A first deposit below the base reserve never
  activates the account. Surface this on the deposit UX; the minter's send-max
  must always leave `reserve_base + fee` behind.
- **Destination tag accounting.** With the single-account model, a missing or
  wrong tag means an uncreditable deposit — define the unmatched-deposit policy.

  > **Policy (recorded):** quarantine + governance recovery. An unmatched deposit
  > (no tag, `Some(0)`, or an unknown tag) is recorded as `Quarantined` and NEVER
  > auto-moved. Refund-to-source is the default recovery; `attribute-and-mint`
  > requires proof of control of the source XRPL account + governance approval and
  > is capped at the verified `delivered_amount`. `asfRequireDest` is set on the
  > custody account so the ledger rejects untagged deposits up front. Quarantined
  > drops are a first-class term in the supply invariant.
- **Sequence serialization.** XRPL uses a per-account `Sequence` (like a nonce).
  Two concurrent sends collide. Serialize per account (guard/mutex).
- **Single-cluster trust.** Phase 1 reads from one `rippled` cluster — a weaker
  assumption than ckBTC's Bitcoin-integration consensus. Multi-node agreement is
  Phase 2. Document the trust assumption prominently.
- **Local tx hash.** Compute `SHA512Half(TXN\0 ‖ signed_blob)` locally; never
  trust a single node's reported hash.

## Reuse: port the XRPL primitives

A tested, **golden-vector-locked** (against xrpl.js) implementation of the XRPL
primitives exists and should be ported as the foundation. Source:
`/Users/robertripley/coding/rumi-protocol-v2/src/rumi_protocol_backend/src/chains/xrp/`
— `address.rs` (RIPEMD160(SHA256(0xED‖pk)) + Base58Check RIPPLE), `codec.rs`
(Payment binary codec), `sign.rs` (STX/TXN hashing, 0xED SigningPubKey),
`ted25519.rs` (threshold derive/sign), `xrp_rpc.rs` (account_info/server_state/
submit/tx + consensus-safe transforms + retry), `testdata/xrp_kat.json`, and the
generator at `/Users/robertripley/coding/rumi-protocol-v2/tools/xrp-kat/`.
Re-verify the golden vectors after porting. Extend `xrp_rpc` to parse
`delivered_amount` for deposit crediting.

## Security posture

1. Build with TDD + golden vectors; write the threat model out in full.
2. Prove end-to-end on **XRPL testnet** (altnet) via PocketIC + a mock rippled.
3. Open-source it; publish the threat model.
4. **Independent security audit before it custodies any real XRP.** This is a
   1:1 minter holding real funds — the highest-stakes canister class.
5. Decentralize control (SNS, or pursue NNS adoption / DFINITY chain-key-XRP
   interest) only AFTER it is credible and audited — adoption is the reward for
   security, not a substitute for it.

## Build phases

- **P0** — workspace skeleton; port + re-verify the XRPL primitives; add
  `delivered_amount` parsing.
- **P1** — ledger config; minter skeleton; threshold key resolution + custody
  address/tag derivation.
- **P2** — deposit notify-then-verify → mint; supply ledger + invariant.
- **P3** — burn → withdraw (sign + submit + confirm); sequence guard.
- **P4** — reconciliation + recovery endpoints; testnet end-to-end (PocketIC +
  mock rippled).
- **P5** — threat model writeup, hardening, audit prep.

## Out of scope (for now)

Multi-node `rippled` consensus, dynamic fees, issued tokens / trust lines, the
XRPL DEX, and anything CDP/liquidation-related (that lives in the consumer).
