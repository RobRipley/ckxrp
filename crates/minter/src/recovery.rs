//! Governance recovery of quarantined (uncreditable) deposits.
//!
//! Two actions, both governance-gated, capped at the verified delivered amount,
//! and consumable exactly once (a record can be refunded XOR attributed, never
//! both):
//!  - **RefundToSource** (the default, lower-risk): send the quarantined drops back
//!    to the original sending XRPL address. Enqueued as a `QuarantineRefund`
//!    withdrawal so it flows through the SAME sequence allocator + single-in-flight
//!    signing lock as every other custody tx; resolved on confirm, re-opened if it
//!    fails to deliver.
//!  - **AttributeAndMint** (exceptional): mint the quarantined drops to an IC
//!    account. Governance MUST verify proof of control of the source XRPL account
//!    out-of-band first (the on-chain code enforces governance-only + cap +
//!    consumable-once; the cryptographic sender↔principal binding is a documented
//!    governance procedure, hardened on-chain in Phase 2). See the threat model.

use candid::{CandidType, Deserialize, Principal};

use crate::clients::LedgerClient;
use crate::state::events::Event;
use crate::state::{self, Config, WithdrawalKind, WithdrawalRecord, WithdrawalState};
use crate::types::{StorableAccount, TxHash};

#[derive(CandidType, Deserialize, Clone, Debug)]
pub enum RecoveryAction {
    /// Send the quarantined drops back to the original sending XRPL address.
    RefundToSource,
    /// Attribute the quarantined deposit to an IC account and mint it.
    AttributeAndMint {
        owner: Principal,
        subaccount: Option<[u8; 32]>,
    },
}

/// 32-byte idempotency memo for an attribute-and-mint, in a namespace distinct
/// from the deposit-credit memo (a quarantined deposit was never credited, so this
/// is belt-and-suspenders).
fn attribute_memo(hash: &TxHash) -> Vec<u8> {
    let mut m = hex::decode(hash.as_str()).unwrap_or_default();
    m.resize(32, 0);
    if let Some(b) = m.first_mut() {
        *b ^= 0xFF;
    }
    m
}

/// Resolve a quarantined deposit. Governance-gated at the endpoint.
pub async fn recover_quarantine(
    ledger: &impl LedgerClient,
    cfg: &Config,
    minter: Principal,
    tx_hash: String,
    action: RecoveryAction,
    now: u64,
) -> Result<String, String> {
    let h = TxHash::normalized(&tx_hash);
    let rec = state::get_quarantine(&h).ok_or("no quarantine record for that tx hash")?;
    if rec.resolved {
        return Err("quarantine already resolved or recovery in progress".to_string());
    }

    match action {
        RecoveryAction::AttributeAndMint { owner, subaccount } => {
            if owner == Principal::anonymous() {
                return Err("cannot attribute to the anonymous principal".to_string());
            }
            let account = StorableAccount::new(owner, subaccount);
            // CLAIM the record SYNCHRONOUSLY before the mint await (mirroring the
            // deposit FSM's claim-before-await). This — not the memo — is what makes
            // attribute consumable-exactly-once: a concurrent attribute (to a
            // different account / a different `now`) or a racing refund observes
            // `resolved == true` and bails BEFORE minting, so the record can never be
            // double-minted or both refunded AND attributed.
            if !state::mark_quarantine_resolved(&h) {
                return Err("quarantine already being recovered".to_string());
            }
            // Capped at the verified delivered amount (rec.drops); idempotent mint.
            match ledger
                .mint(account, rec.drops, attribute_memo(&h), now)
                .await
            {
                Ok(block) => {
                    state::append_event(Event::QuarantineResolved {
                        tx_hash: h.0.clone(),
                        action: "attribute".to_string(),
                        drops: rec.drops,
                        minted: rec.drops,
                    });
                    Ok(format!(
                        "attributed {} drops to {owner} at block {block}",
                        rec.drops
                    ))
                }
                Err(e) => {
                    // Re-open so governance can retry/attribute again (no mint happened
                    // — or it deduped; either way the record is releasable).
                    state::reopen_quarantine(&h);
                    Err(format!("attribute mint failed: {e:?}"))
                }
            }
        }
        RecoveryAction::RefundToSource => {
            let source = rec
                .source
                .clone()
                .ok_or("no source address recorded; cannot refund-to-source")?;
            if rec.drops <= u128::from(cfg.fee_drops) {
                return Err("quarantined amount does not cover the network fee".to_string());
            }
            let send = u64::try_from(rec.drops - u128::from(cfg.fee_drops))
                .map_err(|_| "quarantined amount too large".to_string())?;
            // Consumable-once: claim the record so it can't be double-enqueued or
            // also attributed; the engine re-opens it if the refund fails to land.
            if !state::mark_quarantine_resolved(&h) {
                return Err("quarantine already being recovered".to_string());
            }
            let id = state::next_withdrawal_id();
            state::put_withdrawal(WithdrawalRecord {
                id,
                kind: WithdrawalKind::QuarantineRefund {
                    tx_hash: h.0.clone(),
                },
                owner: minter, // sentinel: a quarantine refund mints nothing on failure
                subaccount: None,
                amount: rec.drops,
                destination: source,
                destination_tag: None,
                send_drops: send,
                created_at_time: now,
                burn_attempts: 0,
                // Enter at Burned (there is no ckXRP burn) so the engine signs it.
                state: WithdrawalState::Burned { block: 0 },
            });
            state::append_event(Event::WithdrawalRequested {
                id,
                amount: rec.drops,
            });
            Ok(format!("refund-to-source enqueued as withdrawal {id}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clients::fakes::FakeLedger;
    use crate::state::QuarantineRecord;

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        fn raw() -> RawWaker {
            fn no_op(_: *const ()) {}
            fn clone(_: *const ()) -> RawWaker {
                raw()
            }
            RawWaker::new(
                std::ptr::null(),
                &RawWakerVTable::new(clone, no_op, no_op, no_op),
            )
        }
        let waker = unsafe { Waker::from_raw(raw()) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(fut);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    fn quarantine(hash: &str, drops: u128, source: Option<&str>) {
        state::insert_quarantine(
            &TxHash::normalized(hash),
            QuarantineRecord {
                drops,
                destination_tag: None,
                source: source.map(String::from),
                reason: "test".to_string(),
                resolved: false,
            },
        );
    }

    const HASH: &str = "AA11";
    const SOURCE: &str = "rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo";

    #[test]
    fn attribute_mints_capped_and_consumes_once() {
        state::reset_for_test();
        quarantine(HASH, 2_000_000, Some(SOURCE));
        let ledger = FakeLedger::default();
        let cfg = Config::default();
        let owner = Principal::from_slice(&[4; 12]);
        let out = block_on(recover_quarantine(
            &ledger,
            &cfg,
            Principal::from_slice(&[1; 12]),
            HASH.to_string(),
            RecoveryAction::AttributeAndMint {
                owner,
                subaccount: None,
            },
            1_000,
        ))
        .unwrap();
        assert!(out.contains("attributed 2000000"));
        assert_eq!(
            ledger.supply(),
            2_000_000,
            "minted exactly the verified drops"
        );
        // Consumed once: a second recovery is rejected.
        assert!(block_on(recover_quarantine(
            &ledger,
            &cfg,
            Principal::from_slice(&[1; 12]),
            HASH.to_string(),
            RecoveryAction::RefundToSource,
            2_000,
        ))
        .is_err());
        assert_eq!(ledger.supply(), 2_000_000, "no second mint");
    }

    #[test]
    fn refund_to_source_enqueues_a_quarantine_refund_withdrawal() {
        state::reset_for_test();
        quarantine(HASH, 2_000_000, Some(SOURCE));
        let ledger = FakeLedger::default();
        let cfg = Config::default();
        let out = block_on(recover_quarantine(
            &ledger,
            &cfg,
            Principal::from_slice(&[1; 12]),
            HASH.to_string(),
            RecoveryAction::RefundToSource,
            1_000,
        ))
        .unwrap();
        assert!(out.contains("enqueued"));
        // A QuarantineRefund withdrawal in Burned state exists, sending drops - fee.
        let rec = state::first_burned_withdrawal().expect("refund withdrawal queued");
        assert_eq!(rec.send_drops, 2_000_000 - cfg.fee_drops);
        assert!(matches!(rec.kind, WithdrawalKind::QuarantineRefund { .. }));
        assert_eq!(rec.destination, SOURCE);
        // No mint happened (refund sends XRP, doesn't mint ckXRP).
        assert_eq!(ledger.supply(), 0);
    }

    #[test]
    fn refund_rejects_missing_source_and_dust() {
        state::reset_for_test();
        quarantine(HASH, 2_000_000, None); // no source recorded
        let ledger = FakeLedger::default();
        let cfg = Config::default();
        assert!(block_on(recover_quarantine(
            &ledger,
            &cfg,
            Principal::from_slice(&[1; 12]),
            HASH.to_string(),
            RecoveryAction::RefundToSource,
            1,
        ))
        .is_err());
        // Dust below the fee can't be refunded.
        state::reset_for_test();
        quarantine("BB22", 50, Some(SOURCE));
        assert!(block_on(recover_quarantine(
            &ledger,
            &cfg,
            Principal::from_slice(&[1; 12]),
            "BB22".to_string(),
            RecoveryAction::RefundToSource,
            1,
        ))
        .is_err());
    }

    #[test]
    fn attribute_claims_before_mint_and_reopens_on_failure() {
        // Review fix (critical): the consumable-once claim is taken BEFORE the mint
        // await. On mint failure the record is re-opened so governance can retry —
        // and no ckXRP was minted.
        state::reset_for_test();
        quarantine(HASH, 2_000_000, Some(SOURCE));
        let ledger = FakeLedger::default();
        ledger.fail_next_mint();
        let cfg = Config::default();
        let minter = Principal::from_slice(&[1; 12]);
        let owner = Principal::from_slice(&[4; 12]);
        let action = RecoveryAction::AttributeAndMint {
            owner,
            subaccount: None,
        };
        // First attempt: mint fails -> Err, nothing minted, record re-opened.
        assert!(block_on(recover_quarantine(
            &ledger,
            &cfg,
            minter,
            HASH.to_string(),
            action.clone(),
            1,
        ))
        .is_err());
        assert_eq!(ledger.supply(), 0);
        assert!(
            !state::get_quarantine(&TxHash::normalized(HASH))
                .unwrap()
                .resolved,
            "re-opened for retry"
        );
        // Retry: now succeeds exactly once.
        assert!(block_on(recover_quarantine(
            &ledger,
            &cfg,
            minter,
            HASH.to_string(),
            action,
            2
        ))
        .is_ok());
        assert_eq!(ledger.supply(), 2_000_000);
    }

    #[test]
    fn unknown_hash_is_rejected() {
        state::reset_for_test();
        let ledger = FakeLedger::default();
        let cfg = Config::default();
        assert!(block_on(recover_quarantine(
            &ledger,
            &cfg,
            Principal::from_slice(&[1; 12]),
            "DEADBEEF".to_string(),
            RecoveryAction::RefundToSource,
            1,
        ))
        .is_err());
    }
}
