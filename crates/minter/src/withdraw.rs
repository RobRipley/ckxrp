//! Withdraw path.
//!
//! P1 scope: the PURE custody-Payment builder + reserve math (no async, no
//! signing) so the financial logic is unit-tested directly. P3 layers the FSM on
//! top: validate → durable intent → burn → durable Sequence allocation → sign →
//! submit → confirm / same-sequence retry / terminal refund.

use crate::types::Drops;
use xrpl_core::{ed25519_signing_pubkey, Payment};

/// Max valid drops (1e17 = 100 billion XRP, total supply). Guards the `Amount`
/// encoding so a buggy/lying RPC balance can never feed an out-of-range value in.
pub const MAX_DROPS: u128 = 100_000_000_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// The send amount is zero.
    ZeroAmount,
    /// The send amount exceeds the maximum possible XRP supply.
    AmountExceedsMax,
    /// The custody account is not activated/funded.
    Unfunded,
    /// `balance < send + fee + reserve`.
    InsufficientFunds { balance: Drops, needed: Drops },
}

/// Required reserve for an account: `base + owner_count * owner_reserve_inc`. A
/// pure wrapper should own NO ledger objects (`owner_count == 0`), so this usually
/// equals `base`; we still compute the full value and read `owner_count` live so a
/// network reserve change or an unexpectedly-owned object can never silently
/// understate the locked amount.
pub fn required_reserve(base_reserve: Drops, owner_reserve_inc: Drops, owner_count: u32) -> Drops {
    base_reserve.saturating_add(owner_reserve_inc.saturating_mul(u128::from(owner_count)))
}

/// Build a native-XRP custody `Payment` after a reserve + fee check. Pure: all the
/// financial gating is here and unit-tested; the async signing/broadcast wraps it.
///
/// `send_drops` is what the recipient receives (the caller computes
/// `send = burn_amount − fee` and has already range-checked it to `u64`).
#[allow(clippy::too_many_arguments)]
pub fn build_custody_payment(
    account: [u8; 20],
    destination: [u8; 20],
    pubkey: &[u8; 32],
    balance_drops: Drops,
    account_exists: bool,
    sequence: u32,
    current_ledger: u32,
    required_reserve_drops: Drops,
    send_drops: u64,
    fee_drops: u64,
    destination_tag: Option<u32>,
    last_ledger_buffer: u32,
) -> Result<Payment, BuildError> {
    if send_drops == 0 {
        return Err(BuildError::ZeroAmount);
    }
    if u128::from(send_drops) > MAX_DROPS {
        return Err(BuildError::AmountExceedsMax);
    }
    if !account_exists {
        return Err(BuildError::Unfunded);
    }
    let needed = u128::from(send_drops)
        .saturating_add(u128::from(fee_drops))
        .saturating_add(required_reserve_drops);
    if balance_drops < needed {
        return Err(BuildError::InsufficientFunds {
            balance: balance_drops,
            needed,
        });
    }
    Ok(Payment {
        account,
        destination,
        amount_drops: send_drops,
        fee_drops,
        sequence,
        last_ledger_sequence: current_ledger.saturating_add(last_ledger_buffer),
        destination_tag,
        signing_pub_key: ed25519_signing_pubkey(pubkey),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENDER: [u8; 20] = [0x11; 20];
    const DEST: [u8; 20] = [0x22; 20];
    const PK: [u8; 32] = [0xea; 32];

    #[test]
    fn required_reserve_includes_owned_objects() {
        assert_eq!(required_reserve(1_000_000, 200_000, 0), 1_000_000);
        assert_eq!(required_reserve(1_000_000, 200_000, 3), 1_600_000);
    }

    #[test]
    fn happy_path_sets_fields() {
        let p = build_custody_payment(
            SENDER, DEST, &PK, 50_000_000, true, 42, 9_000_000, 1_000_000, 1_000_000, 100,
            Some(99), 75,
        )
        .unwrap();
        assert_eq!(p.amount_drops, 1_000_000);
        assert_eq!(p.fee_drops, 100);
        assert_eq!(p.sequence, 42);
        assert_eq!(p.last_ledger_sequence, 9_000_075);
        assert_eq!(p.destination_tag, Some(99));
        assert_eq!(p.signing_pub_key[0], 0xED, "Ed25519 flag set");
    }

    #[test]
    fn rejects_zero_and_over_max() {
        assert_eq!(
            build_custody_payment(SENDER, DEST, &PK, u128::MAX, true, 1, 1, 0, 0, 100, None, 75),
            Err(BuildError::ZeroAmount)
        );
        let over = (MAX_DROPS + 1) as u64;
        assert_eq!(
            build_custody_payment(SENDER, DEST, &PK, u128::MAX, true, 1, 1, 0, over, 100, None, 75),
            Err(BuildError::AmountExceedsMax)
        );
    }

    #[test]
    fn rejects_unfunded() {
        assert_eq!(
            build_custody_payment(SENDER, DEST, &PK, 0, false, 0, 1, 0, 1_000_000, 100, None, 75),
            Err(BuildError::Unfunded)
        );
    }

    #[test]
    fn respects_reserve_and_fee() {
        // balance 1_500_000; reserve 1_000_000; fee 100; send 600_000 -> needs
        // 1_600_100 > balance -> insufficient.
        assert!(matches!(
            build_custody_payment(
                SENDER, DEST, &PK, 1_500_000, true, 1, 1, 1_000_000, 600_000, 100, None, 75
            ),
            Err(BuildError::InsufficientFunds { .. })
        ));
        // Exactly affordable: balance == send + fee + reserve.
        let needed = 600_000u128 + 100 + 1_000_000;
        assert!(build_custody_payment(
            SENDER, DEST, &PK, needed, true, 1, 1, 1_000_000, 600_000, 100, None, 75
        )
        .is_ok());
    }
}
