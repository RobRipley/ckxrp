//! Feature-gated deposit lookup for the two local XRPL mock endpoints.

use std::future::Future;

use serde::{Deserialize, Serialize};

use super::{
    as_u64, classify_delivered, reduced_response, tx_field, tx_meta, DeliveredAmount, HttpResponse,
    TransformArgs, ValidatedTx, Value, XrpTxOutcome,
};

pub(crate) const TRANSFORM_CONTEXT: &[u8] = b"independent-deposit";
const FIRST_URL: &str = "https://deposit-a.invalid/";
const SECOND_URL: &str = "https://deposit-b.invalid/";

/// Canonical validated facts. The transform strips fields outside this evidence,
/// so node-specific metadata and API version differences are immaterial.
#[derive(Deserialize, PartialEq, Serialize)]
struct Evidence {
    hash: String,
    ledger_index: u32,
    engine_result: String,
    transaction_type: String,
    source: String,
    destination: Option<String>,
    destination_tag: Option<u32>,
    delivered: Option<Delivery>,
}

#[derive(Deserialize, PartialEq, Serialize)]
enum Delivery {
    Native(u128),
    Issued(Value),
}

fn hash(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    (value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_uppercase())
}

fn address(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    (value.len() <= 35 && xrpl_core::is_valid_classic_address(value)).then(|| value.to_owned())
}

fn index(value: &Value) -> Option<u32> {
    u32::try_from(as_u64(value)?).ok()
}

impl Evidence {
    fn from_response(response: &Value) -> Option<Self> {
        let result = response.get("result")?;
        if result.get("validated")?.as_bool() != Some(true)
            || !matches!(result.get("error"), None | Some(Value::Null))
        {
            return None;
        }
        let tx = result.get("tx_json").unwrap_or(result);
        tx.as_object()?;
        // v1 is flat. v2 can return the hash outside tx_json. If both are
        // present they must identify the same transaction.
        let hash = match (result.get("hash"), result.pointer("/tx_json/hash")) {
            (Some(outer), Some(inner)) if hash(outer)? != hash(inner)? => return None,
            (Some(value), _) | (_, Some(value)) => hash(value)?,
            (None, None) => return None,
        };
        let ledger_index = index(result.get("ledger_index")?)?;
        if ledger_index == 0 {
            return None;
        }

        let meta = tx_meta(result)?;
        let engine_result = meta.get("TransactionResult")?.as_str()?;
        let succeeded = engine_result == "tesSUCCESS";
        if !succeeded
            && !engine_result
                .strip_prefix("tec")
                .is_some_and(valid_result_suffix)
        {
            return None;
        }
        let transaction_type = tx_field(result, "TransactionType")?.as_str()?;
        if transaction_type.is_empty()
            || [
                "TransactionType",
                "Account",
                "Destination",
                "DestinationTag",
            ]
            .iter()
            .any(|field| matches!((result.get(field), tx.get(field)), (Some(a), Some(b)) if a != b))
        {
            return None;
        }

        let source = address(tx_field(result, "Account")?)?;
        let destination = match tx_field(result, "Destination") {
            Some(value) => Some(address(value)?),
            None if transaction_type != "Payment" => None,
            None => return None,
        };
        let destination_tag = match tx_field(result, "DestinationTag") {
            Some(value) => Some(index(value)?),
            None => None,
        };
        let delivered = match (meta.get("delivered_amount"), meta.get("DeliveredAmount")) {
            (Some(a), Some(b)) if a != b => return None,
            (Some(value), _) | (_, Some(value)) => Some(delivery(value)?),
            (None, None) if succeeded && transaction_type == "Payment" => return None,
            (None, None) => None,
        };
        Some(Self {
            hash,
            ledger_index,
            engine_result: engine_result.to_owned(),
            transaction_type: transaction_type.to_owned(),
            source,
            destination,
            destination_tag,
            delivered,
        })
    }

    fn into_outcome(self) -> XrpTxOutcome {
        XrpTxOutcome::Validated(ValidatedTx {
            ledger_index: self.ledger_index,
            succeeded: self.engine_result == "tesSUCCESS",
            engine_result: self.engine_result,
            transaction_type: self.transaction_type,
            source: Some(self.source),
            destination: self.destination,
            destination_tag: self.destination_tag,
            delivered: match self.delivered {
                Some(Delivery::Native(drops)) => DeliveredAmount::Drops(drops),
                Some(Delivery::Issued(_)) => DeliveredAmount::IssuedCurrency,
                None => DeliveredAmount::Absent,
            },
        })
    }
}

fn valid_result_suffix(suffix: &str) -> bool {
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn delivery(value: &Value) -> Option<Delivery> {
    match classify_delivered(Some(value)) {
        DeliveredAmount::Drops(drops) if drops > 0 => Some(Delivery::Native(drops)),
        DeliveredAmount::IssuedCurrency => {
            value.get("currency")?.as_str().filter(|s| !s.is_empty())?;
            value.get("value")?.as_str().filter(|s| !s.is_empty())?;
            address(value.get("issuer")?)?;
            Some(Delivery::Issued(value.clone()))
        }
        _ => None,
    }
}

pub(super) fn transform(args: TransformArgs) -> HttpResponse {
    let evidence = (args.response.status == candid::Nat::from(200u16))
        .then(|| serde_json::from_slice(&args.response.body).ok())
        .flatten()
        .as_ref()
        .and_then(Evidence::from_response);
    // All absent, nonvalidated or malformed observations reduce to null.
    reduced_response(serde_json::to_vec(&evidence).unwrap_or_else(|_| b"null".to_vec()))
}

async fn read_evidence(read: impl Future<Output = Result<Vec<u8>, String>>) -> Option<Evidence> {
    serde_json::from_slice(&read.await.ok()?).ok()
}

pub(crate) async fn fetch<F: Future<Output = Result<Vec<u8>, String>>>(
    tx_hash: &str,
    mut read: impl FnMut(&'static str) -> F,
) -> XrpTxOutcome {
    let Some(first) = read_evidence(read(FIRST_URL)).await else {
        return XrpTxOutcome::Pending;
    };
    if !first.hash.eq_ignore_ascii_case(tx_hash) {
        return XrpTxOutcome::Pending;
    }
    match read_evidence(read(SECOND_URL)).await {
        Some(second) if first == second => first.into_outcome(),
        _ => XrpTxOutcome::Pending,
    }
}

#[cfg(test)]
mod testnet_replay {
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::xrpl::rpc::transform_tx;

    fn capture() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../tools/testnet/deposit/capture.json"
        ))
        .expect("normalized XRPL Testnet capture")
    }

    fn replay(tx_hash: &str, sources: &[Value]) -> XrpTxOutcome {
        let mut responses = [(FIRST_URL, &sources[0]), (SECOND_URL, &sources[1])].into_iter();
        let outcome = {
            let replay = fetch(tx_hash, |url| {
                let (expected_url, source) = responses.next().expect("at most two source reads");
                assert_eq!(url, expected_url);
                let captured = &source["tx"];
                let transformed = transform_tx(TransformArgs {
                    context: TRANSFORM_CONTEXT.to_vec(),
                    response: HttpResponse {
                        status: candid::Nat::from(captured["http_status"].as_u64().unwrap()),
                        headers: vec![],
                        body: serde_json::to_vec(&captured["response"]).unwrap(),
                    },
                });
                std::future::ready(Ok(transformed.body))
            });
            let mut replay = std::pin::pin!(replay);
            match replay
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                Poll::Ready(outcome) => outcome,
                Poll::Pending => panic!("offline replay must complete without suspending"),
            }
        };
        assert!(responses.next().is_none(), "replay must use both sources");
        outcome
    }

    #[test]
    fn xrp_10_accepts_agreed_testnet_payment_evidence() {
        let capture = capture();
        let tx_hash = capture["transaction_hash"].as_str().unwrap();
        let sources = capture["sources"].as_array().unwrap();
        for source in sources {
            let ledger = &source["ledger"]["response_excerpt"];
            assert_eq!(ledger["validated"], true);
            assert_eq!(ledger["ledger_hash"], capture["ledger_hash"]);
            assert_eq!(ledger["ledger_index"], capture["ledger_index"]);
            assert_eq!(ledger["matched_transaction"], tx_hash);
            assert_eq!(source["server_info"]["response_excerpt"]["network_id"], 1);
        }
        let XrpTxOutcome::Validated(tx) = replay(tx_hash, sources) else {
            panic!("the verifier must accept matching validated payment evidence");
        };
        let ripple_payment = &sources[0]["tx"]["response"]["result"];
        assert_eq!(tx.ledger_index, 466_193);
        assert!(tx.succeeded);
        assert_eq!(tx.engine_result, "tesSUCCESS");
        assert_eq!(tx.transaction_type, "Payment");
        assert_eq!(tx.source.as_deref(), ripple_payment["Account"].as_str());
        assert_eq!(
            tx.destination.as_deref(),
            ripple_payment["Destination"].as_str()
        );
        assert_eq!(tx.destination_tag, None);
        assert_eq!(tx.delivered, DeliveredAmount::Drops(9_897));
    }

    #[test]
    fn xrp_10_keeps_paired_testnet_payment_pending_on_amount_mismatch() {
        let mut capture = capture();
        capture["sources"][1]["tx"]["response"]["result"]["meta"]["delivered_amount"] =
            Value::String("9898".into());
        let tx_hash = capture["transaction_hash"].as_str().unwrap();
        let sources = capture["sources"].as_array().unwrap();
        assert_eq!(replay(tx_hash, sources), XrpTxOutcome::Pending);
    }
}
