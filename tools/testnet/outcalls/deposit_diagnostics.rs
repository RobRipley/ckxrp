//! Staged XRP-15 diagnostics. The ordinary minter does not include this module.

use std::cell::RefCell;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    as_u64, independent_deposit, independent_deposit_request, outcall_read, HttpResponse,
    TransformArgs, XrpTxOutcome, TX_CYCLES,
};

pub(super) const CONTEXT: &[u8] = b"xrp-15-deposit-diagnostics";

#[derive(Deserialize, Serialize)]
struct Envelope {
    http_status: String,
    body_bytes: usize,
    json_object: bool,
    rpc_error: Value,
    validated: Option<bool>,
    ledger_index: Option<u64>,
    tx_shape: String,
    evidence: String,
}

struct Read {
    origin: &'static str,
    used_by_verifier: bool,
    evidence: Value,
}

// Keep public error codes and short symbolic names. Never log provider bodies.
fn rpc_error(value: &Value) -> Value {
    let value = value.get("code").unwrap_or(value);
    match value {
        Value::Null | Value::Number(_) => value.clone(),
        Value::String(s)
            if s.len() <= 48
                && s.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') =>
        {
            value.clone()
        }
        _ => json!("error without a short symbolic code"),
    }
}

pub(super) fn transform(args: TransformArgs) -> HttpResponse {
    let http_status = args.response.status.to_string();
    let body_bytes = args.response.body.len();
    let reply: Value = serde_json::from_slice(&args.response.body).unwrap_or(Value::Null);
    let result = &reply["result"];
    let error = result
        .get("error")
        .or_else(|| reply.get("error"))
        .map(rpc_error)
        .unwrap_or_default();
    let tx_shape = if result["tx_json"].is_object() {
        "nested"
    } else if result["TransactionType"].is_string() {
        "flat"
    } else {
        "absent"
    };

    // Use the actual normalizer. The update discards the diagnostic envelope
    // and gives these exact evidence bytes to the actual agreement function.
    let mut response = independent_deposit::transform(args);
    let envelope = Envelope {
        http_status,
        body_bytes,
        json_object: reply.is_object(),
        rpc_error: error,
        validated: result["validated"].as_bool(),
        ledger_index: as_u64(&result["ledger_index"]),
        tx_shape: tx_shape.into(),
        evidence: String::from_utf8(response.body).expect("normalized JSON is UTF-8"),
    };
    response.body = serde_json::to_vec(&envelope).expect("serializable XRP-15 diagnostics");
    response
}

async fn read(
    tx_hash: &str,
    url: &'static str,
    used_by_verifier: bool,
    seen: &RefCell<Vec<Read>>,
) -> Result<Vec<u8>, String> {
    let mut request = independent_deposit_request(tx_hash, url);
    request
        .transform
        .as_mut()
        .expect("independent deposit transform")
        .context = CONTEXT.to_vec();
    let max_response_bytes = request.max_response_bytes;
    let result = outcall_read(request, TX_CYCLES).await;
    let mut evidence_summary = Value::Null;
    let unwrapped = match result {
        Err(error) => {
            ic_cdk::println!(
                "XRP-15 deposit_origin {}",
                json!({
                    "origin": url,
                    "used_by_verifier": used_by_verifier,
                    "max_response_bytes": max_response_bytes,
                    "transport_error": error.chars().take(180).collect::<String>(),
                })
            );
            Err(error)
        }
        Ok(body) => {
            let envelope: Envelope = serde_json::from_slice(&body)
                .map_err(|error| format!("invalid XRP-15 diagnostics envelope: {error}"))?;
            evidence_summary =
                serde_json::from_str(&envelope.evidence).expect("normalizer returned JSON");
            ic_cdk::println!(
                "XRP-15 deposit_origin {}",
                json!({
                    "origin": url,
                    "used_by_verifier": used_by_verifier,
                    "max_response_bytes": max_response_bytes,
                    "http_status": envelope.http_status,
                    "body_bytes": envelope.body_bytes,
                    "json_object": envelope.json_object,
                    "rpc_error": envelope.rpc_error,
                    "validated": envelope.validated,
                    "ledger_index": envelope.ledger_index,
                    "tx_shape": envelope.tx_shape,
                    "normalized": evidence_summary.is_object(),
                    "matches_requested_hash": evidence_summary["hash"].as_str().map(|hash| hash.eq_ignore_ascii_case(tx_hash)),
                    "delivered": evidence_summary["delivered"],
                })
            );
            Ok(envelope.evidence.into_bytes())
        }
    };
    seen.borrow_mut().push(Read {
        origin: url,
        used_by_verifier,
        evidence: evidence_summary,
    });
    unwrapped
}

pub(crate) async fn probe(tx_hash: &str) -> XrpTxOutcome {
    let seen = RefCell::new(Vec::new());
    let outcome = independent_deposit::fetch(tx_hash, |url| read(tx_hash, url, true, &seen)).await;

    if seen.borrow().len() == 1 {
        // When the original verifier short-circuits, read the skipped origin
        // once for visibility. Its result never feeds the verifier's verdict.
        let _ = read(tx_hash, independent_deposit::SECOND_URL, false, &seen).await;
    }

    let pair = seen.into_inner();
    let mismatched_fields = match pair.as_slice() {
        [first, second] if first.evidence.is_object() && second.evidence.is_object() => {
            let left = first.evidence.as_object().unwrap();
            let right = second.evidence.as_object().unwrap();
            let keys: std::collections::BTreeSet<_> = left.keys().chain(right.keys()).collect();
            Some(
                keys.into_iter()
                    .filter(|key| left.get(*key) != right.get(*key))
                    .collect::<Vec<_>>(),
            )
        }
        _ => None,
    };
    ic_cdk::println!(
        "XRP-15 deposit_agreement {}",
        json!({
            "verdict": if matches!(outcome, XrpTxOutcome::Validated(_)) { "validated" } else { "pending" },
            "reads_used_by_verifier": pair.iter().filter(|read| read.used_by_verifier).map(|read| read.origin).collect::<Vec<_>>(),
            "mismatched_normalized_fields": mismatched_fields,
        })
    );
    outcome
}
