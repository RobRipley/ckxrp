//! The append-only audit event log.
//!
//! Authoritative state (registry, seen-set, withdrawals, quarantine) lives in
//! `StableBTreeMap`s that persist across upgrades directly — the event log is NOT
//! replayed to rebuild it (that would brick upgrades at scale; review must-fix on
//! stable-structure state). The log is a transparent, append-only history, and the
//! pure [`tally`] fold derives a supply figure from it that serves as ONE
//! independent leg of the three-way reconcile (custody balance vs ledger
//! `total_supply` vs this event-derived supply).
//!
//! The fold is pure and deterministic: no time, no RNG, no I/O. Money-moving events
//! carry the exact base-unit amounts so the tally is exact.

use candid::{CandidType, Decode, Deserialize, Encode};
use ic_stable_structures::storable::{Bound, Storable};
use std::borrow::Cow;

use crate::types::Drops;

/// One audit-log entry. Money-moving variants carry exact base-unit (drops)
/// amounts. Privacy: the tag↔principal link is NOT recorded here (it lives only in
/// the access-controlled registry), so a public event feed cannot deanonymize
/// depositors.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq)]
pub enum Event {
    /// A validated deposit was credited: `drops` ckXRP minted at ledger `block`.
    DepositMinted {
        tx_hash: String,
        tag: u32,
        drops: Drops,
        block: u64,
    },
    /// A deposit could not be credited and is held for governance recovery.
    Quarantined {
        tx_hash: String,
        drops: Drops,
        reason: String,
    },
    /// A quarantined deposit was resolved: `drops` left the quarantine bucket and
    /// `minted` was re-credited (0 on refund-to-source, == `drops` on
    /// attribute-and-mint).
    QuarantineResolved {
        tx_hash: String,
        action: String,
        drops: Drops,
        minted: Drops,
    },
    /// A withdrawal was requested (intent committed BEFORE the burn).
    WithdrawalRequested { id: u64, amount: Drops },
    /// The burn committed on the ledger: supply dropped by `amount` at `block`.
    BurnAccepted { id: u64, amount: Drops, block: u64 },
    /// A withdrawal Payment was signed (recorded BEFORE submit).
    WithdrawalSigned {
        id: u64,
        sequence: u32,
        last_ledger_sequence: u32,
        local_tx_hash: String,
    },
    /// The signed Payment was submitted to rippled.
    WithdrawalSubmitted { id: u64, tx_hash: String },
    /// The Payment validated with tesSUCCESS.
    WithdrawalConfirmed { id: u64, ledger_index: u32 },
    /// A withdrawal was retried under the SAME sequence (bumped LLS/fee).
    WithdrawalRetried {
        id: u64,
        sequence: u32,
        last_ledger_sequence: u32,
        local_tx_hash: String,
    },
    /// A permanently-undeliverable withdrawal was refunded: `amount` re-minted.
    WithdrawalRefunded { id: u64, amount: Drops, block: u64 },
    /// A withdrawal reached a terminal failed state needing operator attention.
    WithdrawalFailed { id: u64, reason: String },
    /// XRPL fee drops destroyed by a landed tec / retry (no offsetting burn).
    FeeDestroyed { drops: u64, context: String },
    /// Minting + new withdrawals halted (automatic on breach, or governance).
    Halted { reason: String },
    /// Operations resumed by governance after the invariant was re-satisfied.
    Resumed,
    /// Operator capital topped up the custody account reserve.
    ReserveToppedUp { drops: Drops },
}

impl Storable for Event {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode Event"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode Event")
    }
    const BOUND: Bound = Bound::Unbounded;
}

/// The result of folding the audit log: exact base-unit tallies. Maintained
/// incrementally by `state::append_event` (so the reconcile's event-derived-supply
/// leg is O(1)) and also recomputable from the full log via [`tally`] for audit.
#[derive(CandidType, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SupplyTally {
    /// Total minted (deposits credited + withdrawal refunds re-minted).
    pub minted: Drops,
    /// Total burned (withdrawal burns committed).
    pub burned: Drops,
    /// Currently-quarantined drops (quarantined − resolved).
    pub quarantined: Drops,
    /// XRPL fee drops destroyed with no offsetting burn (tec / retry).
    pub destroyed_fees: u128,
}

impl SupplyTally {
    /// Event-log-derived ckXRP supply = minted − burned. Saturating: a well-formed
    /// log never burns more than minted, but never underflow on a torn log.
    pub fn derived_supply(&self) -> Drops {
        self.minted.saturating_sub(self.burned)
    }
}

impl Storable for SupplyTally {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode SupplyTally"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode SupplyTally")
    }
    const BOUND: Bound = Bound::Bounded {
        max_size: 96,
        is_fixed_size: false,
    };
}

/// Apply one event's contribution to a running tally. The single definition of how
/// each event moves the books — used by both the incremental running tally
/// (`state::append_event`) and the full-log [`tally`] fold, so they cannot drift.
pub fn apply(t: &mut SupplyTally, ev: &Event) {
    match ev {
        Event::DepositMinted { drops, .. } => t.minted = t.minted.saturating_add(*drops),
        Event::WithdrawalRefunded { amount, .. } => t.minted = t.minted.saturating_add(*amount),
        Event::BurnAccepted { amount, .. } => t.burned = t.burned.saturating_add(*amount),
        Event::Quarantined { drops, .. } => t.quarantined = t.quarantined.saturating_add(*drops),
        Event::QuarantineResolved { drops, minted, .. } => {
            // The resolved deposit leaves the held bucket; if it was
            // attributed-and-minted, that `minted` also enters supply.
            t.quarantined = t.quarantined.saturating_sub(*drops);
            t.minted = t.minted.saturating_add(*minted);
        }
        Event::FeeDestroyed { drops, .. } => {
            t.destroyed_fees = t.destroyed_fees.saturating_add(u128::from(*drops))
        }
        _ => {}
    }
}

/// Pure, deterministic fold of the audit log into [`SupplyTally`].
pub fn tally<'a>(events: impl Iterator<Item = &'a Event>) -> SupplyTally {
    let mut t = SupplyTally::default();
    for ev in events {
        apply(&mut t, ev);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_log_is_zero_supply() {
        assert_eq!(tally([].iter()).derived_supply(), 0);
    }

    #[test]
    fn mint_minus_burn_is_supply() {
        let events = vec![
            Event::DepositMinted {
                tx_hash: "A".into(),
                tag: 1,
                drops: 1_000_000,
                block: 1,
            },
            Event::DepositMinted {
                tx_hash: "B".into(),
                tag: 2,
                drops: 500_000,
                block: 2,
            },
            Event::WithdrawalRequested {
                id: 1,
                amount: 300_000,
            },
            Event::BurnAccepted {
                id: 1,
                amount: 300_000,
                block: 3,
            },
        ];
        let t = tally(events.iter());
        assert_eq!(t.minted, 1_500_000);
        assert_eq!(t.burned, 300_000);
        assert_eq!(t.derived_supply(), 1_200_000);
    }

    #[test]
    fn refund_re_mints_into_supply() {
        // A burned-then-refunded withdrawal nets to zero supply change.
        let events = vec![
            Event::DepositMinted {
                tx_hash: "A".into(),
                tag: 1,
                drops: 1_000_000,
                block: 1,
            },
            Event::BurnAccepted {
                id: 1,
                amount: 400_000,
                block: 2,
            },
            Event::WithdrawalRefunded {
                id: 1,
                amount: 400_000,
                block: 3,
            },
        ];
        assert_eq!(tally(events.iter()).derived_supply(), 1_000_000);
    }

    #[test]
    fn quarantine_and_fees_are_tracked() {
        let events = vec![
            Event::Quarantined {
                tx_hash: "Q".into(),
                drops: 250_000,
                reason: "no tag".into(),
            },
            Event::FeeDestroyed {
                drops: 20,
                context: "tecPATH_DRY".into(),
            },
        ];
        let t = tally(events.iter());
        assert_eq!(t.quarantined, 250_000);
        assert_eq!(t.destroyed_fees, 20);
    }

    #[test]
    fn quarantine_resolution_leaves_bucket_and_attribute_mints() {
        // Two quarantined deposits: one refunded (mints 0), one attributed (mints
        // the full amount). The held bucket nets to zero; supply rises by the
        // attributed amount only.
        let events = vec![
            Event::Quarantined {
                tx_hash: "R".into(),
                drops: 100,
                reason: "no tag".into(),
            },
            Event::Quarantined {
                tx_hash: "A".into(),
                drops: 250,
                reason: "unknown tag".into(),
            },
            Event::QuarantineResolved {
                tx_hash: "R".into(),
                action: "refund".into(),
                drops: 100,
                minted: 0,
            },
            Event::QuarantineResolved {
                tx_hash: "A".into(),
                action: "attribute".into(),
                drops: 250,
                minted: 250,
            },
        ];
        let t = tally(events.iter());
        assert_eq!(t.quarantined, 0, "both resolved -> bucket empty");
        assert_eq!(t.minted, 250, "only the attributed deposit minted");
    }

    #[test]
    fn fold_is_deterministic() {
        let events = vec![
            Event::DepositMinted {
                tx_hash: "A".into(),
                tag: 1,
                drops: 7,
                block: 1,
            },
            Event::BurnAccepted {
                id: 1,
                amount: 3,
                block: 2,
            },
        ];
        assert_eq!(tally(events.iter()), tally(events.iter()));
    }

    #[test]
    fn event_round_trips_through_storable() {
        let ev = Event::WithdrawalSigned {
            id: 42,
            sequence: 100,
            last_ledger_sequence: 9_000_075,
            local_tx_hash: "ABCD".into(),
        };
        assert_eq!(Event::from_bytes(ev.to_bytes()), ev);
    }
}
