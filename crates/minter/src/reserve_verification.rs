//! Reserve evidence for the opt-in local verification build.

use ic_cdk::api::management_canister::http_request::{
    CanisterHttpRequestArgument, HttpHeader, HttpMethod, HttpResponse, TransformArgs,
    TransformContext,
};
use serde_json::{json, Value};

use crate::clients::{CustodyBalance, ReserveReadError};
use crate::xrpl::rpc;

// The opt-in reserve build receives both responses from local PocketIC mocks.
const PRIMARY_URL: &str = "https://reserve-primary.invalid/";
const SECONDARY_URL: &str = "https://reserve-c.invalid/";

fn balance_request(url: &str, account: &str, ledger_index: Value) -> CanisterHttpRequestArgument {
    let body = json!({
        "method": "account_info",
        "params": [{ "account": account, "ledger_index": ledger_index, "strict": true }],
    });
    CanisterHttpRequestArgument {
        url: url.to_string(),
        method: HttpMethod::POST,
        body: Some(body.to_string().into_bytes()),
        max_response_bytes: Some(rpc::MAX_READ_BYTES),
        headers: vec![HttpHeader {
            name: "content-type".to_string(),
            value: "application/json".to_string(),
        }],
        transform: Some(TransformContext::from_name(
            "xrp_transform_reserve_balance".to_string(),
            vec![],
        )),
    }
}

/// Keep only the evidence consumed by the verifier. HTTP and RPC failures have
/// a canonical body so different upstream error pages cannot break consensus.
pub(crate) fn transform_balance(args: TransformArgs) -> HttpResponse {
    let reduced = if args.response.status == candid::Nat::from(200u16) {
        reduce_balance(&args.response.body)
    } else {
        Value::Null
    };
    HttpResponse {
        status: candid::Nat::from(200u16),
        headers: vec![],
        body: reduced.to_string().into_bytes(),
    }
}

fn reduce_balance(body: &[u8]) -> Value {
    let Ok(response) = serde_json::from_slice::<Value>(body) else {
        return Value::Null;
    };
    let result = &response["result"];
    if !result.is_object()
        || response.get("error").is_some()
        || result.get("error").is_some()
        || result.get("status").is_some_and(|s| s != "success")
    {
        return Value::Null;
    }
    json!({
        "validated": result.get("validated"),
        "account": result.pointer("/account_data/Account"),
        "ledger_index": result.get("ledger_index"),
        "balance": result.pointer("/account_data/Balance"),
    })
}

fn verify_balance(
    body: &[u8],
    source: &str,
    account: &str,
    primary: Option<CustodyBalance>,
) -> Result<CustodyBalance, ReserveReadError> {
    let unavailable = |detail| {
        ReserveReadError::Unavailable(format!("reserve evidence unavailable ({source}): {detail}"))
    };
    let dispute_detail = |detail| format!("reserve evidence disputed ({source}): {detail}");
    let value: Value = serde_json::from_slice(body).map_err(|_| unavailable("invalid JSON"))?;
    if value.is_null() {
        return Err(unavailable("HTTP or RPC response did not yield an account"));
    }
    if value["validated"].as_bool() != Some(true) {
        return Err(unavailable("account response was not validated"));
    }
    let reported_account = value["account"]
        .as_str()
        .ok_or_else(|| unavailable("missing account identity"))?;
    if reported_account != account {
        return Err(ReserveReadError::Disputed(dispute_detail(
            "account identity differs from the requested account",
        )));
    }
    let ledger_index = value["ledger_index"]
        .as_u64()
        .and_then(|i| u32::try_from(i).ok())
        .filter(|&i| i > 0)
        .ok_or_else(|| unavailable("missing or invalid ledger index"))?;
    let drops = value["balance"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .map(u128::from)
        .ok_or_else(|| unavailable("missing or invalid XRP balance"))?;
    if let Some(primary) = primary {
        if ledger_index != primary.ledger_index {
            let detail = dispute_detail("ledger index differs from the primary ledger");
            return Err(if ledger_index < primary.ledger_index {
                ReserveReadError::Stale(detail)
            } else {
                ReserveReadError::Disputed(detail)
            });
        }
        if drops != primary.drops {
            return Err(ReserveReadError::Disputed(dispute_detail(
                "balance differs from the primary balance",
            )));
        }
    }
    Ok(CustodyBalance {
        drops,
        ledger_index,
    })
}

pub(crate) async fn verified_balance(account: &str) -> Result<CustodyBalance, ReserveReadError> {
    let request = balance_request(PRIMARY_URL, account, json!("validated"));
    let primary = rpc::outcall_read(request, rpc::READ_CYCLES)
        .await
        .map_err(|error| {
            ReserveReadError::Unavailable(format!(
                "reserve evidence unavailable (primary): {error}"
            ))
        })?;
    let primary = verify_balance(&primary, "primary", account, None)?;

    let request = balance_request(SECONDARY_URL, account, json!(primary.ledger_index));
    let secondary = rpc::outcall_read(request, rpc::READ_CYCLES)
        .await
        .map_err(|error| {
            ReserveReadError::Unavailable(format!(
                "reserve evidence unavailable (secondary): {error}"
            ))
        })?;
    verify_balance(&secondary, "secondary", account, Some(primary))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "rCustody";

    fn response() -> Value {
        json!({"result": {
            "validated": true,
            "status": "success",
            "ledger_index": 42,
            "account_data": {"Account": ACCOUNT, "Balance": "12345", "Sequence": 6},
        }})
    }

    fn transform(response: &Value, status: u16) -> HttpResponse {
        transform_balance(TransformArgs {
            response: HttpResponse {
                status: candid::Nat::from(status),
                body: response.to_string().into_bytes(),
                headers: vec![HttpHeader {
                    name: "date".into(),
                    value: "volatile".into(),
                }],
            },
            context: vec![],
        })
    }

    #[test]
    fn testnet_reserve_capture_agrees_and_a_one_drop_change_is_disputed() {
        let capture: Value = serde_json::from_str(include_str!(
            "../../../tools/testnet/reserve/capture-466184.json"
        ))
        .unwrap();
        let account = capture["sample_account"].as_str().unwrap();
        let expected = CustodyBalance {
            drops: capture["expected_balance_drops"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
            ledger_index: u32::try_from(capture["ledger_index"].as_u64().unwrap()).unwrap(),
        };
        let primary = &capture["primary"];
        let secondary = &capture["secondary"];
        let status = |source: &Value| {
            u16::try_from(source["account_info_http_status"].as_u64().unwrap()).unwrap()
        };

        // Cross-check the captured ledger before exercising the index-based verifier.
        for source in [primary, secondary] {
            let header = &source["ledger_result"];
            let account_result = &source["account_info_response"]["result"];
            assert_eq!(header["validated"], json!(true));
            assert_eq!(header["ledger_index"], capture["ledger_index"]);
            assert_eq!(header["ledger_hash"], capture["ledger_hash"]);
            assert_eq!(account_result["ledger_hash"], capture["ledger_hash"]);
        }
        assert_eq!(
            primary["ledger_result"]["account_hash"],
            secondary["ledger_result"]["account_hash"]
        );

        let primary_response = transform(&primary["account_info_response"], status(primary));
        let primary_balance = verify_balance(&primary_response.body, "primary", account, None);
        assert_eq!(primary_balance, Ok(expected));
        let primary_balance = primary_balance.unwrap();

        let mut secondary_body = secondary["account_info_response"].clone();
        let corroborated = transform(&secondary_body, status(secondary));
        assert_eq!(
            verify_balance(
                &corroborated.body,
                "secondary",
                account,
                Some(primary_balance)
            ),
            Ok(expected)
        );

        secondary_body["result"]["account_data"]["Balance"] =
            json!((expected.drops + 1).to_string());
        let disputed = transform(&secondary_body, status(secondary));
        assert_eq!(
            verify_balance(&disputed.body, "secondary", account, Some(primary_balance)),
            Err(ReserveReadError::Disputed(
                "reserve evidence disputed (secondary): balance differs from the primary balance"
                    .to_string()
            ))
        );
    }

    #[test]
    fn matching_validated_balance_survives_transform() {
        let primary = transform(&response(), 200);
        let mut noisy_response = response();
        noisy_response["result"]["account_data"]["Sequence"] = json!(7);
        noisy_response["result"]["load"] = json!(9000);
        let secondary = transform(&noisy_response, 200);
        assert!(secondary.headers.is_empty());
        assert_eq!(primary.body, secondary.body);

        let balance = verify_balance(&primary.body, "primary", ACCOUNT, None).unwrap();
        assert_eq!(
            balance,
            CustodyBalance {
                drops: 12345,
                ledger_index: 42
            }
        );
        assert_eq!(
            verify_balance(&secondary.body, "secondary", ACCOUNT, Some(balance)),
            Ok(balance)
        );
    }

    #[test]
    fn either_source_must_return_validated_evidence_for_the_requested_account() {
        let balance = CustodyBalance {
            drops: 12345,
            ledger_index: 42,
        };
        for (source, primary) in [("primary", None), ("secondary", Some(balance))] {
            for (field, value) in [
                ("/result/validated", json!(false)),
                ("/result/validated", Value::Null),
                ("/result/ledger_index", json!(0)),
                ("/result/ledger_index", json!(u64::from(u32::MAX) + 1)),
                ("/result/account_data/Account", Value::Null),
                ("/result/account_data/Balance", json!("-1")),
                ("/result/account_data/Balance", Value::Null),
            ] {
                let mut invalid = response();
                *invalid.pointer_mut(field).unwrap() = value;
                let reduced = transform(&invalid, 200);
                let error = verify_balance(&reduced.body, source, ACCOUNT, primary).unwrap_err();
                assert!(
                    matches!(error, ReserveReadError::Unavailable(_)),
                    "{field}: {error:?}"
                );
            }

            let mut wrong_account = response();
            wrong_account["result"]["account_data"]["Account"] = json!("rOther");
            let reduced = transform(&wrong_account, 200);
            let error = verify_balance(&reduced.body, source, ACCOUNT, primary).unwrap_err();
            assert!(matches!(error, ReserveReadError::Disputed(_)));

            let mut rpc_error = response();
            rpc_error["result"]["error"] = json!("actNotFound");
            for reduced in [transform(&rpc_error, 200), transform(&response(), 503)] {
                let error = verify_balance(&reduced.body, source, ACCOUNT, primary).unwrap_err();
                assert!(matches!(error, ReserveReadError::Unavailable(_)));
            }
        }
    }

    #[test]
    fn secondary_must_match_the_primary_ledger_and_balance() {
        let primary = Some(CustodyBalance {
            drops: 12345,
            ledger_index: 42,
        });
        for (field, value, detail, stale) in [
            ("/result/ledger_index", json!(41), "ledger index", true),
            ("/result/ledger_index", json!(43), "ledger index", false),
            (
                "/result/account_data/Balance",
                json!("12344"),
                "balance",
                false,
            ),
        ] {
            let mut conflicting = response();
            *conflicting.pointer_mut(field).unwrap() = value;
            let reduced = transform(&conflicting, 200);
            let error = verify_balance(&reduced.body, "secondary", ACCOUNT, primary).unwrap_err();
            if stale {
                assert!(matches!(error, ReserveReadError::Stale(_)));
            } else {
                assert!(matches!(error, ReserveReadError::Disputed(_)));
            }
            assert!(String::from(error)
                .starts_with(&format!("reserve evidence disputed (secondary): {detail}")));
        }
    }
}
