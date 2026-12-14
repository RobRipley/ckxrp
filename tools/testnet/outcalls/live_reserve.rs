//! Staged only in the disposable XRP-14 local minter build.

/// Public XRPL Testnet genesis account used in the XRP-11 evidence capture.
const SAMPLE_ACCOUNT: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

#[ic_cdk::update]
async fn live_reserve() -> Result<String, String> {
    crate::require_governance()?;
    let balance = crate::reserve_verification::verified_balance(SAMPLE_ACCOUNT).await?;
    Ok(format!(
        "account={SAMPLE_ACCOUNT} validated=true ledger_index={} balance_drops={}",
        balance.ledger_index, balance.drops
    ))
}
