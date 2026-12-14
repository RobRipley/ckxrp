mod caller_limit;
mod reserve_replay;
mod snapshot;

use crate::accounting::ledger_transactions;
use crate::common::{
    no_args, DepositInfo, ExpectedRpc, Fixture, NotifyResult, LEDGER_INDEX, OPERATOR_CAPITAL,
    SEQUENCE,
};
use candid::{encode_one, Nat, Principal};
use icrc_ledger_types::icrc1::account::Account;
use serde_json::{json, Value};
use xrpl_core::classic_address_from_account_id;

const DEPOSIT_A: &str = "https://deposit-a.invalid/";
const DEPOSIT_B: &str = "https://deposit-b.invalid/";
pub(super) const RESERVE_PRIMARY: &str = "https://reserve-primary.invalid/";
const RESERVE_C: &str = "https://reserve-c.invalid/";
const REQUESTED: u64 = 10_000_000;
pub(super) const DELIVERED: u64 = 8_000_000;
const ADEQUATE: u64 = OPERATOR_CAPITAL + DELIVERED;
const SHORTFALL: u64 = 120;
const SHORT: u64 = ADEQUATE - SHORTFALL;

#[test]
fn xrp09_agreed_deposit_credits_delivered_once() {
    let f = Fixture::install();
    let deposit = f.deposit_info();
    let hash = "a1".repeat(32);
    assert_deposit_supply(&f, 0, 0);
    assert_mints_once(&f, &deposit, &hash, 0, DELIVERED);
}

#[test]
fn xrp09_disputed_or_unavailable_deposit_can_retry() {
    let f = Fixture::install();
    let deposit = f.deposit_info();

    // Fresh hashes let each unavailable/disputed result demonstrate its own
    // immediate retry and terminal deduplication against the stock ledger.
    for (prior_mints, case) in [
        "amount dispute",
        "wrong hash",
        "ledger dispute",
        "source outage",
    ]
    .into_iter()
    .enumerate()
    {
        let hash = format!("{:064X}", prior_mints + 2);
        let mut response = payment(&deposit, &hash, true);
        let status = match case {
            "amount dispute" => {
                response["result"]["meta"]["delivered_amount"] =
                    json!((DELIVERED - 10).to_string());
                200
            }
            "wrong hash" => {
                response["result"]["hash"] = json!("f1".repeat(32));
                200
            }
            "ledger dispute" => {
                response["result"]["ledger_index"] = json!(LEDGER_INDEX + 1);
                200
            }
            "source outage" => {
                response = unavailable();
                503
            }
            _ => unreachable!(),
        };
        let before = f.minter_info();
        let result = notify_from_both(&f, f.user, &deposit, &hash, status, &response);
        assert_eq!(
            result,
            Ok(NotifyResult::Pending),
            "{case}: deposit must remain retryable"
        );
        assert_eq!(f.minter_info(), before, "{case}: no terminal event");
        assert_deposit_supply(&f, prior_mints as u64 * DELIVERED, prior_mints as u64);
        println!("deposit {case}: {result:?}, zero new credit");
        assert_mints_once(
            &f,
            &deposit,
            &hash,
            prior_mints,
            (prior_mints as u64 + 1) * DELIVERED,
        );
    }
}

#[test]
fn xrp09_reserve_requires_matching_validated_observations() {
    let f = Fixture::install();
    let deposit = f.deposit_info();
    assert_mints_once(&f, &deposit, &"a3".repeat(32), 0, DELIVERED);

    let mut index = LEDGER_INDEX;
    let agree = |index, balance| balance_response(&deposit, index, balance);
    assert_eq!(
        reconcile(&f, &deposit, index, ADEQUATE, 200, &agree(index, ADEQUATE)).unwrap(),
        "Ok"
    );
    assert_reserve_status(&f, 0, false, 1);

    // A primary report of shortfall cannot change breach state without matching
    // evidence from the reserve URL pinned to this primary ledger.
    for case in [
        "balance dispute",
        "source outage",
        "wrong account",
        "unvalidated",
        "stale index",
    ] {
        index += 1;
        let mut response = agree(index, SHORT);
        let (status, expected_error) = match case {
            "balance dispute" => {
                response = agree(index, ADEQUATE);
                (200, "disputed (secondary): balance")
            }
            "source outage" => {
                response = unavailable();
                (503, "unavailable (secondary): HTTP or RPC")
            }
            "wrong account" => {
                response["result"]["account_data"]["Account"] =
                    json!(classic_address_from_account_id(&[0x31; 20]));
                (200, "disputed (secondary): account identity")
            }
            "unvalidated" => {
                response["result"]["validated"] = json!(false);
                (
                    200,
                    "unavailable (secondary): account response was not validated",
                )
            }
            "stale index" => {
                response["result"]["ledger_index"] = json!(index - 1);
                (200, "disputed (secondary): ledger index")
            }
            _ => unreachable!(),
        };
        assert_unknown(
            case,
            expected_error,
            reconcile(&f, &deposit, index, SHORT, status, &response),
        );
        assert_reserve_status(&f, 0, false, 1);
    }

    index += 1;
    let underbacked = format!("UnderBacked {{ shortfall: {SHORTFALL} }}");
    assert_eq!(
        reconcile(&f, &deposit, index, SHORT, 200, &agree(index, SHORT)).unwrap(),
        underbacked
    );
    assert_reserve_status(&f, 1, false, 1);

    index += 1;
    assert_unknown(
        "source outage after a confirmed breach",
        "unavailable (secondary): HTTP or RPC",
        reconcile(&f, &deposit, index, SHORT, 503, &unavailable()),
    );
    assert_reserve_status(&f, 1, false, 1);

    index += 1;
    assert_eq!(
        reconcile(&f, &deposit, index, SHORT, 200, &agree(index, SHORT)).unwrap(),
        underbacked
    );
    assert_reserve_status(&f, 2, true, 2);
    assert!(f
        .minter_info()
        .halt_reason
        .unwrap()
        .contains(&format!("under-backed by {SHORTFALL} drops")));
    ledger_transactions(&f, 1);
}

fn assert_mints_once(
    f: &Fixture,
    deposit: &DepositInfo,
    hash: &str,
    ledger_block: usize,
    expected_supply: u64,
) {
    let expected = NotifyResult::Minted {
        block: ledger_block as u64,
        drops: Nat::from(DELIVERED),
    };
    assert_eq!(
        notify_from_both(f, f.user, deposit, hash, 200, &payment(deposit, hash, true)).unwrap(),
        expected
    );
    assert_deposit_supply(f, expected_supply, (ledger_block + 1) as u64);
    let transactions = ledger_transactions(f, ledger_block + 1);
    let mint = transactions[ledger_block]
        .mint
        .as_ref()
        .expect("deposit mint");
    assert_eq!(mint.amount, Nat::from(DELIVERED));
    assert_eq!(mint.to, Account::from(f.user));

    // A normalized retry returns the original block, with no further XRP reads.
    let repeat = f.update::<Result<NotifyResult, String>>(
        f.minter,
        f.user,
        "notify_deposit",
        encode_one(hash.to_lowercase()).unwrap(),
        &[],
    );
    assert_eq!(repeat.unwrap(), expected);
    assert_eq!(ledger_transactions(f, ledger_block + 1), transactions);
    assert_deposit_supply(f, expected_supply, (ledger_block + 1) as u64);
    println!("agreed deposit block {ledger_block}: credited {DELIVERED} once, total supply {expected_supply}");
}

fn assert_deposit_supply(f: &Fixture, supply: u64, mints: u64) {
    assert_eq!(f.balance(f.user), Nat::from(supply));
    assert_eq!(f.balance(f.minter), Nat::from(0u64));
    assert_eq!(f.supply(), Nat::from(supply));
    let info = f.minter_info();
    assert_eq!(info.derived_supply, Nat::from(supply));
    assert_eq!(info.quarantined_drops, Nat::from(0u64));
    assert_eq!(info.event_count, mints);
}

pub(super) fn notify_from_both(
    f: &Fixture,
    caller: Principal,
    deposit: &DepositInfo,
    hash: &str,
    status_b: u16,
    response_b: &Value,
) -> Result<NotifyResult, String> {
    notify_with_pair(
        f,
        caller,
        hash,
        &payment(deposit, hash, false),
        status_b,
        response_b,
    )
}

pub(super) fn notify_with_pair(
    f: &Fixture,
    caller: Principal,
    hash: &str,
    response_a: &Value,
    status_b: u16,
    response_b: &Value,
) -> Result<NotifyResult, String> {
    let verify_params = |params: &Value| {
        assert_eq!(params["transaction"], hash.to_ascii_uppercase());
        assert_eq!(params["binary"], false);
    };
    f.update_with_independent_sources(
        f.minter,
        caller,
        "notify_deposit",
        encode_one(hash).unwrap(),
        &[
            ExpectedRpc {
                url: DEPOSIT_A,
                method: "tx",
                status: 200,
                respond: &|params| {
                    verify_params(params);
                    response_a.clone()
                },
            },
            ExpectedRpc {
                url: DEPOSIT_B,
                method: "tx",
                status: status_b,
                respond: &|params| {
                    verify_params(params);
                    response_b.clone()
                },
            },
        ],
    )
}

pub(super) fn payment(deposit: &DepositInfo, hash: &str, nested: bool) -> Value {
    let fields = json!({
        "TransactionType": "Payment",
        "Account": classic_address_from_account_id(&[0x56; 20]),
        "Destination": deposit.custody_address,
        "DestinationTag": deposit.destination_tag,
        "Flags": 0x0002_0000u32,
        "Amount": REQUESTED.to_string(),
    });
    // Both API shapes carry the transaction hash and ledger index in result.
    // Only the payment fields move into tx_json in API v2.
    let mut result = json!({
        "hash": hash,
        "validated": true,
        "ledger_index": LEDGER_INDEX,
        "meta": {
            "TransactionResult": "tesSUCCESS",
            "delivered_amount": DELIVERED.to_string(),
        },
    });
    if nested {
        result["tx_json"] = fields;
    } else {
        result
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
    }
    json!({"result": result})
}

fn reconcile(
    f: &Fixture,
    deposit: &DepositInfo,
    index: u32,
    primary_balance: u64,
    reserve_status: u16,
    reserve_response: &Value,
) -> Result<String, String> {
    force_reconcile(
        f,
        deposit,
        index,
        &balance_response(deposit, index, primary_balance),
        reserve_status,
        reserve_response,
    )
}

fn force_reconcile(
    f: &Fixture,
    deposit: &DepositInfo,
    index: u32,
    primary: &Value,
    reserve_status: u16,
    reserve: &Value,
) -> Result<String, String> {
    let verdict = with_reserve_outcalls(
        deposit,
        index,
        primary,
        reserve_status,
        reserve,
        |outcalls| {
            f.update(
                f.minter,
                f.governance,
                "force_reconcile",
                no_args(),
                outcalls,
            )
        },
    );
    println!("reserve at {index}: {verdict:?}");
    verdict
}

fn with_reserve_outcalls<T>(
    deposit: &DepositInfo,
    index: u32,
    primary: &Value,
    reserve_status: u16,
    reserve: &Value,
    run: impl FnOnce(&[ExpectedRpc<'_>]) -> T,
) -> T {
    run(&[
        ExpectedRpc {
            url: RESERVE_PRIMARY,
            method: "account_info",
            status: 200,
            respond: &|params| {
                assert_eq!(
                    params,
                    &json!({"account":deposit.custody_address,"ledger_index":"validated","strict":true})
                );
                primary.clone()
            },
        },
        ExpectedRpc {
            url: RESERVE_C,
            method: "account_info",
            status: reserve_status,
            respond: &|params| {
                assert_eq!(params["account"], deposit.custody_address);
                assert_eq!(params["strict"], true);
                assert_eq!(
                    params["ledger_index"], index,
                    "reserve read must pin the primary ledger"
                );
                reserve.clone()
            },
        },
    ])
}

fn balance_response(deposit: &DepositInfo, index: u32, balance: u64) -> Value {
    json!({"result": {
        "validated": true,
        "ledger_index": index,
        "account_data": {
            "Account": deposit.custody_address,
            "Balance": balance.to_string(),
            "Sequence": SEQUENCE,
        },
    }})
}

fn unavailable() -> Value {
    json!({"result": {"error": "tooBusy"}})
}

fn assert_unknown(case: &str, expected_error: &str, result: Result<String, String>) {
    let error = result.unwrap_err();
    assert!(
        error.starts_with(&format!("reserve evidence {expected_error}")),
        "{case}: expected {expected_error}, got {error}"
    );
}

fn assert_reserve_status(f: &Fixture, breaches: u32, halted: bool, events: u64) {
    let info = f.minter_info();
    assert_eq!(
        info.consecutive_breaches, breaches,
        "confirmed breach count"
    );
    assert_eq!(info.halted, halted, "halt state");
    assert_eq!(info.event_count, events, "audit events");
    assert_eq!(f.supply(), Nat::from(DELIVERED));
    assert_eq!(f.balance(f.user), Nat::from(DELIVERED));
}
