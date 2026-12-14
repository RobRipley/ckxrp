//! Background reconciliation (and, in P3+, the withdrawal confirm/retry timers).
//!
//! The reconcile cycle takes a consistent snapshot — custody balance (rippled) vs
//! ledger `total_supply` vs the event-derived running tally — classifies it with
//! the pure [`crate::state::invariant::reconcile`], and acts: auto-halt on a
//! PERSISTENT under-backing or supply mismatch (a single transient interleaving is
//! absorbed by the breach counter), while an unexplained surplus is informational
//! in Phase 1 (notify-then-verify leaves un-notified deposits in custody, which is
//! legitimate surplus).

use std::cell::RefCell;

use candid::{CandidType, Deserialize};

use crate::clients::{LedgerClient, ReserveReadError, RippledClient};
use crate::state::events::Event;
use crate::state::invariant::{reconcile, ReconcileSnapshot, ReconcileVerdict};
use crate::state::{self, Config};

/// Halt after this many CONSECUTIVE breached reconcile cycles.
pub const BREACH_HALT_THRESHOLD: u32 = 2;

#[derive(CandidType, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReserveEvidenceStatus {
    #[default]
    NoObservation,
    Unavailable,
    Disputed,
    Stale,
    Observed,
}

#[derive(CandidType, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReserveSourceMode {
    SingleSource,
    PairedSources,
}

#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ReserveObservation {
    /// Local IC time when the custody read returned, in Unix nanoseconds.
    pub observed_at_nanos: u64,
    /// First completed observation of this ledger since the last advancement.
    pub ledger_first_observed_at_nanos: u64,
    pub inputs: ReconcileSnapshot,
    pub tolerance_drops: u128,
    pub verdict: ReconcileVerdict,
}

#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ReserveSnapshot {
    pub evidence_status: ReserveEvidenceStatus,
    pub source_mode: ReserveSourceMode,
    pub last_attempt_at_nanos: Option<u64>,
    /// Historical when the latest attempt failed or the evidence is stale.
    pub last_completed: Option<ReserveObservation>,
    /// Current minter halt flag, separate from the recorded verdict.
    pub halted: bool,
}

#[derive(Default)]
struct ReserveHistory {
    evidence_status: ReserveEvidenceStatus,
    last_attempt_at_nanos: Option<u64>,
    last_completed: Option<ReserveObservation>,
}

thread_local! {
    // Public readback only. Upgrades discard observations without touching the
    // stable reconciliation checkpoint, halt flag or accounting state.
    static RESERVE_HISTORY: RefCell<ReserveHistory> = RefCell::default();
}

fn record_attempt(status: ReserveEvidenceStatus, now: u64) {
    RESERVE_HISTORY.with_borrow_mut(|history| {
        history.evidence_status = status;
        history.last_attempt_at_nanos = Some(now);
    });
}

fn record_observation(
    inputs: ReconcileSnapshot,
    tolerance_drops: u128,
    verdict: ReconcileVerdict,
    observed_at_nanos: u64,
    completed_at_nanos: u64,
) {
    RESERVE_HISTORY.with_borrow_mut(|history| {
        let ledger_first_observed_at_nanos = history
            .last_completed
            .as_ref()
            .filter(|last| last.inputs.ledger_index == inputs.ledger_index)
            .map_or(observed_at_nanos, |last| {
                last.ledger_first_observed_at_nanos
            });
        history.last_completed = Some(ReserveObservation {
            inputs,
            tolerance_drops,
            verdict,
            observed_at_nanos,
            ledger_first_observed_at_nanos,
        });
        history.evidence_status = ReserveEvidenceStatus::Observed;
        history.last_attempt_at_nanos = Some(completed_at_nanos);
    });
}

pub(crate) fn reserve_snapshot(now: u64, reconcile_interval_secs: u64) -> ReserveSnapshot {
    // Mark the display stale after two scheduled intervals without a newer
    // ledger. Use the default interval when reconciliation is manual only.
    let interval = if reconcile_interval_secs == 0 {
        Config::default().reconcile_interval_secs
    } else {
        reconcile_interval_secs
    };
    let stale_after = interval.saturating_mul(2_000_000_000);
    let halted = state::is_halted();
    RESERVE_HISTORY.with_borrow(|history| {
        let stale = history.last_completed.as_ref().is_some_and(|last| {
            now.saturating_sub(last.ledger_first_observed_at_nanos) >= stale_after
        });
        let evidence_status = if history.evidence_status == ReserveEvidenceStatus::Observed && stale
        {
            ReserveEvidenceStatus::Stale
        } else {
            history.evidence_status
        };
        ReserveSnapshot {
            evidence_status,
            source_mode: if cfg!(feature = "independent-verification") {
                ReserveSourceMode::PairedSources
            } else {
                ReserveSourceMode::SingleSource
            },
            last_attempt_at_nanos: history.last_attempt_at_nanos,
            last_completed: history.last_completed.clone(),
            halted,
        }
    })
}

fn reconcile_time() -> u64 {
    #[cfg(target_arch = "wasm32")]
    return ic_cdk::api::time();
    // Host tests that check timestamps supply their own replica clock.
    #[cfg(not(target_arch = "wasm32"))]
    0
}

pub(crate) fn record_custody_unavailable() {
    // A key lookup can finish after another call started a reconcile cycle.
    if !state::runtime().reconcile_running {
        record_attempt(ReserveEvidenceStatus::Unavailable, reconcile_time());
    }
}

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
    reconcile_with_clock(rippled, ledger, cfg, custody_address, reconcile_time).await
}

async fn reconcile_with_clock(
    rippled: &impl RippledClient,
    ledger: &impl LedgerClient,
    cfg: &Config,
    custody_address: &str,
    now: impl Fn() -> u64,
) -> Result<ReconcileVerdict, String> {
    // Single-flight: a stalled cycle must not overlap a new one (which would
    // double-count breaches / double-halt). force_reconcile shares this guard.
    if !state::try_begin_reconcile() {
        return Err("reconcile already running".to_string());
    }
    let _guard = ReconcileGuard;

    // Unavailable or disputed evidence exits before the checkpoint or breach tally changes.
    let balance = match rippled.reconcile_balance(custody_address).await {
        Ok(balance) => balance,
        Err(error) => {
            let status = match error {
                ReserveReadError::Unavailable(_) => ReserveEvidenceStatus::Unavailable,
                ReserveReadError::Disputed(_) => ReserveEvidenceStatus::Disputed,
                ReserveReadError::Stale(_) => ReserveEvidenceStatus::Stale,
            };
            record_attempt(status, now());
            return Err(error.into());
        }
    };
    let observed_at_nanos = now();
    // A ledger index older than the last accepted one is stale evidence.
    if !state::advance_reconcile_ledger(balance.ledger_index) {
        record_attempt(ReserveEvidenceStatus::Stale, now());
        return Err("reconcile skipped: validated ledger index regressed".to_string());
    }
    let supply = match ledger.total_supply().await {
        Ok(supply) => supply,
        Err(error) => {
            record_attempt(ReserveEvidenceStatus::Unavailable, now());
            return Err(format!("supply read failed: {error:?}"));
        }
    };
    let t = state::tallies();
    let snapshot = ReconcileSnapshot {
        custody_balance: balance.drops,
        operator_capital: cfg.operator_capital_drops,
        ledger_supply: supply,
        derived_supply: t.derived_supply(),
        // The mint window is transient; pending is negligible at a quiescent
        // snapshot. owed-unsent is tracked precisely as withdrawals burn/deliver.
        pending_mints: 0,
        quarantined: t.quarantined,
        owed_unsent_withdrawals: state::owed_drops(),
        ledger_index: balance.ledger_index,
    };
    let verdict = reconcile(&snapshot, cfg.reconcile_tolerance_drops);
    apply_verdict(&verdict);
    record_observation(
        snapshot,
        cfg.reconcile_tolerance_drops,
        verdict.clone(),
        observed_at_nanos,
        now(),
    );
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

pub(crate) mod cycle_alarm {
    use std::cell::{Cell, RefCell};

    use ic_cdk::api::management_canister::main::{canister_status, CanisterIdRecord};

    use crate::deposit::MAX_CONCURRENT_VERIFICATIONS;
    use crate::xrpl::rpc::{READ_RETRIES, TX_CYCLES};

    const DAY_SECS: u128 = 24 * 60 * 60;
    const UNKNOWN_LOG_INTERVAL_NANOS: u64 = 60 * 60 * 1_000_000_000;
    // A local warning margin, not a budget. Use the larger of one hour of idle
    // burn and the attached cycles for a full concurrent deposit batch even
    // if every configured source takes all its allowed read attempts.
    const DEPOSIT_SOURCES: u128 = if cfg!(feature = "independent-verification") {
        2
    } else {
        1
    };
    const DEPOSIT_BATCH_CYCLES: u128 =
        MAX_CONCURRENT_VERIFICATIONS as u128 * DEPOSIT_SOURCES * READ_RETRIES as u128 * TX_CYCLES;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Boundaries {
        freeze_floor: u128,
        warn_at: u128,
        recover_at: u128,
    }

    impl Boundaries {
        fn estimate(seconds: u64, idle_per_day: u128, reserved: u128) -> Option<Self> {
            // Estimate idle costs for the threshold duration, rounding up.
            // Reserved cycles can cover this floor but cannot fund new calls.
            let freeze_floor = idle_per_day
                .checked_mul(u128::from(seconds))?
                .div_ceil(DAY_SECS)
                .saturating_sub(reserved);
            let margin = idle_per_day.div_ceil(24).max(DEPOSIT_BATCH_CYCLES);
            let warn_at = freeze_floor.checked_add(margin)?;
            let recover_at = warn_at.checked_add(margin.div_ceil(4))?;
            Some(Self {
                freeze_floor,
                warn_at,
                recover_at,
            })
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Notice {
        ThresholdUnknown,
        Low(Boundaries),
        Recovered(Boundaries),
    }

    #[derive(Default)]
    struct Alarm {
        low: bool,
        unknown_logged: bool,
        last_unknown_log_at: Option<u64>,
    }

    impl Alarm {
        fn observe(
            &mut self,
            balance: u128,
            bounds: Option<Boundaries>,
            now: u64,
        ) -> Option<Notice> {
            let Some(bounds) = bounds else {
                // A missing sample cannot clear a known low-balance warning.
                if !self.unknown_logged
                    && self
                        .last_unknown_log_at
                        .is_none_or(|last| now.saturating_sub(last) >= UNKNOWN_LOG_INTERVAL_NANOS)
                {
                    self.unknown_logged = true;
                    self.last_unknown_log_at = Some(now);
                    return Some(Notice::ThresholdUnknown);
                }
                return None;
            };
            self.unknown_logged = false;
            if !self.low && balance <= bounds.warn_at {
                self.low = true;
                Some(Notice::Low(bounds))
            } else if self.low && balance >= bounds.recover_at {
                self.low = false;
                Some(Notice::Recovered(bounds))
            } else {
                None
            }
        }
    }

    thread_local! {
        static CHECK_RUNNING: Cell<bool> = const { Cell::new(false) };
        static ALARM: RefCell<Alarm> = RefCell::default();
    }

    struct CheckGuard;
    impl Drop for CheckGuard {
        fn drop(&mut self) {
            CHECK_RUNNING.set(false);
        }
    }

    pub(crate) async fn check() {
        if CHECK_RUNNING.replace(true) {
            return;
        }
        let _guard = CheckGuard;
        let bounds = canister_status(CanisterIdRecord {
            canister_id: ic_cdk::id(),
        })
        .await
        .ok()
        .and_then(|(status,)| {
            Boundaries::estimate(
                status.settings.freezing_threshold.0.try_into().ok()?,
                status.idle_cycles_burned_per_day.0.try_into().ok()?,
                status.reserved_cycles.0.try_into().ok()?,
            )
        });
        let balance = ic_cdk::api::canister_balance128();
        let now = ic_cdk::api::time();
        let notice = ALARM.with_borrow_mut(|alarm| alarm.observe(balance, bounds, now));
        match notice {
            Some(Notice::Low(bounds)) => ic_cdk::println!(
                "Low cycles: balance={balance}, estimated main-balance freeze floor={}, warning level={}. Check canister status and arrange replenishment before freezing.",
                bounds.freeze_floor, bounds.warn_at
            ),
            Some(Notice::Recovered(bounds)) => ic_cdk::println!(
                "Cycle balance recovered: balance={balance}, recovery level={}.",
                bounds.recover_at
            ),
            Some(Notice::ThresholdUnknown) => ic_cdk::println!(
                "Cycle warning threshold unavailable: balance={balance}. Check canister status for idle burn, reserved cycles, and the freezing threshold."
            ),
            None => {}
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn cycle_alarm_estimates_main_balance_floor_and_margin() {
            let bounds = Boundaries::estimate(1, DAY_SECS + 1, 1).unwrap();
            assert_eq!(
                bounds.freeze_floor, 1,
                "ceil fractional idle cycle before reservation"
            );
            assert_eq!(bounds.warn_at, 1 + DEPOSIT_BATCH_CYCLES);
            assert_eq!(
                bounds.recover_at,
                bounds.warn_at + DEPOSIT_BATCH_CYCLES.div_ceil(4)
            );
            assert_eq!(
                Boundaries::estimate(1, DAY_SECS + 1, 3)
                    .unwrap()
                    .freeze_floor,
                0
            );
            assert_eq!(
                Boundaries::estimate(0, 0, 0).unwrap().warn_at,
                DEPOSIT_BATCH_CYCLES
            );

            let idle_hour = DEPOSIT_BATCH_CYCLES + 1;
            let idle_per_day = idle_hour * 24;
            let bounds = Boundaries::estimate(DAY_SECS as u64, idle_per_day, 0).unwrap();
            assert_eq!(bounds.warn_at, idle_per_day + idle_hour);
            assert_eq!(Boundaries::estimate(2, u128::MAX, 0), None);
            assert_eq!(
                Boundaries::estimate(0, u128::MAX, 0).unwrap().freeze_floor,
                0
            );
        }

        #[test]
        fn cycle_alarm_is_quiet_until_a_threshold_crossing_and_rearms_on_recovery() {
            let bounds = Boundaries::estimate(60, DAY_SECS, 0).unwrap();
            let mut alarm = Alarm::default();
            assert_eq!(alarm.observe(bounds.warn_at + 1, Some(bounds), 1), None);
            assert_eq!(
                alarm.observe(bounds.warn_at, Some(bounds), 2),
                Some(Notice::Low(bounds))
            );
            assert_eq!(alarm.observe(bounds.freeze_floor, Some(bounds), 3), None);
            assert_eq!(alarm.observe(bounds.recover_at - 1, Some(bounds), 4), None);
            assert_eq!(
                alarm.observe(bounds.recover_at, Some(bounds), 5),
                Some(Notice::Recovered(bounds))
            );
            assert_eq!(alarm.observe(bounds.recover_at, Some(bounds), 6), None);
            assert_eq!(
                alarm.observe(bounds.warn_at, Some(bounds), 7),
                Some(Notice::Low(bounds))
            );
        }

        #[test]
        fn cycle_alarm_unknown_threshold_never_proves_recovery_and_limits_logs() {
            let bounds = Boundaries::estimate(60, DAY_SECS, 0).unwrap();
            let mut alarm = Alarm::default();
            assert_eq!(alarm.observe(0, None, 1), Some(Notice::ThresholdUnknown));
            assert_eq!(alarm.observe(0, None, UNKNOWN_LOG_INTERVAL_NANOS + 1), None);
            assert_eq!(
                alarm.observe(bounds.warn_at, Some(bounds), UNKNOWN_LOG_INTERVAL_NANOS + 2),
                Some(Notice::Low(bounds))
            );
            let next_unknown = UNKNOWN_LOG_INTERVAL_NANOS + 3;
            assert_eq!(
                alarm.observe(u128::MAX, None, next_unknown),
                Some(Notice::ThresholdUnknown)
            );
            assert_eq!(
                alarm.observe(bounds.warn_at, Some(bounds), next_unknown + 1),
                None
            );
            assert_eq!(alarm.observe(u128::MAX, None, next_unknown + 2), None);
            assert_eq!(
                alarm.observe(bounds.recover_at, Some(bounds), next_unknown + 3),
                Some(Notice::Recovered(bounds))
            );
        }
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
    fn pending_mint_reconciliation_distinguishes_surplus_from_a_ledger_ahead_of_events() {
        use crate::clients::LedgerError;
        use crate::deposit::{process_notify, ProcessOutcome};
        use crate::types::{Drops, StorableAccount};
        use crate::xrpl::rpc::{DeliveredAmount, ValidatedTx, XrpTxOutcome};
        use std::cell::Cell;
        use std::future::{poll_fn, Future};
        use std::task::{Context, Poll, Waker};

        // Hold a real deposit driver's mint before ledger application and again
        // before returning its reply. Reconcile at each observable boundary.
        #[derive(Default)]
        struct PausedMint {
            ledger: FakeLedger,
            apply: Cell<bool>,
            reply: Cell<bool>,
        }

        impl LedgerClient for PausedMint {
            async fn mint(
                &self,
                account: StorableAccount,
                drops: Drops,
                memo: Vec<u8>,
                created_at_time: u64,
            ) -> Result<u64, LedgerError> {
                poll_fn(|_| {
                    if self.apply.get() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                let block = self
                    .ledger
                    .mint(account, drops, memo, created_at_time)
                    .await?;
                poll_fn(|_| {
                    if self.reply.get() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                Ok(block)
            }

            async fn burn_from(
                &self,
                _: StorableAccount,
                _: Drops,
                _: Vec<u8>,
                _: u64,
            ) -> Result<u64, LedgerError> {
                unreachable!("this fixture only mints")
            }

            async fn total_supply(&self) -> Result<Drops, LedgerError> {
                self.ledger.total_supply().await
            }
        }

        const EXISTING: Drops = 5_000_000;
        const DELIVERED: Drops = 2_000_000;
        state::reset_for_test();
        let cfg = Config::default();
        let ledger = PausedMint::default();
        ledger.ledger.set_supply(EXISTING);
        state::append_event(Event::DepositMinted {
            tx_hash: "A".repeat(64),
            drops: EXISTING,
            tag: 1,
            block: 0,
        });
        let account = StorableAccount::new(candid::Principal::from_slice(&[33; 12]), None);
        let tag =
            state::with_registry_mut(|r| r.assign_tag(account, cfg.max_tags_per_owner)).unwrap();
        let custody = cfg.operator_capital_drops + EXISTING + DELIVERED;
        let rippled = FakeRippled::with_deposit_tx(XrpTxOutcome::Validated(ValidatedTx {
            ledger_index: 9_000_000,
            succeeded: true,
            engine_result: "tesSUCCESS".into(),
            transaction_type: "Payment".into(),
            source: None,
            destination: Some(CUSTODY.into()),
            destination_tag: Some(tag),
            delivered: DeliveredAmount::Drops(DELIVERED),
        }));
        rippled.set_account(acct(custody));

        let hash = "B".repeat(64);
        let mut mint = std::pin::pin!(process_notify(&rippled, &ledger, &hash, 1, CUSTODY, &cfg));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(mint.as_mut().poll(&mut cx).is_pending());

        let observe = || {
            let verdict = block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY)).unwrap();
            let view = reserve_snapshot(1, cfg.reconcile_interval_secs);
            assert_eq!(view.evidence_status, ReserveEvidenceStatus::Observed);
            let reading = view.last_completed.unwrap();
            assert_eq!(reading.verdict, verdict);
            assert_eq!(reading.inputs.pending_mints, 0);
            // The cap reservation reads the same before ledger application,
            // while awaiting the reply, and after successful settlement.
            assert_eq!(state::runtime().minted_in_window, DELIVERED);
            (reading, view.halted)
        };
        let (before, halted) = observe();
        assert_eq!(before.inputs.custody_balance, custody);
        assert_eq!(before.inputs.ledger_supply, EXISTING);
        assert_eq!(before.inputs.derived_supply, EXISTING);
        assert_eq!(
            before.verdict,
            ReconcileVerdict::UnexplainedSurplus { surplus: DELIVERED }
        );
        assert!(!halted);
        assert_eq!(state::runtime().consecutive_breaches, 0);

        // Actual verified but unminted XRP would explain the surplus. It has
        // no effect on the floor for outstanding liabilities.
        let explained = ReconcileSnapshot {
            pending_mints: DELIVERED,
            ..before.inputs
        };
        assert_eq!(
            reconcile(&explained, before.tolerance_drops),
            ReconcileVerdict::Ok
        );
        let deficit = ReconcileSnapshot {
            custody_balance: cfg.operator_capital_drops + EXISTING - 1,
            ..explained
        };
        for pending_mints in [0, DELIVERED] {
            assert_eq!(
                reconcile(
                    &ReconcileSnapshot {
                        pending_mints,
                        ..deficit
                    },
                    before.tolerance_drops
                ),
                ReconcileVerdict::UnderBacked { shortfall: 1 }
            );
        }

        ledger.apply.set(true);
        assert!(mint.as_mut().poll(&mut cx).is_pending());
        let (ledger_ahead, halted) = observe();
        assert_eq!(ledger_ahead.inputs.custody_balance, custody);
        assert_eq!(ledger_ahead.inputs.ledger_supply, EXISTING + DELIVERED);
        assert_eq!(ledger_ahead.inputs.derived_supply, EXISTING);
        assert_eq!(
            ledger_ahead.verdict,
            ReconcileVerdict::SupplyMismatch {
                ledger: EXISTING + DELIVERED,
                derived: EXISTING
            }
        );
        assert!(!halted);
        assert_eq!(state::runtime().consecutive_breaches, 1);
        // The mint is already in actual supply here. Even inserting its amount
        // into pending_mints would leave the supply mismatch verdict unchanged.
        assert_eq!(
            reconcile(
                &ReconcileSnapshot {
                    pending_mints: DELIVERED,
                    ..ledger_ahead.inputs
                },
                ledger_ahead.tolerance_drops
            ),
            ledger_ahead.verdict
        );
        assert!(
            observe().1,
            "two observations before the reply trigger the halt"
        );

        ledger.reply.set(true);
        assert!(matches!(
            mint.as_mut().poll(&mut cx),
            Poll::Ready(Ok(ProcessOutcome::Minted {
                drops: DELIVERED,
                ..
            }))
        ));
        let (settled, halted) = observe();
        assert_eq!(settled.inputs.custody_balance, custody);
        assert_eq!(settled.inputs.ledger_supply, EXISTING + DELIVERED);
        assert_eq!(settled.inputs.derived_supply, EXISTING + DELIVERED);
        assert_eq!(settled.verdict, ReconcileVerdict::Ok);
        assert!(halted, "a clean read does not resume the minter");
        assert_eq!(state::runtime().consecutive_breaches, 0);
        assert_eq!(ledger.ledger.mint_count(), 1);
    }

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
    fn missing_or_disputed_reserve_evidence_preserves_the_breach_streak() {
        state::reset_for_test();
        let cfg = Config::default();
        let rippled = FakeRippled::new();
        let ledger = FakeLedger::default();
        let reconcile = || block_on(reconcile_once(&rippled, &ledger, &cfg, CUSTODY));

        rippled.set_account(acct(0));
        assert!(matches!(
            reconcile(),
            Ok(ReconcileVerdict::UnderBacked { .. })
        ));
        let after_breach = state::runtime();
        assert_eq!(after_breach.consecutive_breaches, 1);

        for error in [
            ReserveReadError::Unavailable(
                "reserve evidence unavailable (secondary): timed out".into(),
            ),
            ReserveReadError::Disputed(
                "reserve evidence disputed (secondary): balance differs from the primary balance"
                    .into(),
            ),
        ] {
            *rippled.reconcile_error.borrow_mut() = Some(error.clone());
            assert_eq!(reconcile(), Err(error.into()));
            assert_eq!(state::runtime(), after_breach);
        }

        *rippled.reconcile_error.borrow_mut() = None;
        rippled.set_account(acct(0));
        assert!(matches!(
            reconcile(),
            Ok(ReconcileVerdict::UnderBacked { .. })
        ));
        assert!(state::is_halted());

        rippled.set_account(acct(cfg.operator_capital_drops));
        assert_eq!(reconcile(), Ok(ReconcileVerdict::Ok));
        assert_eq!(state::runtime().consecutive_breaches, 0);
        assert!(state::is_halted());
    }

    #[test]
    fn reserve_snapshot_exposes_exact_aggregate_inputs_and_keeps_failed_reads_separate() {
        state::reset_for_test();
        RESERVE_HISTORY.with_borrow_mut(|history| *history = ReserveHistory::default());
        let cfg = Config {
            operator_capital_drops: 1_000,
            reconcile_tolerance_drops: 15,
            ..Config::default()
        };
        let rippled = FakeRippled::new();
        let ledger = FakeLedger::default();
        let now = std::cell::Cell::new(0);
        let reconcile = || {
            block_on(reconcile_with_clock(
                &rippled,
                &ledger,
                &cfg,
                CUSTODY,
                || {
                    now.set(now.get() + 1);
                    now.get()
                },
            ))
        };
        let view = || reserve_snapshot(now.get(), cfg.reconcile_interval_secs);
        assert_eq!(view().evidence_status, ReserveEvidenceStatus::NoObservation);
        assert_eq!(view().last_attempt_at_nanos, None);
        assert_eq!(view().last_completed, None);
        assert_eq!(
            view().source_mode,
            if cfg!(feature = "independent-verification") {
                ReserveSourceMode::PairedSources
            } else {
                ReserveSourceMode::SingleSource
            }
        );

        assert!(reconcile().is_err());
        assert_eq!(view().evidence_status, ReserveEvidenceStatus::Unavailable);
        assert_eq!(view().last_attempt_at_nanos, Some(1));
        assert_eq!(view().last_completed, None);

        state::append_event(Event::DepositMinted {
            tx_hash: "private-mint-hash".into(),
            tag: 1,
            drops: 800,
            block: 1,
        });
        state::append_event(Event::Quarantined {
            tx_hash: "private-quarantine-hash".into(),
            drops: 100,
            reason: "private-reason".into(),
        });
        state::add_owed(50);
        ledger.set_supply(700);
        rippled.set_account(acct(1_850));
        assert_eq!(reconcile(), Ok(ReconcileVerdict::Ok));
        let completed = ReserveObservation {
            observed_at_nanos: 2,
            ledger_first_observed_at_nanos: 2,
            inputs: ReconcileSnapshot {
                custody_balance: 1_850,
                operator_capital: 1_000,
                ledger_supply: 700,
                derived_supply: 800,
                pending_mints: 0,
                quarantined: 100,
                owed_unsent_withdrawals: 50,
                ledger_index: 9_000_000,
            },
            tolerance_drops: 15,
            verdict: ReconcileVerdict::Ok,
        };
        assert_eq!(view().evidence_status, ReserveEvidenceStatus::Observed);
        assert_eq!(view().last_attempt_at_nanos, Some(3));
        assert_eq!(view().last_completed, Some(completed.clone()));

        state::set_halted(true, Some("private-halt-reason".into()));
        assert!(view().halted);
        assert_eq!(view().last_completed, Some(completed.clone()));
        let unchanged = state::runtime();

        for (error, expected) in [
            (
                ReserveReadError::Disputed("private-dispute".into()),
                ReserveEvidenceStatus::Disputed,
            ),
            (
                ReserveReadError::Unavailable("private-outage".into()),
                ReserveEvidenceStatus::Unavailable,
            ),
            (
                ReserveReadError::Stale("private-stale".into()),
                ReserveEvidenceStatus::Stale,
            ),
        ] {
            *rippled.reconcile_error.borrow_mut() = Some(error.clone());
            assert_eq!(reconcile(), Err(error.into()));
            assert_eq!(view().evidence_status, expected);
            assert_eq!(view().last_attempt_at_nanos, Some(now.get()));
            assert_eq!(view().last_completed, Some(completed.clone()));
            assert_eq!(state::runtime(), unchanged);
            let projected = candid::encode_one(view()).unwrap();
            assert!(!projected.windows(8).any(|bytes| bytes == b"private-"));
        }
    }

    #[test]
    fn reserve_snapshot_reports_regression_and_ages_a_ledger_that_stops_advancing() {
        state::reset_for_test();
        RESERVE_HISTORY.with_borrow_mut(|history| *history = ReserveHistory::default());
        let cfg = Config::default();
        let rippled = FakeRippled::new();
        let ledger = FakeLedger::default();
        let reconcile = |at| {
            block_on(reconcile_with_clock(
                &rippled,
                &ledger,
                &cfg,
                CUSTODY,
                || at,
            ))
        };
        let first_seen = 10;
        let threshold = first_seen + cfg.reconcile_interval_secs * 2_000_000_000;
        let valid = acct(cfg.operator_capital_drops);
        rippled.set_account(valid.clone());
        assert_eq!(reconcile(first_seen), Ok(ReconcileVerdict::Ok));
        assert_eq!(
            reserve_snapshot(threshold - 1, cfg.reconcile_interval_secs).evidence_status,
            ReserveEvidenceStatus::Observed
        );
        assert_eq!(
            reserve_snapshot(threshold, cfg.reconcile_interval_secs).evidence_status,
            ReserveEvidenceStatus::Stale
        );

        assert_eq!(reconcile(threshold), Ok(ReconcileVerdict::Ok));
        let same_ledger = reserve_snapshot(threshold, cfg.reconcile_interval_secs);
        assert_eq!(same_ledger.evidence_status, ReserveEvidenceStatus::Stale);
        assert_eq!(
            same_ledger.last_completed.unwrap().observed_at_nanos,
            threshold
        );

        rippled.set_account(XrpAccountInfo {
            ledger_index: valid.ledger_index - 1,
            ..valid.clone()
        });
        assert!(reconcile(threshold + 1).is_err());
        assert_eq!(
            reserve_snapshot(threshold + 1, cfg.reconcile_interval_secs).evidence_status,
            ReserveEvidenceStatus::Stale
        );

        rippled.set_account(XrpAccountInfo {
            ledger_index: valid.ledger_index + 1,
            ..valid
        });
        assert_eq!(reconcile(threshold + 2), Ok(ReconcileVerdict::Ok));
        assert_eq!(
            reserve_snapshot(threshold + 2, cfg.reconcile_interval_secs).evidence_status,
            ReserveEvidenceStatus::Observed
        );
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
