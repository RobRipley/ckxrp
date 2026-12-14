//! Staged into the disposable local minter for the XRP-13 Testnet probe.

#[cfg(not(feature = "independent-verification"))]
compile_error!("the live deposit probe requires independent-verification");

use crate::xrpl::rpc::{deposit_diagnostics, DeliveredAmount, ValidatedTx, XrpTxOutcome};

// Public historical payment from tools/testnet/deposit/capture.json.
const TX_HASH: &str = "306A6A8623516A9099F82FA83BBC7C82E85EEE121E98D61D751DE06086002F02";
const LEDGER_INDEX: u32 = 466_193;
const DELIVERED_DROPS: u128 = 9_897;
const SOURCE: &str = "rs374qpmaRqvJbfo7Hxgo2c2ZHUNRAc9RE";
const DESTINATION: &str = "r3cy4DA5AA5wXcM9hWfQHDJDfPZUaYmUw9";

#[ic_cdk::update]
async fn live_deposit() -> Result<String, String> {
    crate::require_governance()?;

    let outcome = deposit_diagnostics::probe(TX_HASH).await;
    let XrpTxOutcome::Validated(actual) = outcome else {
        return Err(format!(
            "pending for {TX_HASH}: two matching validated deposit observations were not available"
        ));
    };

    let expected = ValidatedTx {
        ledger_index: LEDGER_INDEX,
        succeeded: true,
        engine_result: "tesSUCCESS".into(),
        transaction_type: "Payment".into(),
        source: Some(SOURCE.into()),
        destination: Some(DESTINATION.into()),
        destination_tag: None,
        delivered: DeliveredAmount::Drops(DELIVERED_DROPS),
    };
    if actual != expected {
        return Err(format!(
            "mismatch for {TX_HASH}: expected {expected:?}, received {actual:?}"
        ));
    }

    Ok(format!(
        "validated tx_hash={TX_HASH} ledger_index={LEDGER_INDEX} delivered_drops={DELIVERED_DROPS} \
         source={SOURCE} destination={DESTINATION} destination_tag=none \
         engine_result=tesSUCCESS transaction_type=Payment"
    ))
}
