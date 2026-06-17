//! ckXRP minter canister — 1:1 chain-key wrapped XRP on the Internet Computer.
//!
//! Deposit native XRP → mint ckXRP 1:1; burn ckXRP → withdraw native XRP. Real XRP
//! is custodied on the XRP Ledger at a single threshold-Ed25519 account; ckXRP is a
//! standard ICRC-1/2/3 token whose minting account is this canister.
//!
//! This is the canister crate. It builds on the pure [`xrpl_core`] primitives and
//! adds the IC-coupled machinery in [`xrpl`] (threshold signing, rippled HTTPS
//! outcalls). The deposit/withdraw state machines, the ICRC ledger client, the
//! event-sourced stable state, the supply invariant, and the canister endpoints
//! are layered on in subsequent build phases.
//!
//! Status: **NOT for real funds until independently audited.** Phase 1 reads a
//! single rippled cluster — see the threat model.

pub mod xrpl;
