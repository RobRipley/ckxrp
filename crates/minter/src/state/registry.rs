//! The destination-tag ↔ account registry: a bijection between a u32 XRPL
//! destination tag and the ICRC [`StorableAccount`] that deposits under it.
//!
//! A `u32` cannot encode a 29-byte principal and a hash-to-u32 has unacceptable
//! birthday-collision risk for funds, so tags are an EXPLICIT registry, allocated
//! sequentially and persisted. Properties this module guarantees:
//!
//!  - **Atomic & idempotent:** `assign_tag` is synchronous (no await) and returns
//!    the SAME tag for the same `(owner, subaccount)` — retries never burn a tag.
//!  - **Tag 0 is reserved:** the first tag is 1; 0 is never assigned (an absent or
//!    `Some(0)` DestinationTag is unattributed → quarantine).
//!  - **Never reassigned:** the bijection is stable across upgrades. The next tag
//!    is DERIVED from the forward map's max key, so it survives replay with no
//!    separate counter to desync.
//!  - **Bounded per owner:** a cap blocks subaccount-enumeration registry bloat.

use candid::Principal;
use ic_stable_structures::storable::{Bound, Storable};
use ic_stable_structures::{Memory, StableBTreeMap};
use std::borrow::Cow;

use crate::types::StorableAccount;

/// Default cap on distinct tags a single principal may hold (anti-enumeration).
pub const DEFAULT_MAX_TAGS_PER_OWNER: u32 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagError {
    /// The owner already holds `DEFAULT_MAX_TAGS_PER_OWNER` distinct tags.
    PerOwnerCapExceeded,
    /// The u32 tag space is exhausted (≈4.29B tags). Operationally unreachable in
    /// Phase 1; returned rather than wrapping to the reserved 0.
    TagSpaceExhausted,
}

/// `Principal` in `StableBTreeMap`-key form (raw bytes, ≤ 29).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct StorablePrincipal(Principal);

impl Storable for StorablePrincipal {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.0.as_slice().to_vec())
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        StorablePrincipal(Principal::from_slice(&bytes))
    }
    const BOUND: Bound = Bound::Bounded {
        max_size: 29,
        is_fixed_size: false,
    };
}

/// The tag registry over three stable maps: tag→account, account→tag, and a
/// per-owner tag count for the cap.
pub struct Registry<M: Memory> {
    fwd: StableBTreeMap<u32, StorableAccount, M>,
    rev: StableBTreeMap<StorableAccount, u32, M>,
    per_owner: StableBTreeMap<StorablePrincipal, u32, M>,
}

impl<M: Memory> Registry<M> {
    pub fn init(fwd_mem: M, rev_mem: M, per_owner_mem: M) -> Self {
        Self {
            fwd: StableBTreeMap::init(fwd_mem),
            rev: StableBTreeMap::init(rev_mem),
            per_owner: StableBTreeMap::init(per_owner_mem),
        }
    }

    /// Allocate (or return the existing) tag for `account`, capping per owner.
    /// Synchronous and idempotent: NO await may occur between the lookup and the
    /// persist, so two concurrent callers can never collide on one tag.
    pub fn assign_tag(
        &mut self,
        account: StorableAccount,
        max_per_owner: u32,
    ) -> Result<u32, TagError> {
        // Idempotent: an existing assignment is returned without burning a tag or
        // touching the per-owner count.
        if let Some(tag) = self.rev.get(&account) {
            return Ok(tag);
        }
        let owner = StorablePrincipal(account.owner);
        let owned = self.per_owner.get(&owner).unwrap_or(0);
        if owned >= max_per_owner {
            return Err(TagError::PerOwnerCapExceeded);
        }
        // Next tag = max existing + 1, starting at 1 (0 is reserved). Derived from
        // the map so it cannot desync from persisted state across upgrades.
        let next = match self.fwd.last_key_value() {
            Some((max, _)) => max.checked_add(1).ok_or(TagError::TagSpaceExhausted)?,
            None => 1,
        };
        self.fwd.insert(next, account.clone());
        self.rev.insert(account, next);
        self.per_owner.insert(owner, owned + 1);
        Ok(next)
    }

    /// The account a deposit under `tag` credits, if `tag` is registered.
    pub fn lookup(&self, tag: u32) -> Option<StorableAccount> {
        if tag == 0 {
            return None; // reserved; never a real assignment
        }
        self.fwd.get(&tag)
    }

    /// The tag already assigned to `account`, if any (for `get_deposit_info`).
    pub fn tag_of(&self, account: &StorableAccount) -> Option<u32> {
        self.rev.get(account)
    }

    pub fn len(&self) -> u64 {
        self.fwd.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fwd.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::DefaultMemoryImpl;

    /// A fresh, isolated registry over three independent in-memory buffers — no
    /// shared thread-local state, so tests cannot contaminate each other.
    fn fresh() -> Registry<DefaultMemoryImpl> {
        Registry::init(
            DefaultMemoryImpl::default(),
            DefaultMemoryImpl::default(),
            DefaultMemoryImpl::default(),
        )
    }

    fn acct(owner: u8, sub: Option<u8>) -> StorableAccount {
        StorableAccount::new(Principal::from_slice(&[owner; 10]), sub.map(|b| [b; 32]))
    }

    #[test]
    fn first_tag_is_one_and_zero_is_reserved() {
        let mut r = fresh();
        let tag = r
            .assign_tag(acct(1, None), DEFAULT_MAX_TAGS_PER_OWNER)
            .unwrap();
        assert_eq!(tag, 1, "tags start at 1");
        assert_eq!(r.lookup(0), None, "tag 0 is never a real assignment");
    }

    #[test]
    fn assignment_is_idempotent_and_does_not_burn_tags() {
        let mut r = fresh();
        let a = acct(1, Some(7));
        let first = r.assign_tag(a.clone(), DEFAULT_MAX_TAGS_PER_OWNER).unwrap();
        let again = r.assign_tag(a.clone(), DEFAULT_MAX_TAGS_PER_OWNER).unwrap();
        assert_eq!(first, again, "same (owner, subaccount) -> same tag");
        assert_eq!(r.len(), 1, "no extra tag burned on retry");
    }

    #[test]
    fn distinct_accounts_get_distinct_increasing_tags() {
        let mut r = fresh();
        let t1 = r
            .assign_tag(acct(1, None), DEFAULT_MAX_TAGS_PER_OWNER)
            .unwrap();
        let t2 = r
            .assign_tag(acct(2, None), DEFAULT_MAX_TAGS_PER_OWNER)
            .unwrap();
        let t3 = r
            .assign_tag(acct(1, Some(9)), DEFAULT_MAX_TAGS_PER_OWNER)
            .unwrap();
        assert_eq!((t1, t2, t3), (1, 2, 3));
        assert_ne!(t1, t2);
    }

    #[test]
    fn lookup_and_tag_of_are_inverse() {
        let mut r = fresh();
        let a = acct(5, Some(3));
        let tag = r.assign_tag(a.clone(), DEFAULT_MAX_TAGS_PER_OWNER).unwrap();
        assert_eq!(r.lookup(tag), Some(a.clone()));
        assert_eq!(r.tag_of(&a), Some(tag));
        assert_eq!(r.lookup(999), None, "unknown tag -> None (quarantine)");
    }

    #[test]
    fn per_owner_cap_blocks_enumeration() {
        let mut r = fresh();
        // Same owner, many subaccounts. Cap at 3.
        for i in 0..3u8 {
            assert!(r.assign_tag(acct(1, Some(i)), 3).is_ok());
        }
        assert_eq!(
            r.assign_tag(acct(1, Some(99)), 3),
            Err(TagError::PerOwnerCapExceeded)
        );
        // A DIFFERENT owner is unaffected by the first owner's count.
        assert!(r.assign_tag(acct(2, None), 3).is_ok());
        // Re-assigning an EXISTING (owner, subaccount) still works at the cap
        // (idempotent path doesn't count against the cap).
        assert!(r.assign_tag(acct(1, Some(0)), 3).is_ok());
    }

    #[test]
    fn bijection_survives_reinit_over_same_memory() {
        // Simulates an upgrade: re-init the maps over the SAME backing memory and
        // confirm the bijection (and the derived next-tag) persist.
        let fwd = DefaultMemoryImpl::default();
        let rev = DefaultMemoryImpl::default();
        let cnt = DefaultMemoryImpl::default();
        let a = acct(1, Some(1));
        let b = acct(2, Some(2));
        let (ta, tb) = {
            let mut r = Registry::init(fwd.clone(), rev.clone(), cnt.clone());
            (
                r.assign_tag(a.clone(), DEFAULT_MAX_TAGS_PER_OWNER).unwrap(),
                r.assign_tag(b.clone(), DEFAULT_MAX_TAGS_PER_OWNER).unwrap(),
            )
        };
        // "Upgrade": new Registry over the same memory.
        let mut r2 = Registry::init(fwd, rev, cnt);
        assert_eq!(r2.tag_of(&a), Some(ta), "mapping persisted");
        assert_eq!(r2.tag_of(&b), Some(tb));
        // Next allocation continues after the max — never reuses ta/tb.
        let tc = r2
            .assign_tag(acct(3, None), DEFAULT_MAX_TAGS_PER_OWNER)
            .unwrap();
        assert_eq!(tc, tb + 1, "next tag derived from persisted max");
    }
}
