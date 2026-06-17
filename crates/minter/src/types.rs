//! Shared domain types for the ckXRP minter.
//!
//! `Drops` is the native-XRP integer unit (1 XRP = 1_000_000 drops); ckXRP uses
//! 6 decimals so 1 ckXRP base unit ≡ 1 drop. [`StorableAccount`] is the ICRC
//! account in a form that can key/value a `StableBTreeMap` (candid-encoded, with a
//! bounded size) and converts to/from `icrc_ledger_types`' `Account`.

use candid::{CandidType, Decode, Deserialize, Encode, Principal};
use ic_stable_structures::storable::{Bound, Storable};
use std::borrow::Cow;

/// Native-XRP / ckXRP base unit (drops). XRPL `Amount`/`Balance`/`Fee` are drops.
pub type Drops = u128;

/// An XRPL transaction hash as the canister stores/indexes it: the uppercase hex
/// of the 32-byte id. A newtype so a deposit hash is never confused with anything
/// else and is `Storable` as a fixed-ish key.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxHash(pub String);

impl TxHash {
    /// Normalise to uppercase hex (rippled returns mixed case; we key on one form).
    pub fn normalized(s: &str) -> Self {
        TxHash(s.trim().to_uppercase())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Storable for TxHash {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(self.0.as_bytes())
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        TxHash(String::from_utf8(bytes.into_owned()).expect("TxHash is valid utf8"))
    }
    // A 64-hex-char id; allow generous headroom for any future tagging.
    const BOUND: Bound = Bound::Bounded {
        max_size: 80,
        is_fixed_size: false,
    };
}

/// An ICRC account (owner + optional subaccount) in `StableBTreeMap`-storable form.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorableAccount {
    pub owner: Principal,
    pub subaccount: Option<[u8; 32]>,
}

impl StorableAccount {
    pub fn new(owner: Principal, subaccount: Option<[u8; 32]>) -> Self {
        Self { owner, subaccount }
    }
}

impl Storable for StorableAccount {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        // Our own type, deterministic candid encoding — a panic here is a bug, not
        // untrusted input.
        Cow::Owned(Encode!(self).expect("encode StorableAccount"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode StorableAccount")
    }
    // Principal ≤ 29 bytes + Option<[u8;32]> + candid overhead; 128 is ample.
    const BOUND: Bound = Bound::Bounded {
        max_size: 128,
        is_fixed_size: false,
    };
}

impl From<icrc_ledger_types::icrc1::account::Account> for StorableAccount {
    fn from(a: icrc_ledger_types::icrc1::account::Account) -> Self {
        StorableAccount {
            owner: a.owner,
            subaccount: a.subaccount,
        }
    }
}

impl From<StorableAccount> for icrc_ledger_types::icrc1::account::Account {
    fn from(a: StorableAccount) -> Self {
        icrc_ledger_types::icrc1::account::Account {
            owner: a.owner,
            subaccount: a.subaccount,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storable_account_round_trips() {
        let a = StorableAccount::new(Principal::from_slice(&[1, 2, 3, 4]), Some([7u8; 32]));
        let bytes = a.to_bytes();
        assert!(bytes.len() <= 128, "within bound");
        assert_eq!(StorableAccount::from_bytes(bytes), a);

        let none_sub = StorableAccount::new(Principal::anonymous(), None);
        assert_eq!(
            StorableAccount::from_bytes(none_sub.to_bytes()),
            none_sub
        );
    }

    #[test]
    fn storable_account_encoding_is_deterministic() {
        // StableBTreeMap lookups rely on identical values encoding to identical
        // bytes (it keys on the byte representation).
        let a = StorableAccount::new(Principal::from_slice(&[9; 16]), Some([3u8; 32]));
        let b = a.clone();
        assert_eq!(a.to_bytes(), b.to_bytes());
    }

    #[test]
    fn tx_hash_normalizes_case_and_round_trips() {
        let h = TxHash::normalized("ab4c7562a905");
        assert_eq!(h.as_str(), "AB4C7562A905");
        assert_eq!(TxHash::from_bytes(h.to_bytes()), h);
    }

    #[test]
    fn account_converts_to_and_from_icrc() {
        let icrc = icrc_ledger_types::icrc1::account::Account {
            owner: Principal::from_slice(&[5; 10]),
            subaccount: Some([1u8; 32]),
        };
        let s: StorableAccount = icrc.into();
        let back: icrc_ledger_types::icrc1::account::Account = s.into();
        assert_eq!(back, icrc);
    }
}
