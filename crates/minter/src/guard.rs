//! Caller authorization + single-flight guards.
//!
//! The authorization checks are pure functions over an explicit caller principal
//! so they unit-test without a replica; the canister endpoints call them with
//! `ic_cdk::caller()`. (The deposit-by-hash CAS guard and the custody signing
//! lock / Sequence allocator are added in P2/P3.)

use candid::Principal;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// The anonymous principal (`2vxsx-fae`) called a state-changing endpoint.
    Anonymous,
    /// A privileged endpoint was called by someone other than governance.
    NotGovernance,
    /// A state-changing endpoint was called while the minter is halted.
    Halted,
}

impl AuthError {
    pub fn message(&self) -> &'static str {
        match self {
            AuthError::Anonymous => "anonymous principal is not allowed",
            AuthError::NotGovernance => "caller is not the governance principal",
            AuthError::Halted => "minter is halted",
        }
    }
}

/// Reject the anonymous principal on every state-mutating / tag-issuing endpoint.
pub fn ensure_not_anonymous(caller: Principal) -> Result<(), AuthError> {
    if caller == Principal::anonymous() {
        Err(AuthError::Anonymous)
    } else {
        Ok(())
    }
}

/// Gate a privileged endpoint on the governance principal — NOT the canister
/// controllers (controllers manage code, not money).
pub fn ensure_governance(caller: Principal, governance: Principal) -> Result<(), AuthError> {
    if caller == governance {
        Ok(())
    } else {
        Err(AuthError::NotGovernance)
    }
}

pub(crate) mod deposit_rate {
    //! In-memory limits for callers that would start an XRP deposit verification.

    use candid::Principal;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};

    pub(crate) const WINDOW_NANOS: u64 = 60 * 1_000_000_000;
    pub(crate) const READS_PER_WINDOW: u8 = 8;
    const MAX_ACTIVE_CALLERS: usize = 4_096;

    #[derive(Default)]
    struct Limiter {
        reads: BTreeMap<Principal, u8>,
        // Replica time is nondecreasing. A caller stays in the queue until its
        // window expires, even if it has used the entire allowance.
        windows: VecDeque<(u64, Principal)>,
    }

    impl Limiter {
        fn admit(&mut self, caller: Principal, now: u64) -> bool {
            while let Some(&(started_at, expired_caller)) = self.windows.front() {
                if now.saturating_sub(started_at) < WINDOW_NANOS {
                    break;
                }
                self.windows.pop_front();
                self.reads.remove(&expired_caller);
            }
            if let Some(reads) = self.reads.get_mut(&caller) {
                if *reads == READS_PER_WINDOW {
                    return false;
                }
                *reads += 1;
                return true;
            }
            // Fail closed at capacity. Evicting active callers would reset their limits.
            if self.reads.len() == MAX_ACTIVE_CALLERS {
                return false;
            }
            self.reads.insert(caller, 1);
            self.windows.push_back((now, caller));
            true
        }
    }

    thread_local! {
        static LIMITER: RefCell<Limiter> = RefCell::new(Limiter::default());
    }

    pub(crate) fn admit(caller: Principal, now: u64) -> bool {
        LIMITER.with(|limiter| limiter.borrow_mut().admit(caller, now))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn capacity_preserves_active_quotas_and_reclaims_expired_slots() {
            let mut limiter = Limiter::default();
            let principal = |i: usize| Principal::from_slice(&(i as u32).to_be_bytes());
            let busy = principal(0);
            let new = principal(MAX_ACTIVE_CALLERS);
            for _ in 0..READS_PER_WINDOW {
                assert!(limiter.admit(busy, 1));
            }
            for i in 1..MAX_ACTIVE_CALLERS {
                assert!(limiter.admit(principal(i), 2));
            }
            assert!(!limiter.admit(new, WINDOW_NANOS));
            assert!(!limiter.admit(busy, WINDOW_NANOS));
            assert!(limiter.admit(principal(1), WINDOW_NANOS));
            assert_eq!(limiter.reads.len(), MAX_ACTIVE_CALLERS);
            assert_eq!(limiter.windows.len(), MAX_ACTIVE_CALLERS);

            assert!(limiter.admit(new, WINDOW_NANOS + 1));
            assert!(!limiter.reads.contains_key(&busy));
            assert_eq!(limiter.reads.len(), MAX_ACTIVE_CALLERS);
            assert_eq!(limiter.windows.len(), MAX_ACTIVE_CALLERS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_is_rejected() {
        assert_eq!(
            ensure_not_anonymous(Principal::anonymous()),
            Err(AuthError::Anonymous)
        );
        assert!(ensure_not_anonymous(Principal::from_slice(&[1, 2, 3])).is_ok());
    }

    #[test]
    fn governance_gate() {
        let gov = Principal::from_slice(&[9; 16]);
        let other = Principal::from_slice(&[8; 16]);
        assert!(ensure_governance(gov, gov).is_ok());
        assert_eq!(ensure_governance(other, gov), Err(AuthError::NotGovernance));
        // Even the anonymous principal is not governance.
        assert_eq!(
            ensure_governance(Principal::anonymous(), gov),
            Err(AuthError::NotGovernance)
        );
    }
}
