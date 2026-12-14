//! Offline experiments for the proposed independent XRPL evidence checks.
//! The comparison and freshness rules are fixtures, never production routing.

use std::future::Future;
use std::task::{Context, Poll, Waker};

use candid::{Nat, Principal};
use ic_cdk::api::management_canister::http_request::{HttpResponse, TransformArgs};
use serde_json::{json, Value};

use crate::clients::fakes::{FakeLedger, FakeRippled};
use crate::deposit::{process_notify, ProcessOutcome};
use crate::management::{reconcile_once, BREACH_HALT_THRESHOLD};
use crate::state::invariant::ReconcileVerdict;
use crate::state::{self, Config};
use crate::types::{Drops, StorableAccount};
use crate::xrpl::rpc::{
    parse_account_info, parse_deposit_tx, transform_account, transform_tx, XrpTxOutcome,
};

const CUSTODY: &str = "rCustodyFixture";
const TX_HASH: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const OTHER_HASH: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
const PAYMENT_LEDGER: u32 = 9_000_000;
const VALIDATED_TIP: u32 = PAYMENT_LEDGER + 5;
const DELIVERED: Drops = 8_000_000;

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("offline fake must complete without suspending"),
    }
}

fn transform_args(body: &Value) -> TransformArgs {
    TransformArgs {
        response: HttpResponse {
            status: Nat::from(200_u32),
            headers: vec![],
            body: body.to_string().into_bytes(),
        },
        context: vec![],
    }
}

fn setup_deposit() -> (Config, u32) {
    state::reset_for_test();
    let config = Config::default();
    let owner = StorableAccount::new(Principal::from_slice(&[7; 12]), None);
    let tag =
        state::with_registry_mut(|registry| registry.assign_tag(owner, config.max_tags_per_owner))
            .unwrap();
    (config, tag)
}

#[derive(Clone)]
struct TxReading {
    body: Value,
    validated_tip: u32,
}

impl TxReading {
    fn payment(tag: u32) -> Self {
        Self {
            body: json!({
                "result": {
                    "hash": TX_HASH,
                    "ledger_hash": "fixture-payment-ledger",
                    "ledger_index": PAYMENT_LEDGER,
                    "validated": true,
                    "TransactionType": "Payment",
                    "Account": "rSenderFixture",
                    "Destination": CUSTODY,
                    "DestinationTag": tag,
                    "Amount": "10000000",
                    "meta": {
                        "TransactionResult": "tesSUCCESS",
                        "delivered_amount": DELIVERED.to_string(),
                    },
                },
            }),
            validated_tip: VALIDATED_TIP,
        }
    }

    fn with_field(mut self, pointer: &str, value: Value) -> Self {
        *self.body.pointer_mut(pointer).unwrap() = value;
        self
    }

    fn parse(&self) -> Result<XrpTxOutcome, String> {
        parse_deposit_tx(&transform_tx(transform_args(&self.body)).body)
    }
}

#[derive(Debug)]
enum Comparison {
    Agreed(XrpTxOutcome),
    Disputed,
    Stale,
    Unavailable,
}

impl Comparison {
    fn label(&self) -> &'static str {
        match self {
            Self::Agreed(_) => "agreed",
            Self::Disputed => "disputed",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
        }
    }

    fn into_notify_input(self) -> XrpTxOutcome {
        match self {
            Self::Agreed(outcome) => outcome,
            // Exercise the production pending path so later rechecking is possible.
            Self::Disputed | Self::Stale | Self::Unavailable => XrpTxOutcome::Pending,
        }
    }
}

fn compare(first: &TxReading, second: Option<&TxReading>) -> Comparison {
    let Some(second) = second else {
        return Comparison::Unavailable;
    };
    // The fixture supplies a reference tip. This compares source freshness,
    // leaving valid historical deposits eligible for verification.
    if first.validated_tip < VALIDATED_TIP || second.validated_tip < VALIDATED_TIP {
        return Comparison::Stale;
    }

    let (Ok(first_tx), Ok(second_tx)) = (first.parse(), second.parse()) else {
        return Comparison::Unavailable;
    };
    let ledger_hash = first
        .body
        .pointer("/result/ledger_hash")
        .and_then(Value::as_str);
    if first.body.pointer("/result/hash").and_then(Value::as_str) != Some(TX_HASH)
        || second.body.pointer("/result/hash").and_then(Value::as_str) != Some(TX_HASH)
        || ledger_hash.is_none()
        || ledger_hash
            != second
                .body
                .pointer("/result/ledger_hash")
                .and_then(Value::as_str)
        || first_tx != second_tx
    {
        return Comparison::Disputed;
    }
    Comparison::Agreed(first_tx)
}

fn notify(rpc: &FakeRippled, ledger: &FakeLedger, config: &Config, now: u64) -> ProcessOutcome {
    ready(process_notify(rpc, ledger, TX_HASH, now, CUSTODY, config)).unwrap()
}

fn minted_drops(outcome: &ProcessOutcome) -> Option<Drops> {
    match outcome {
        ProcessOutcome::Minted { drops, .. } => Some(*drops),
        _ => None,
    }
}

#[test]
fn xrp_05_compares_source_agreement_and_single_source_credit() {
    let mut credited = 0;
    let mut valid_delays = 0;
    let mut incorrect_credits = 0;
    let mut single_source_incorrect_credits = 0;
    for (case, comparison_label, actual_delivery) in [
        ("matching eligible", "agreed", Some(DELIVERED)),
        ("unvalidated", "disputed", Some(DELIVERED)),
        ("wrong destination", "disputed", Some(DELIVERED)),
        ("wrong tag", "disputed", Some(DELIVERED)),
        ("wrong delivered amount", "disputed", Some(DELIVERED)),
        ("other transaction", "disputed", Some(DELIVERED)),
        ("other ledger index", "disputed", Some(DELIVERED)),
        ("other ledger hash", "disputed", Some(DELIVERED)),
        ("stale source", "stale", Some(DELIVERED)),
        ("source unavailable", "unavailable", Some(DELIVERED)),
        ("matching ineligible", "agreed", None),
    ] {
        let (config, tag) = setup_deposit();
        let good = TxReading::payment(tag);
        let second = match case {
            "unvalidated" => Some(good.clone().with_field("/result/validated", json!(false))),
            "wrong destination" | "matching ineligible" => Some(
                good.clone()
                    .with_field("/result/Destination", json!("rOtherFixture")),
            ),
            "wrong tag" => Some(good.clone().with_field("/result/DestinationTag", json!(0))),
            "wrong delivered amount" => Some(
                good.clone()
                    .with_field("/result/meta/delivered_amount", json!("9000000")),
            ),
            "other transaction" => Some(good.clone().with_field("/result/hash", json!(OTHER_HASH))),
            "other ledger index" => Some(
                good.clone()
                    .with_field("/result/ledger_index", json!(PAYMENT_LEDGER + 1)),
            ),
            "other ledger hash" => Some(
                good.clone()
                    .with_field("/result/ledger_hash", json!("fixture-other-ledger")),
            ),
            "stale source" => Some(TxReading {
                validated_tip: VALIDATED_TIP - 1,
                ..good.clone()
            }),
            "source unavailable" => None,
            "matching eligible" => Some(good.clone()),
            _ => unreachable!("unexpected case {case}"),
        };
        let first = if case == "matching ineligible" {
            second.as_ref().unwrap()
        } else {
            &good
        };

        let comparison = compare(first, second.as_ref());
        assert_eq!(comparison.label(), comparison_label, "{case}");
        let rpc = FakeRippled::with_deposit_tx(comparison.into_notify_input());
        let ledger = FakeLedger::default();
        let outcome = notify(&rpc, &ledger, &config, 1_000);
        let minted = minted_drops(&outcome);
        let wrong_identity = matches!(
            case,
            "other transaction" | "other ledger index" | "other ledger hash"
        );
        credited += u32::from(minted.is_some());
        valid_delays += u32::from(actual_delivery.is_some() && outcome == ProcessOutcome::Pending);
        incorrect_credits +=
            u32::from(minted.is_some() && (minted != actual_delivery || wrong_identity));
        match case {
            "matching eligible" => assert_eq!(minted, Some(DELIVERED)),
            "matching ineligible" => assert!(matches!(outcome, ProcessOutcome::Rejected { .. })),
            _ => assert_eq!(outcome, ProcessOutcome::Pending, "{case}"),
        }
        assert_eq!(ledger.mint_count(), u64::from(minted.is_some()), "{case}");
        assert_eq!(ledger.supply(), minted.unwrap_or(0), "{case}");

        // Replay the second source alone through the current transform and driver.
        let single_source = second.as_ref().and_then(|reading| {
            let (config, _) = setup_deposit();
            let rpc = FakeRippled::with_deposit_tx(reading.parse().unwrap());
            let ledger = FakeLedger::default();
            let outcome = notify(&rpc, &ledger, &config, 1_000);
            minted_drops(&outcome)
        });
        // Even an otherwise correct amount must not mint for the wrong tx/ledger.
        single_source_incorrect_credits += u32::from(
            single_source.is_some() && (single_source != actual_delivery || wrong_identity),
        );
        println!(
            "{case}: {comparison_label}; two-source mint={minted:?}; single-source mint={single_source:?}"
        );
    }
    assert_eq!(credited, 1);
    assert_eq!(valid_delays, 9);
    assert_eq!(incorrect_credits, 0);
    assert_eq!(single_source_incorrect_credits, 4);
}

#[test]
fn xrp_05_rechecking_delayed_evidence_mints_once() {
    let (config, tag) = setup_deposit();
    let payment = TxReading::payment(tag);
    let ledger = FakeLedger::default();
    let rpc = FakeRippled::with_deposit_tx(compare(&payment, None).into_notify_input());

    assert_eq!(
        notify(&rpc, &ledger, &config, 1_000),
        ProcessOutcome::Pending
    );
    assert_eq!(
        (ledger.mint_count(), ledger.supply(), state::event_count()),
        (0, 0, 0)
    );

    *rpc.deposit_tx.borrow_mut() = Ok(compare(&payment, Some(&payment)).into_notify_input());
    let minted = notify(&rpc, &ledger, &config, 2_000);
    assert_eq!(minted_drops(&minted), Some(DELIVERED));

    // A duplicate must return the original mint without another RPC or mint.
    *rpc.deposit_tx.borrow_mut() = Err("duplicate unexpectedly looked up XRPL".into());
    assert_eq!(notify(&rpc, &ledger, &config, 3_000), minted);
    assert_eq!(
        (ledger.mint_count(), ledger.supply(), state::event_count()),
        (1, DELIVERED, 1)
    );
    assert_eq!(state::tallies().derived_supply(), DELIVERED);
    println!("retry trace: unavailable -> pending -> {DELIVERED} drops minted -> original block; 1 mint call, 1 event");
}

#[test]
fn xrp_06_reconciles_independent_custody_evidence_and_preserves_halt() {
    use ReconcileVerdict::{Ok as Balanced, UnderBacked, UnexplainedSurplus};

    let (config, tag) = setup_deposit();
    let payment = TxReading::payment(tag);
    let deposit_rpc =
        FakeRippled::with_deposit_tx(compare(&payment, Some(&payment)).into_notify_input());
    let ledger = FakeLedger::default();
    let minted = notify(&deposit_rpc, &ledger, &config, 1_000);
    assert_eq!(minted_drops(&minted), Some(DELIVERED));
    assert_eq!(state::event_count(), 1);

    // Only the account_info result changes. The same ledger and deposit tally
    // supply the liability side of every production reconcile cycle.
    let custody_rpc = FakeRippled::new();
    let adequate = config.operator_capital_drops + DELIVERED;
    let delta = config.reconcile_tolerance_drops + 100;
    let short = adequate - delta;
    let surplus = adequate + delta;
    let unavailable = "independent custody source unavailable";
    let stale = "reconcile skipped: validated ledger index regressed";
    let halt_reason = format!(
        "auto-halt: under-backed by {delta} drops ({BREACH_HALT_THRESHOLD} consecutive cycles)"
    );
    println!("reserve baseline: {DELIVERED} drops minted; custody obligation={adequate} drops");

    for (case, reading, expected, breaches, halted) in [
        (
            "adequate",
            Some((adequate, VALIDATED_TIP)),
            Ok(Balanced),
            0,
            false,
        ),
        ("unavailable", None, Err(unavailable), 0, false),
        (
            "stale",
            Some((short, VALIDATED_TIP - 1)),
            Err(stale),
            0,
            false,
        ),
        (
            "first shortfall",
            Some((short, VALIDATED_TIP + 1)),
            Ok(UnderBacked { shortfall: delta }),
            1,
            false,
        ),
        (
            "unavailable during breach",
            None,
            Err(unavailable),
            1,
            false,
        ),
        (
            "stale during breach",
            Some((adequate, VALIDATED_TIP)),
            Err(stale),
            1,
            false,
        ),
        (
            "surplus",
            Some((surplus, VALIDATED_TIP + 2)),
            Ok(UnexplainedSurplus { surplus: delta }),
            1,
            false,
        ),
        (
            "persistent shortfall",
            Some((short, VALIDATED_TIP + 3)),
            Ok(UnderBacked { shortfall: delta }),
            BREACH_HALT_THRESHOLD,
            true,
        ),
        (
            "adequate after halt",
            Some((adequate, VALIDATED_TIP + 4)),
            Ok(Balanced),
            0,
            true,
        ),
    ] {
        *custody_rpc.account.borrow_mut() = match reading {
            Some((balance, ledger_index)) => {
                let body = json!({
                    "result": {
                        "validated": true,
                        "ledger_index": ledger_index,
                        "account_data": { "Sequence": 1, "Balance": balance.to_string() },
                    },
                });
                Ok(
                    parse_account_info(&transform_account(transform_args(&body)).body)
                        .expect("valid synthetic account_info response"),
                )
            }
            None => Err(unavailable.into()),
        };
        let verdict = ready(reconcile_once(&custody_rpc, &ledger, &config, CUSTODY));
        let runtime = state::runtime();
        // "Unknown" is the experiment's label for these skipped cycles. The
        // production driver returns the underlying error and applies no verdict.
        let observed = match &verdict {
            Ok(verdict) => format!("{verdict:?}"),
            Err(error) => format!("unknown ({error})"),
        };
        println!(
            "{case}: account_info (drops, ledger)={reading:?}; {observed}; breaches={}; halted={}",
            runtime.consecutive_breaches, runtime.halted,
        );
        assert_eq!(verdict, expected.map_err(str::to_owned), "{case}");
        assert_eq!(runtime.consecutive_breaches, breaches, "{case}");
        assert_eq!(runtime.halted, halted, "{case}");
        assert_eq!(
            runtime.halt_reason.as_deref(),
            halted.then_some(halt_reason.as_str()),
            "{case}"
        );
        assert_eq!(state::event_count(), 1 + u64::from(halted), "{case}");
        assert_eq!(crate::require_not_halted().is_err(), halted, "{case}");
        assert_eq!(ledger.mint_count(), 1, "{case}");
        assert_eq!(ledger.supply(), DELIVERED, "{case}");
        assert_eq!(state::tallies().derived_supply(), DELIVERED, "{case}");
    }
}

#[cfg(feature = "independent-verification")]
mod xrp_07 {
    use super::*;
    use crate::types::TxHash;
    use crate::xrpl::rpc::independent_deposit::{fetch, TRANSFORM_CONTEXT};

    const VERIFIED_CUSTODY: &str = "rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo";
    const SENDER: &str = "rLUEXYuLiQptky37CqLcm9USQpPiz5rkpD";

    fn deposit(tag: u32) -> Value {
        let mut tx = TxReading::payment(tag)
            .with_field("/result/Account", json!(SENDER))
            .with_field("/result/Destination", json!(VERIFIED_CUSTODY))
            .body;
        tx["result"].as_object_mut().unwrap().remove("ledger_hash");
        tx
    }

    fn response(body: &Value) -> Vec<u8> {
        let mut args = transform_args(body);
        args.context = TRANSFORM_CONTEXT.to_vec();
        transform_tx(args).body
    }

    fn verify(first: &Value, second: Option<&Value>) -> XrpTxOutcome {
        let mut calls = Vec::new();
        let outcome = ready(fetch(TX_HASH, |url| {
            calls.push(url);
            let reading = match url {
                "https://deposit-a.invalid/" => Some(first),
                "https://deposit-b.invalid/" => second,
                other => panic!("unexpected source: {other}"),
            };
            std::future::ready(
                reading
                    .map(response)
                    .ok_or_else(|| "outcall rejected".into()),
            )
        }));
        assert_eq!(calls.first().copied(), Some("https://deposit-a.invalid/"));
        if calls.len() > 1 {
            assert_eq!(
                calls,
                ["https://deposit-a.invalid/", "https://deposit-b.invalid/"]
            );
        }
        outcome
    }

    fn notify_verified(
        rpc: &FakeRippled,
        ledger: &FakeLedger,
        config: &Config,
        now: u64,
    ) -> ProcessOutcome {
        ready(process_notify(
            rpc,
            ledger,
            TX_HASH,
            now,
            VERIFIED_CUSTODY,
            config,
        ))
        .unwrap()
    }

    #[test]
    fn agrees_on_validated_v1_and_v2_and_credits_actual_delivery() {
        let (config, tag) = setup_deposit();
        let first = deposit(tag);
        let second = json!({
            "result": {
                "hash": TX_HASH.to_ascii_lowercase(),
                "ledger_index": PAYMENT_LEDGER,
                "validated": true,
                "tx_json": {
                    "TransactionType": "Payment",
                    "Account": SENDER,
                    "Destination": VERIFIED_CUSTODY,
                    "DestinationTag": tag,
                    "DeliverMax": "12000000",
                },
                "meta": {
                    "TransactionResult": "tesSUCCESS",
                    "delivered_amount": DELIVERED,
                },
            },
        });
        let ledger = FakeLedger::default();
        let rpc = FakeRippled::with_deposit_tx(verify(&first, Some(&second)));
        let outcome = notify_verified(&rpc, &ledger, &config, 1_000);
        assert_eq!(minted_drops(&outcome), Some(DELIVERED));
        assert_eq!((ledger.mint_count(), ledger.supply()), (1, DELIVERED));
    }

    #[test]
    fn disputes_and_malformed_evidence_remain_retryable() {
        let (config, tag) = setup_deposit();
        let first = deposit(tag);
        let ledger = FakeLedger::default();
        let rpc = FakeRippled::new();
        let hash = TxHash::normalized(TX_HASH);
        for (pointer, value) in [
            ("/result/validated", json!(false)),
            ("/result/hash", json!(OTHER_HASH)),
            ("/result/hash", Value::Null),
            ("/result/ledger_index", json!(PAYMENT_LEDGER + 1)),
            (
                "/result/ledger_index",
                json!(u64::from(PAYMENT_LEDGER) + (1_u64 << 32)),
            ),
            ("/result/Account", json!(VERIFIED_CUSTODY)),
            ("/result/Account", Value::Null),
            ("/result/Destination", json!(SENDER)),
            ("/result/DestinationTag", json!(tag + 1)),
            (
                "/result/DestinationTag",
                json!(u64::from(tag) + (1_u64 << 32)),
            ),
            ("/result/TransactionType", json!("AccountSet")),
            ("/result/meta/TransactionResult", json!("tecPATH_DRY")),
            ("/result/meta/delivered_amount", json!("9000000")),
            ("/result/meta/delivered_amount", json!("unavailable")),
            ("/result/meta/delivered_amount", Value::Null),
        ] {
            let mut second = first.clone();
            *second.pointer_mut(pointer).unwrap() = value;
            *rpc.deposit_tx.borrow_mut() = Ok(verify(&first, Some(&second)));
            assert_eq!(
                notify_verified(&rpc, &ledger, &config, 1_000),
                ProcessOutcome::Pending,
                "{pointer}"
            );
            assert!(state::get_deposit(&hash).is_none(), "{pointer}");
        }
        let mut wrong_hash = first.clone();
        wrong_hash["result"]["hash"] = json!(OTHER_HASH);
        assert_eq!(
            verify(&wrong_hash, Some(&wrong_hash)),
            XrpTxOutcome::Pending
        );
        assert_eq!(
            (ledger.mint_count(), ledger.supply(), state::event_count()),
            (0, 0, 0)
        );
    }

    #[test]
    fn missing_response_stays_pending_then_retries_and_deduplicates() {
        let (config, tag) = setup_deposit();
        let first = deposit(tag);
        let ledger = FakeLedger::default();
        let rpc = FakeRippled::with_deposit_tx(verify(&first, None));
        assert_eq!(
            notify_verified(&rpc, &ledger, &config, 1_000),
            ProcessOutcome::Pending
        );
        assert_eq!(
            (ledger.mint_count(), ledger.supply(), state::event_count()),
            (0, 0, 0)
        );

        let missing = json!({ "result": { "error": "txnNotFound" } });
        *rpc.deposit_tx.borrow_mut() = Ok(verify(&first, Some(&missing)));
        assert_eq!(
            notify_verified(&rpc, &ledger, &config, 2_000),
            ProcessOutcome::Pending
        );

        *rpc.deposit_tx.borrow_mut() = Ok(verify(&first, Some(&first)));
        let credited = notify_verified(&rpc, &ledger, &config, 3_000);
        assert_eq!(minted_drops(&credited), Some(DELIVERED));
        *rpc.deposit_tx.borrow_mut() = Err("duplicate unexpectedly looked up XRPL".into());
        assert_eq!(notify_verified(&rpc, &ledger, &config, 4_000), credited);
        assert_eq!(
            (ledger.mint_count(), ledger.supply(), state::event_count()),
            (1, DELIVERED, 1)
        );
    }
}
