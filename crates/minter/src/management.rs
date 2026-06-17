//! Background reconciliation (and, in P3+, the withdrawal confirm/retry timers).
//!
//! The reconcile cycle takes a consistent snapshot — custody balance (rippled) vs
//! ledger `total_supply` vs the event-derived running tally — classifies it with
//! the pure [`crate::state::invariant::reconcile`], and acts: auto-halt on a
//! PERSISTENT under-backing or supply mismatch (a single transient interleaving is
//! absorbed by the breach counter), while an unexplained surplus is informational
//! in Phase 1 (notify-then-verify leaves un-notified deposits in custody, which is
//! legitimate surplus).

use crate::clients::{LedgerClient, RippledClient};
use crate::state::events::Event;
use crate::state::invariant::{reconcile, ReconcileSnapshot, ReconcileVerdict};
use crate::state::{self, Config};

/// Halt after this many CONSECUTIVE breached reconcile cycles.
pub const BREACH_HALT_THRESHOLD: u32 = 2;

/// Run one reconcile cycle and act on the verdict. Returns the verdict.
pub async fn reconcile_once(
    rippled: &impl RippledClient,
    ledger: &impl LedgerClient,
    cfg: &Config,
    custody_address: &str,
) -> Result<ReconcileVerdict, String> {
    let acct = rippled.account_info(custody_address).await?;
    let supply = ledger
        .total_supply()
        .await
        .map_err(|e| format!("supply read failed: {e:?}"))?;
    let t = state::tallies();
    let snapshot = ReconcileSnapshot {
        custody_balance: acct.balance_drops,
        operator_capital: cfg.operator_capital_drops,
        ledger_supply: supply,
        derived_supply: t.derived_supply(),
        // The mint window is transient; pending is negligible at a quiescent
        // snapshot. owed-unsent is tracked precisely as withdrawals burn/deliver.
        pending_mints: 0,
        quarantined: t.quarantined,
        owed_unsent_withdrawals: state::owed_drops(),
        ledger_index: acct.ledger_index,
    };
    let verdict = reconcile(&snapshot, cfg.reconcile_tolerance_drops);
    apply_verdict(&verdict);
    Ok(verdict)
}

/// Apply the reconcile policy: count breaches and auto-halt past the threshold.
fn apply_verdict(verdict: &ReconcileVerdict) {
    match verdict {
        ReconcileVerdict::Ok | ReconcileVerdict::UnexplainedSurplus { .. } => {
            // Safe (over-backed at worst). Phase-1 surplus is expected/informational.
            state::clear_breaches();
        }
        ReconcileVerdict::UnderBacked { shortfall } => {
            halt_if_persistent(format!("under-backed by {shortfall} drops"));
        }
        ReconcileVerdict::SupplyMismatch { ledger, derived } => {
            halt_if_persistent(format!("supply mismatch ledger={ledger} derived={derived}"));
        }
    }
}

fn halt_if_persistent(detail: String) {
    let n = state::record_breach();
    if n >= BREACH_HALT_THRESHOLD && !state::is_halted() {
        let reason = format!("auto-halt: {detail} ({n} consecutive cycles)");
        state::set_halted(true, Some(reason.clone()));
        state::append_event(Event::Halted { reason });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clients::fakes::{FakeLedger, FakeRippled};
    use crate::xrpl::rpc::XrpAccountInfo;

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

    fn acct(balance: u128) -> XrpAccountInfo {
        XrpAccountInfo {
            exists: true,
            sequence: 1,
            balance_drops: balance,
            ledger_index: 9_000_000,
        }
    }

    const CUSTODY: &str = "rCustody";

    #[test]
    fn balanced_reconcile_is_ok_and_not_halted() {
        // Reset shared halt/breach state for isolation.
        state::set_halted(false, None);
        let cfg = Config::default();
        // Match the (shared) tally so all legs agree and there is no surplus:
        // custody = operator + derived-supply + quarantined.
        let t = state::tallies();
        let custody = cfg.operator_capital_drops + t.derived_supply() + t.quarantined;
        let rippled = FakeRippled::new();
        rippled.set_account(acct(custody));
        let ledger = FakeLedger::default();
        ledger.set_supply(t.derived_supply());
        let v = block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap();
        assert_eq!(v, ReconcileVerdict::Ok);
        assert!(!state::is_halted());
    }

    #[test]
    fn underbacking_halts_only_after_threshold() {
        state::set_halted(false, None); // also clears breach streak
        let cfg = Config::default();
        let rippled = FakeRippled::new();
        rippled.set_account(acct(0)); // custody empty -> definitely under-backed
        let ledger = FakeLedger::default();
        ledger.set_supply(10_000_000); // 10 XRP supply, 0 backing
                                       // First breach: not yet halted.
        let v1 = block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap();
        assert!(matches!(v1, ReconcileVerdict::UnderBacked { .. }));
        assert!(!state::is_halted(), "one transient breach must not halt");
        // Second consecutive breach: auto-halt.
        let v2 = block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap();
        assert!(matches!(v2, ReconcileVerdict::UnderBacked { .. }));
        assert!(state::is_halted(), "persistent under-backing halts");
        // Cleanup so other tests aren't left halted.
        state::set_halted(false, None);
    }

    #[test]
    fn a_clean_cycle_clears_the_breach_streak() {
        state::set_halted(false, None);
        let cfg = Config::default();
        let t = state::tallies();
        let rippled = FakeRippled::new();
        let ledger = FakeLedger::default();
        ledger.set_supply(t.derived_supply());
        // One breach...
        rippled.set_account(acct(0));
        let _ = block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap();
        // ...then a clean cycle resets the streak, so the next breach starts over.
        rippled.set_account(acct(
            cfg.operator_capital_drops + t.derived_supply() + t.quarantined,
        ));
        let ok = block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap();
        assert_eq!(ok, ReconcileVerdict::Ok);
        assert_eq!(state::runtime().consecutive_breaches, 0);
        assert!(!state::is_halted());
    }
}
