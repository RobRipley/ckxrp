//! The supply invariant and reconciliation verdict (pure).
//!
//! Safety condition (must ALWAYS hold): custody is never under-backed —
//! ```text
//! custody_balance ≥ operator_capital + ckXRP_total_supply
//! ```
//! Full accounting identity used to detect an UNexplained surplus (which could
//! mask a real shortfall behind un-notified deposits / AccountDelete sweeps / fee
//! residue), so surplus is alarmed, never silently "normal":
//! ```text
//! custody == operator_capital + supply + pending_mints + quarantined + owed_unsent_withdrawals
//!            − destroyed_fees   (destroyed fees only LOWER custody, so they can
//!                                only trip the under-backing floor, never surplus)
//! ```
//! The reconcile is computed from a single consistent snapshot at a validated
//! ledger index; the driver (P2) requires under-backing to persist across cycles
//! before halting (absorbing in-flight interleavings) while alarming promptly.

use crate::types::Drops;

/// The safety floor: custody must cover operator capital + all ckXRP in existence.
pub fn is_backed(custody_balance: Drops, operator_capital: Drops, total_supply: Drops) -> bool {
    custody_balance >= operator_capital.saturating_add(total_supply)
}

/// A reconciliation snapshot, taken at one validated ledger index.
#[derive(candid::CandidType, candid::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconcileSnapshot {
    /// Custody XRP balance (drops) read from rippled at `ledger_index`.
    pub custody_balance: Drops,
    /// Operator-funded genesis reserve / fee buffer — NOT user backing.
    pub operator_capital: Drops,
    /// ckXRP `total_supply` read from the ICRC ledger.
    pub ledger_supply: Drops,
    /// Supply derived independently by folding the audit log.
    pub derived_supply: Drops,
    /// Deposits received but not yet minted (still in custody).
    pub pending_mints: Drops,
    /// Quarantined drops (in custody, never minted).
    pub quarantined: Drops,
    /// ckXRP burned but XRP not yet delivered (still in custody, counted once
    /// per withdrawal_id regardless of submit/retry attempts).
    pub owed_unsent_withdrawals: Drops,
    pub ledger_index: u32,
}

/// The outcome of a reconcile cycle.
#[derive(candid::CandidType, candid::Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum ReconcileVerdict {
    /// Everything balances within tolerance.
    Ok,
    /// custody < operator_capital + supply. Halt if it persists.
    UnderBacked { shortfall: Drops },
    /// Ledger and event-derived supply disagree beyond tolerance → torn op; alarm.
    SupplyMismatch { ledger: Drops, derived: Drops },
    /// Custody exceeds the full accounting identity beyond tolerance → alarm.
    UnexplainedSurplus { surplus: Drops },
}

/// Classify a snapshot. Priority: under-backing (most dangerous) → supply
/// mismatch → unexplained surplus → Ok. `tolerance` (drops) absorbs the small
/// timing skew of an op that committed on one ledger but whose paired
/// state/event is momentarily behind.
pub fn reconcile(s: &ReconcileSnapshot, tolerance: Drops) -> ReconcileVerdict {
    // Obligations custody MUST always cover: operator reserve + every ckXRP in
    // existence + quarantined (held) deposits + ckXRP burned-but-not-yet-sent.
    // `pending_mints` is XRP already in custody whose mint is imminent, so it makes
    // custody *higher* — it is part of the surplus allowance, not the floor.
    let obligations = s
        .operator_capital
        .saturating_add(s.ledger_supply)
        .saturating_add(s.quarantined)
        .saturating_add(s.owed_unsent_withdrawals);

    // 1. Never under-backed (most dangerous).
    if s.custody_balance < obligations {
        return ReconcileVerdict::UnderBacked {
            shortfall: obligations - s.custody_balance,
        };
    }
    // 2. Supply cross-check — ONE-SIDED. The minter only tracks its own
    //    mints/burns, so `derived = minted − burned`. The ledger ALSO burns fees on
    //    user-initiated transfers/approves the minter never sees, so the benign
    //    case is `derived ≥ ledger` (fees burned below the minter's view) — never
    //    alarm on that. Only `ledger > derived` is dangerous: the ledger holds MORE
    //    ckXRP than the minter ever minted-minus-burned (unexplained over-issuance
    //    / a torn burn) → alarm.
    if s.ledger_supply > s.derived_supply.saturating_add(tolerance) {
        return ReconcileVerdict::SupplyMismatch {
            ledger: s.ledger_supply,
            derived: s.derived_supply,
        };
    }
    // 3. Unexplained surplus: custody beyond obligations + the in-flight allowance.
    let expected_max = obligations.saturating_add(s.pending_mints);
    if s.custody_balance > expected_max.saturating_add(tolerance) {
        return ReconcileVerdict::UnexplainedSurplus {
            surplus: s.custody_balance - expected_max,
        };
    }
    ReconcileVerdict::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> ReconcileSnapshot {
        // A clean, balanced system: 1 XRP operator reserve, 10 XRP supply fully
        // backed, nothing pending/quarantined/owed.
        ReconcileSnapshot {
            custody_balance: 11_000_000,
            operator_capital: 1_000_000,
            ledger_supply: 10_000_000,
            derived_supply: 10_000_000,
            pending_mints: 0,
            quarantined: 0,
            owed_unsent_withdrawals: 0,
            ledger_index: 9_000_000,
        }
    }

    #[test]
    fn balanced_is_ok() {
        assert_eq!(reconcile(&base(), 0), ReconcileVerdict::Ok);
        assert!(is_backed(11_000_000, 1_000_000, 10_000_000));
    }

    #[test]
    fn shortfall_is_underbacked() {
        let mut s = base();
        s.custody_balance = 10_999_999; // 1 drop short of operator_capital + supply
        assert_eq!(
            reconcile(&s, 0),
            ReconcileVerdict::UnderBacked { shortfall: 1 }
        );
        assert!(!is_backed(
            s.custody_balance,
            s.operator_capital,
            s.ledger_supply
        ));
    }

    #[test]
    fn pending_and_quarantine_and_owed_explain_surplus() {
        // Custody legitimately exceeds backing by pending + quarantine + owed.
        let mut s = base();
        s.pending_mints = 2_000_000;
        s.quarantined = 500_000;
        s.owed_unsent_withdrawals = 300_000;
        s.custody_balance = 11_000_000 + 2_000_000 + 500_000 + 300_000;
        assert_eq!(reconcile(&s, 0), ReconcileVerdict::Ok);
    }

    #[test]
    fn unexplained_surplus_alarms() {
        // Extra XRP appeared (e.g. an AccountDelete sweep) with no accounting term.
        let mut s = base();
        s.custody_balance += 7_777;
        assert_eq!(
            reconcile(&s, 0),
            ReconcileVerdict::UnexplainedSurplus { surplus: 7_777 }
        );
        // Within tolerance, it's fine.
        assert_eq!(reconcile(&s, 10_000), ReconcileVerdict::Ok);
    }

    #[test]
    fn supply_sources_must_agree() {
        let mut s = base();
        s.derived_supply = 9_000_000; // event log says less than the ledger
                                      // custody (11M) still ≥ operator(1M)+ledger(10M)=11M, so not under-backed;
                                      // the mismatch is what fires.
        assert_eq!(
            reconcile(&s, 0),
            ReconcileVerdict::SupplyMismatch {
                ledger: 10_000_000,
                derived: 9_000_000
            }
        );
    }

    #[test]
    fn ledger_below_derived_is_benign_fee_burn() {
        // The ledger burned fees (user transfers/approves) the minter never saw, so
        // ledger_supply < derived_supply. That is expected — NOT a mismatch.
        let mut s = base();
        s.ledger_supply = 9_999_000; // 1000-drop approve fee burned on the ledger
        s.derived_supply = 10_000_000; // minter's mint−burn view
        s.custody_balance = s.operator_capital + s.ledger_supply; // backs the ledger supply
        assert_eq!(reconcile(&s, 0), ReconcileVerdict::Ok);
    }

    #[test]
    fn ledger_above_derived_is_a_real_mismatch() {
        // The ledger somehow has MORE than the minter minted-minus-burned →
        // over-issuance / torn burn → alarm.
        let mut s = base();
        s.derived_supply = 9_000_000;
        s.ledger_supply = 10_000_000;
        assert!(matches!(
            reconcile(&s, 0),
            ReconcileVerdict::SupplyMismatch { .. }
        ));
    }

    #[test]
    fn underbacking_takes_priority_over_other_signals() {
        let mut s = base();
        s.custody_balance = 5_000_000; // badly under-backed
        s.derived_supply = 8_000_000; // also mismatched
        assert!(matches!(
            reconcile(&s, 0),
            ReconcileVerdict::UnderBacked { .. }
        ));
    }
}
