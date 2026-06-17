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
