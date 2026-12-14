use std::time::Duration;

use candid::{encode_one, Nat};
use icrc_ledger_types::{
    icrc1::account::Account,
    icrc2::approve::{ApproveArgs, ApproveError},
};

use crate::accounting::{
    approve_withdrawal, drive, ledger_transactions, request_withdrawal, status, WithdrawalState,
};
use crate::common::{DepositInfo, NotifyResult, APPROVAL_FEE, LEDGER_INDEX, OPERATOR_CAPITAL};
use crate::reserve_snapshot::{
    assert_no_observation, snapshot, EvidenceStatus, ReserveInputs, ReserveSnapshot, SourceMode,
    Verdict,
};

use super::{
    assert_mints_once, balance_response, force_reconcile, no_args, notify_from_both, payment,
    reconcile, unavailable, with_reserve_outcalls, Fixture, DELIVERED,
};

const RECONCILE_INTERVAL: Duration = Duration::from_secs(300);
const CIRCULATING: u64 = DELIVERED - APPROVAL_FEE;
const FULL_BACKING: u64 = OPERATOR_CAPITAL + CIRCULATING;
const SHORTFALL: u64 = 120;

#[test]
fn xrp23_paired_reserve_query_preserves_history_and_exposes_the_halt_and_upgrade() {
    let f = Fixture::install();
    assert_no_observation(&snapshot(&f), SourceMode::PairedSources, false);

    let deposit = f.deposit_info();
    assert_mints_once(&f, &deposit, &"e4".repeat(32), 0, DELIVERED);
    pay_approval_fee(&f);
    assert_eq!(f.balance(f.user), Nat::from(CIRCULATING));
    assert_eq!(f.supply(), Nat::from(CIRCULATING));
    assert_no_observation(&snapshot(&f), SourceMode::PairedSources, false);

    let read = |index, balance| balance_response(&deposit, index, balance);
    let agree =
        |index, balance| reconcile(&f, &deposit, index, balance, 200, &read(index, balance));

    let start = now(&f);
    assert_eq!(agree(LEDGER_INDEX, FULL_BACKING), Ok("Ok".into()));
    let first = snapshot(&f);
    assert_observation(
        &f,
        &first,
        EvidenceStatus::Observed,
        reserve_inputs(LEDGER_INDEX, FULL_BACKING),
        Verdict::Ok,
        start,
    );
    let first_seen = first
        .last_completed
        .as_ref()
        .unwrap()
        .ledger_first_observed_at_nanos;
    assert_eq!(
        first_seen,
        first.last_completed.as_ref().unwrap().observed_at_nanos
    );
    assert_eq!(snapshot(&f), first);
    println!("XRP-23 paired first observation: {first:?}");

    let mut previous = first;
    // Refresh the same validated index through the real reconcile timer. After
    // two intervals the numeric inputs still exist, with explicit stale status.
    for status in [EvidenceStatus::Observed, EvidenceStatus::Stale] {
        let previous_observed = previous.last_completed.as_ref().unwrap().observed_at_nanos;
        let response = read(LEDGER_INDEX, FULL_BACKING);
        let start = now(&f);
        with_reserve_outcalls(
            &deposit,
            LEDGER_INDEX,
            &response,
            200,
            &response,
            |outcalls| {
                f.timer_until(
                    "reserve snapshot timer",
                    RECONCILE_INTERVAL,
                    outcalls,
                    || {
                        snapshot(&f).last_completed.is_some_and(|observation| {
                            observation.observed_at_nanos > previous_observed
                        })
                    },
                );
            },
        );
        let timer = snapshot(&f);
        assert_observation(
            &f,
            &timer,
            status,
            reserve_inputs(LEDGER_INDEX, FULL_BACKING),
            Verdict::Ok,
            start,
        );
        assert_eq!(
            timer
                .last_completed
                .as_ref()
                .unwrap()
                .ledger_first_observed_at_nanos,
            first_seen
        );
        assert!(!timer.halted);
        println!(
            "XRP-23 repeated index on timer: {:?}",
            timer.evidence_status
        );
        previous = timer;
    }

    let accepted_index = LEDGER_INDEX + 1;
    let start = now(&f);
    assert_eq!(agree(accepted_index, FULL_BACKING), Ok("Ok".into()));
    let accepted = snapshot(&f);
    assert_observation(
        &f,
        &accepted,
        EvidenceStatus::Observed,
        reserve_inputs(accepted_index, FULL_BACKING),
        Verdict::Ok,
        start,
    );
    let fresh = accepted.last_completed.as_ref().unwrap();
    assert_eq!(
        fresh.ledger_first_observed_at_nanos,
        fresh.observed_at_nanos
    );
    assert!(fresh.ledger_first_observed_at_nanos > first_seen);

    let disputed = force_reconcile(
        &f,
        &deposit,
        accepted_index + 1,
        &read(accepted_index + 1, FULL_BACKING),
        200,
        &read(accepted_index + 1, FULL_BACKING + 1),
    )
    .unwrap_err();
    assert!(disputed.contains("reserve evidence disputed (secondary): balance"));
    let after_dispute = assert_historical(&f, EvidenceStatus::Disputed, &accepted);
    let unavailable_error = reconcile(
        &f,
        &deposit,
        accepted_index + 2,
        FULL_BACKING,
        503,
        &unavailable(),
    )
    .unwrap_err();
    assert!(unavailable_error.contains("reserve evidence unavailable (secondary)"));
    assert_historical(&f, EvidenceStatus::Unavailable, &after_dispute);
    assert_eq!(f.minter_info().consecutive_breaches, 0);

    for step in 1..=2 {
        let index = accepted_index + step;
        let balance = FULL_BACKING - SHORTFALL;
        let start = now(&f);
        assert_eq!(
            agree(index, balance),
            Ok(format!("UnderBacked {{ shortfall: {SHORTFALL} }}"))
        );
        let actual = snapshot(&f);
        assert_observation(
            &f,
            &actual,
            EvidenceStatus::Observed,
            reserve_inputs(index, balance),
            Verdict::UnderBacked {
                shortfall: Nat::from(SHORTFALL),
            },
            start,
        );
        assert_eq!(actual.halted, step == 2);
        assert_eq!(f.minter_info().consecutive_breaches, step);
    }

    // A later healthy observation moves the checkpoint but keeps the halt set.
    let last_index = accepted_index + 3;
    let start = now(&f);
    assert_eq!(agree(last_index, FULL_BACKING), Ok("Ok".into()));
    let halted = snapshot(&f);
    assert_observation(
        &f,
        &halted,
        EvidenceStatus::Observed,
        reserve_inputs(last_index, FULL_BACKING),
        Verdict::Ok,
        start,
    );
    assert!(halted.halted);
    gov_command(&f, "reset_runtime_guards");
    assert_eq!(snapshot(&f), halted);
    println!("XRP-23 healthy verdict, current halt and history survive the runtime-guard reset");

    let info = f.minter_info();
    f.upgrade_minter();
    assert_no_observation(&snapshot(&f), SourceMode::PairedSources, true);
    assert_eq!(f.minter_info(), info);
    assert_eq!(f.supply(), Nat::from(CIRCULATING));
    assert_eq!(f.balance(f.user), Nat::from(CIRCULATING));
    assert_eq!(
        agree(last_index - 1, FULL_BACKING),
        Err("reconcile skipped: validated ledger index regressed".into())
    );
    let regressed = snapshot(&f);
    assert_eq!(regressed.evidence_status, EvidenceStatus::Stale);
    assert_eq!(regressed.source_mode, SourceMode::PairedSources);
    assert!(regressed.last_attempt_at_nanos.is_some());
    assert!(regressed.last_completed.is_none());
    assert!(regressed.halted);
    println!("XRP-23 upgrade cleared readback and preserved halt, ledger supply and monotonic checkpoint");

    let start = now(&f);
    assert_eq!(agree(last_index + 1, FULL_BACKING), Ok("Ok".into()));
    let reobserved = snapshot(&f);
    assert_observation(
        &f,
        &reobserved,
        EvidenceStatus::Observed,
        reserve_inputs(last_index + 1, FULL_BACKING),
        Verdict::Ok,
        start,
    );
    assert!(reobserved.halted);
    gov_command(&f, "resume");
    assert_eq!(
        snapshot(&f),
        ReserveSnapshot {
            halted: false,
            ..reobserved
        }
    );
    println!("XRP-23 resumed after a fresh observation; completed evidence unchanged");
}

#[test]
fn xrp26_paired_reserve_query_includes_quarantine_and_burned_withdrawal_in_floor() {
    const WITHDRAWAL: u64 = 5_000_000;
    const QUARANTINED: u64 = DELIVERED;
    const POST_BURN_SUPPLY: u64 = CIRCULATING - WITHDRAWAL;
    const MOCK_CUSTODY: u64 = OPERATOR_CAPITAL + DELIVERED + QUARANTINED;
    const COVERAGE_FLOOR: u64 = OPERATOR_CAPITAL + POST_BURN_SUPPLY + QUARANTINED + WITHDRAWAL;

    let f = Fixture::install();
    let deposit = f.deposit_info();
    assert_mints_once(&f, &deposit, &"e5".repeat(32), 0, DELIVERED);

    let no_tag = DepositInfo {
        custody_address: deposit.custody_address.clone(),
        destination_tag: 0,
    };
    let quarantined_hash = "e6".repeat(32);
    let quarantined = notify_from_both(
        &f,
        f.user,
        &no_tag,
        &quarantined_hash,
        200,
        &payment(&no_tag, &quarantined_hash, true),
    );
    assert_eq!(
        quarantined,
        Ok(NotifyResult::Quarantined {
            reason: "missing or zero destination tag".into(),
        })
    );
    ledger_transactions(&f, 1);
    assert_eq!(f.supply(), Nat::from(DELIVERED));
    assert_eq!(f.minter_info().quarantined_drops, Nat::from(QUARANTINED));

    assert_eq!(approve_withdrawal(&f, WITHDRAWAL), Nat::from(1u8));
    let id = request_withdrawal(
        &f,
        WITHDRAWAL,
        xrpl_core::classic_address_from_account_id(&[0x57; 20]),
        None,
    );
    assert_eq!(status(&f, id).state, WithdrawalState::Requested);
    assert_eq!(f.supply(), Nat::from(CIRCULATING));
    ledger_transactions(&f, 2);

    let agree = |index, custody| {
        reconcile(
            &f,
            &deposit,
            index,
            custody,
            200,
            &balance_response(&deposit, index, custody),
        )
    };
    let surplus_text = format!("UnexplainedSurplus {{ surplus: {APPROVAL_FEE} }}");
    let surplus = || Verdict::UnexplainedSurplus {
        surplus: Nat::from(APPROVAL_FEE),
    };
    let start = now(&f);
    assert_eq!(agree(LEDGER_INDEX, MOCK_CUSTODY), Ok(surplus_text.clone()));
    let requested = snapshot(&f);
    assert_observation(
        &f,
        &requested,
        EvidenceStatus::Observed,
        ReserveInputs {
            quarantined: Nat::from(QUARANTINED),
            ..reserve_inputs(LEDGER_INDEX, MOCK_CUSTODY)
        },
        surplus(),
        start,
    );
    println!("XRP-26 before burn, withdrawal {id} Requested: {requested:?}");

    // Keep replica time fixed and drive exactly once, with an empty HTTP script.
    // That step burns on the stock ledger and leaves the next signing step queued.
    assert_eq!(drive(&f, &[]), format!("Burned({id})"));
    assert_eq!(status(&f, id).state, WithdrawalState::Burned { block: 2 });
    let burn = ledger_transactions(&f, 3)
        .remove(2)
        .burn
        .expect("withdrawal burn on the stock ledger");
    assert_eq!(burn.from, Account::from(f.user));
    assert_eq!(burn.amount, Nat::from(WITHDRAWAL));
    assert_eq!(f.balance(f.user), Nat::from(POST_BURN_SUPPLY));
    assert_eq!(f.supply(), Nat::from(POST_BURN_SUPPLY));

    for (offset, custody, text, verdict) in [
        (1, MOCK_CUSTODY, surplus_text, surplus()),
        (2, COVERAGE_FLOOR, "Ok".into(), Verdict::Ok),
        (
            3,
            COVERAGE_FLOOR - 1,
            "UnderBacked { shortfall: 1 }".into(),
            Verdict::UnderBacked {
                shortfall: Nat::from(1u8),
            },
        ),
    ] {
        let index = LEDGER_INDEX + offset;
        let start = now(&f);
        assert_eq!(agree(index, custody), Ok(text));
        let actual = snapshot(&f);
        assert_observation(
            &f,
            &actual,
            EvidenceStatus::Observed,
            ReserveInputs {
                ledger_supply: Nat::from(POST_BURN_SUPPLY),
                derived_supply: Nat::from(DELIVERED - WITHDRAWAL),
                quarantined: Nat::from(QUARANTINED),
                owed_unsent_withdrawals: Nat::from(WITHDRAWAL),
                ..reserve_inputs(index, custody)
            },
            verdict,
            start,
        );
        let inputs = &actual.last_completed.as_ref().unwrap().inputs;
        let floor_from_query = &inputs.operator_capital.0
            + &inputs.ledger_supply.0
            + &inputs.quarantined.0
            + &inputs.owed_unsent_withdrawals.0;
        assert_eq!(floor_from_query, Nat::from(COVERAGE_FLOOR).0);
        assert!(!actual.halted);
        println!("XRP-26 after burn, floor {floor_from_query} drops: {actual:?}");
    }
    f.assert_quiet_rounds("XRP-26 withdrawal still owed before signing");
    ledger_transactions(&f, 3);
    assert_eq!(status(&f, id).state, WithdrawalState::Burned { block: 2 });
    assert_eq!(f.minter_info().consecutive_breaches, 1);
    println!("XRP-26 withdrawal {id} remains Burned at stock ledger block 2");
}

fn pay_approval_fee(f: &Fixture) {
    let block = f
        .update::<Result<Nat, ApproveError>>(
            f.ledger,
            f.user,
            "icrc2_approve",
            encode_one(ApproveArgs {
                from_subaccount: None,
                spender: Account::from(f.minter),
                amount: Nat::from(1u8),
                expected_allowance: None,
                expires_at: None,
                fee: Some(Nat::from(APPROVAL_FEE)),
                memo: None,
                created_at_time: None,
            })
            .unwrap(),
            &[],
        )
        .unwrap();
    assert_eq!(block, Nat::from(1u8));
}

fn reserve_inputs(ledger_index: u32, custody_balance: u64) -> ReserveInputs {
    ReserveInputs {
        custody_balance: Nat::from(custody_balance),
        operator_capital: Nat::from(OPERATOR_CAPITAL),
        ledger_supply: Nat::from(CIRCULATING),
        derived_supply: Nat::from(DELIVERED),
        pending_mints: Nat::from(0u8),
        quarantined: Nat::from(0u8),
        owed_unsent_withdrawals: Nat::from(0u8),
        ledger_index,
    }
}

fn assert_observation(
    f: &Fixture,
    actual: &ReserveSnapshot,
    status: EvidenceStatus,
    inputs: ReserveInputs,
    verdict: Verdict,
    start: u64,
) {
    assert_eq!(actual.evidence_status, status);
    assert_eq!(actual.source_mode, SourceMode::PairedSources);
    let observation = actual
        .last_completed
        .as_ref()
        .expect("completed reserve observation");
    assert_eq!(observation.inputs, inputs);
    assert_eq!(observation.verdict, verdict);
    assert_eq!(observation.tolerance_drops, Nat::from(0u8));
    let completed = actual
        .last_attempt_at_nanos
        .expect("completed attempt timestamp");
    assert!(observation.ledger_first_observed_at_nanos <= observation.observed_at_nanos);
    assert!(start <= observation.observed_at_nanos && observation.observed_at_nanos <= completed);
    assert!(completed <= now(f));
}

fn assert_historical(
    f: &Fixture,
    status: EvidenceStatus,
    previous: &ReserveSnapshot,
) -> ReserveSnapshot {
    let actual = snapshot(f);
    assert_eq!(actual.evidence_status, status);
    assert_eq!(actual.source_mode, SourceMode::PairedSources);
    assert_eq!(actual.halted, previous.halted);
    assert_eq!(actual.last_completed, previous.last_completed);
    assert!(actual.last_attempt_at_nanos.unwrap() > previous.last_attempt_at_nanos.unwrap());
    assert!(actual.last_attempt_at_nanos.unwrap() <= now(f));
    println!(
        "XRP-23 {:?}: preserved the prior completed inputs and timestamps",
        actual.evidence_status
    );
    actual
}

fn now(f: &Fixture) -> u64 {
    f.pic.get_time().as_nanos_since_unix_epoch()
}

fn gov_command(f: &Fixture, method: &str) {
    assert_eq!(
        f.update::<Result<(), String>>(f.minter, f.governance, method, no_args(), &[]),
        Ok(())
    );
}
