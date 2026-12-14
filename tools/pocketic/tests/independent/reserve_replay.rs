use super::{
    force_reconcile, reconcile, with_reserve_outcalls, DepositInfo, Fixture, OPERATOR_CAPITAL,
};
use candid::Nat;
use serde_json::{json, Value};
use std::time::Duration;

const CAPTURED_INDEX: u32 = 466_184;
const CAPTURED_BALANCE: u64 = 184_927_982;
const VALIDATED_LEDGER_REGRESSED: &str = "reconcile skipped: validated ledger index regressed";
const BALANCE_DISPUTE: &str =
    "reserve evidence disputed (secondary): balance differs from the primary balance";
// The minter's production default reconcile interval.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(300);

struct CapturedReserve {
    primary: Value,
    secondary: Value,
}

impl CapturedReserve {
    fn for_account(custody_address: &str) -> Self {
        let capture: Value =
            serde_json::from_str(include_str!("../../../testnet/reserve/capture-466184.json"))
                .expect("XRP-11 Testnet capture");
        assert_eq!(capture["network"], "XRPL Testnet");
        assert_eq!(capture["ledger_index"], CAPTURED_INDEX);
        assert_eq!(
            capture["expected_balance_drops"],
            CAPTURED_BALANCE.to_string()
        );
        assert_eq!(capture["primary"]["operator"], "Ripple");
        assert_eq!(capture["secondary"]["operator"], "Honeycluster");
        assert_eq!(capture["secondary"]["ledger_request_index"], CAPTURED_INDEX);
        let expected_hash = capture["ledger_hash"]
            .as_str()
            .expect("captured ledger hash");
        let expected_account = capture["sample_account"]
            .as_str()
            .expect("captured account");
        let expected_state_hash = capture["primary"]["ledger_result"]["account_hash"]
            .as_str()
            .expect("captured account state hash");

        let local_response = |source: &Value| {
            let header = &source["ledger_result"];
            assert_eq!(header["validated"], true);
            assert_eq!(header["ledger_index"], CAPTURED_INDEX);
            assert_eq!(header["ledger_hash"], expected_hash);
            assert_eq!(header["account_hash"], expected_state_hash);
            assert_eq!(source["account_info_http_status"], 200);

            let mut response = source["account_info_response"].clone();
            let result = &mut response["result"];
            assert_eq!(result["validated"], true);
            assert_eq!(result["ledger_index"], CAPTURED_INDEX);
            assert_eq!(result["ledger_hash"], expected_hash);
            assert_eq!(result["account_data"]["Account"], expected_account);
            assert_eq!(
                result["account_data"]["Balance"],
                CAPTURED_BALANCE.to_string()
            );

            // The replica derives its own custody address with a local Schnorr
            // key. Keep every other field of the captured account_info body.
            result["account_data"]["Account"] = json!(custody_address);
            response
        };

        Self {
            primary: local_response(&capture["primary"]),
            secondary: local_response(&capture["secondary"]),
        }
    }

    fn one_drop_disagreement(&self) -> Value {
        let mut response = self.secondary.clone();
        response["result"]["account_data"]["Balance"] = json!((CAPTURED_BALANCE + 1).to_string());
        response
    }
}

#[test]
fn xrp11_force_reconcile_replays_agreement_and_refuses_one_drop_dispute() {
    let f = Fixture::install();
    let deposit = f.deposit_info();
    let capture = CapturedReserve::for_account(&deposit.custody_address);
    let before = f.minter_info();
    assert_eq!(f.supply(), Nat::from(0u64));

    let dispute = force_reconcile(
        &f,
        &deposit,
        CAPTURED_INDEX,
        &capture.primary,
        200,
        &capture.one_drop_disagreement(),
    );
    assert_eq!(dispute, Err(BALANCE_DISPUTE.to_string()));
    assert_eq!(f.minter_info(), before);

    let agreement = force_reconcile(
        &f,
        &deposit,
        CAPTURED_INDEX,
        &capture.primary,
        200,
        &capture.secondary,
    );
    assert_eq!(
        agreement.unwrap(),
        format!(
            "UnexplainedSurplus {{ surplus: {} }}",
            CAPTURED_BALANCE - OPERATOR_CAPITAL
        )
    );
    assert_eq!(f.minter_info(), before);
    assert_eq!(f.supply(), Nat::from(0u64));
}

#[test]
fn xrp11_timer_checkpoints_agreement_and_preserves_state_on_one_drop_dispute() {
    let f = Fixture::install();
    let deposit = f.deposit_info();
    let capture = CapturedReserve::for_account(&deposit.custody_address);
    let before = f.minter_info();
    assert_eq!(f.supply(), Nat::from(0u64));

    let prior_index = CAPTURED_INDEX - 1;
    let probe_prior_index = || {
        let body = super::balance_response(&deposit, prior_index, OPERATOR_CAPITAL);
        reconcile(&f, &deposit, prior_index, OPERATOR_CAPITAL, 200, &body)
    };

    reconcile_on_timer(
        &f,
        &deposit,
        &capture.primary,
        &capture.one_drop_disagreement(),
    );
    assert_eq!(f.minter_info(), before);
    // Either balance would be surplus, so public breach counters alone
    // cannot distinguish acceptance from rejection. A healthy lower index
    // must still be admissible after the disputed timer turn.
    assert_eq!(probe_prior_index(), Ok("Ok".to_string()));
    println!("reserve timer dispute at {CAPTURED_INDEX} left {prior_index} admissible");

    reconcile_on_timer(&f, &deposit, &capture.primary, &capture.secondary);
    assert_eq!(f.minter_info(), before);
    // The same lower index now fails because the matching timer turn
    // accepted 466184 and advanced the reconciliation ledger.
    assert_eq!(
        probe_prior_index(),
        Err(VALIDATED_LEDGER_REGRESSED.to_string())
    );
    println!("reserve timer accepted {CAPTURED_INDEX}; {prior_index} now regresses");
    assert_eq!(f.minter_info(), before);
    assert_eq!(f.supply(), Nat::from(0u64));
}

fn reconcile_on_timer(f: &Fixture, deposit: &DepositInfo, primary: &Value, secondary: &Value) {
    const LABEL: &str = "reserve reconciliation timer";
    with_reserve_outcalls(
        deposit,
        CAPTURED_INDEX,
        primary,
        200,
        secondary,
        |outcalls| {
            f.timer_until(LABEL, RECONCILE_INTERVAL, outcalls, || true);
            f.assert_quiet_rounds(LABEL);
        },
    );
}
