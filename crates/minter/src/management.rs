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

/// RAII guard releasing the reconcile single-flight slot on every exit path.
struct ReconcileGuard;
impl Drop for ReconcileGuard {
    fn drop(&mut self) {
        state::end_reconcile();
    }
}

/// Run one reconcile cycle and act on the verdict. Returns the verdict.
pub async fn reconcile_once(
    rippled: &impl RippledClient,
    ledger: &impl LedgerClient,
    cfg: &Config,
    custody_address: &str,
) -> Result<ReconcileVerdict, String> {
    // Single-flight: a stalled cycle must not overlap a new one (which would
    // double-count breaches / double-halt). force_reconcile shares this guard.
    if !state::try_begin_reconcile() {
        return Err("reconcile already running".to_string());
    }
    let _guard = ReconcileGuard;

    let acct = rippled.account_info(custody_address).await?;
    // Monotonic-ledger guard: skip a cycle whose validated ledger regressed below a
    // prior one (a single-cluster lagging read), rather than reconcile stale data.
    if !state::advance_reconcile_ledger(acct.ledger_index) {
        return Err("reconcile skipped: validated ledger index regressed".to_string());
    }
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
        ReconcileVerdict::Ok => {
            // A genuinely clean cycle clears the under-backing streak.
            state::clear_breaches();
        }
        ReconcileVerdict::UnexplainedSurplus { .. } => {
            // Phase-1 surplus is informational, but do NOT clear the breach streak:
            // custody flapping under-backed↔surplus must still trip the persistent
            // halt (a surplus can mask a recurring shortfall — spec §7).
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

    #[test]
    fn reconcile_skips_when_validated_ledger_regresses() {
        // Review fix #9: a single-cluster lagging read must not reconcile stale data.
        state::reset_for_test();
        let cfg = Config::default();
        let rippled = FakeRippled::new();
        let ledger = FakeLedger::default();
        ledger.set_supply(0);
        rippled.set_account(acct(cfg.operator_capital_drops)); // ledger 9_000_000
        assert!(block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).is_ok());
        // Ledger index regressed -> skip (Err), do not act on stale data.
        rippled.set_account(XrpAccountInfo {
            exists: true,
            sequence: 1,
            balance_drops: cfg.operator_capital_drops,
            ledger_index: 8_000_000,
        });
        assert!(block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).is_err());
    }

    #[test]
    fn surplus_does_not_clear_the_underbacking_streak() {
        // Review fix #8: an UnexplainedSurplus cycle must NOT reset the breach
        // streak, so custody flapping under-backed<->surplus still halts.
        state::reset_for_test();
        let cfg = Config::default();
        let rippled = FakeRippled::new();
        let ledger = FakeLedger::default();
        ledger.set_supply(0); // derived (post-reset) is 0 too, so the supply leg agrees
                              // 1) Under-backed: custody 0 < operator reserve.
        rippled.set_account(acct(0));
        assert!(matches!(
            block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap(),
            ReconcileVerdict::UnderBacked { .. }
        ));
        assert_eq!(state::runtime().consecutive_breaches, 1);
        // 2) A surplus cycle: must leave the streak intact.
        rippled.set_account(acct(cfg.operator_capital_drops + 10_000_000));
        assert!(matches!(
            block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap(),
            ReconcileVerdict::UnexplainedSurplus { .. }
        ));
        assert_eq!(
            state::runtime().consecutive_breaches,
            1,
            "surplus must not reset the streak"
        );
        // 3) Under-backed again -> 2 consecutive -> auto-halt.
        rippled.set_account(acct(0));
        assert!(matches!(
            block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap(),
            ReconcileVerdict::UnderBacked { .. }
        ));
        assert!(
            state::is_halted(),
            "persistent breach across a surplus halts"
        );
        state::set_halted(false, None);
    }
}
