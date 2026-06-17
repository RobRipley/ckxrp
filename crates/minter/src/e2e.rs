//! End-to-end flow tests composing the whole minter through the trait fakes:
//! deposit → mint → reconcile, withdraw → burn → submit → confirm → reconcile, and
//! quarantine → governance recovery. These exercise the phases TOGETHER (the
//! per-module tests exercise them in isolation) and assert the supply invariant
//! holds across the lifecycle. A real-replica e2e against a stock `ic-icrc1-ledger`
//! runs under PocketIC, mocking the rippled HTTPS outcalls directly (see
//! `docs/POCKETIC_E2E.md` + `tools/fetch-test-artifacts.sh`); this fakes-based flow
//! is the network-free CI guard.

use candid::Principal;

use crate::clients::fakes::{FakeLedger, FakeRippled, FakeSigner};
use crate::state::invariant::ReconcileVerdict;
use crate::state::{self, Config, WithdrawalState};
use crate::types::StorableAccount;
use crate::xrpl::rpc::{DeliveredAmount, ValidatedTx, XrpAccountInfo, XrpTxOutcome, XrpTxStatus};
use crate::{deposit, management, recovery, withdraw};

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    fn raw() -> RawWaker {
        fn no_op(_: *const ()) {}
        fn clone(_: *const ()) -> RawWaker {
            raw()
        }
        RawWaker::new(
            std::ptr::null(),
            &RawWakerVTable::new(clone, no_op, no_op, no_op),
        )
    }
    let waker = unsafe { Waker::from_raw(raw()) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn cfg() -> Config {
    Config {
        fee_drops: 100,
        ..Config::default()
    }
}

fn deposit_tx(custody: &str, tag: u32, drops: u128) -> XrpTxOutcome {
    XrpTxOutcome::Validated(ValidatedTx {
        ledger_index: 9_000_000,
        succeeded: true,
        engine_result: "tesSUCCESS".into(),
        transaction_type: "Payment".into(),
        source: Some("rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo".into()),
        destination: Some(custody.into()),
        destination_tag: Some(tag),
        delivered: DeliveredAmount::Drops(drops),
    })
}

fn acct(balance: u128, ledger: u32) -> XrpAccountInfo {
    XrpAccountInfo {
        exists: true,
        sequence: 10,
        balance_drops: balance,
        ledger_index: ledger,
    }
}

/// Assert a reconcile at `custody_balance`/`ledger` is `Ok` (custody must reflect
/// the expected balance the test set up). Advances the validated ledger each call.
fn assert_reconcile_ok(custody: &str, custody_balance: u128, ledger: u32, c: &Config) {
    let rippled = FakeRippled::new();
    rippled.set_account(acct(custody_balance, ledger));
    let ledger_client = FakeLedger::default();
    ledger_client.set_supply(state::tallies().derived_supply());
    let v = block_on(management::reconcile_once(
        &rippled,
        &ledger_client,
        c,
        custody,
    ))
    .unwrap();
    assert_eq!(v, ReconcileVerdict::Ok, "invariant must hold");
}

#[test]
fn full_lifecycle_deposit_mint_reconcile_withdraw_confirm() {
    state::reset_for_test();
    let c = cfg();
    let signer = FakeSigner::default();
    let custody = signer.address();
    let op = c.operator_capital_drops;

    // 1) A user requests a deposit tag.
    let user = StorableAccount::new(Principal::from_slice(&[7; 12]), None);
    let tag = state::with_registry_mut(|r| r.assign_tag(user.clone(), 10_000)).unwrap();

    // 2) Deposit 5 XRP -> verified -> minted 5_000_000 ckXRP.
    let rippled = FakeRippled::with_deposit_tx(deposit_tx(&custody, tag, 5_000_000));
    let ledger = FakeLedger::default();
    let h = "A".repeat(64);
    let out = block_on(deposit::process_notify(
        &rippled, &ledger, &h, 1_000, &custody, &c,
    ))
    .unwrap();
    assert!(matches!(
        out,
        deposit::ProcessOutcome::Minted {
            drops: 5_000_000,
            ..
        }
    ));
    assert_eq!(ledger.supply(), 5_000_000);

    // 3) Invariant holds: custody = operator reserve + 5 XRP backing.
    assert_reconcile_ok(&custody, op + 5_000_000, 9_000_001, &c);

    // 4) User withdraws 2 XRP (ICRC-2 approval assumed).
    let id = withdraw::request_withdraw(
        user.owner,
        None,
        2_000_000,
        "rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo".into(),
        None,
        2_000,
        &c,
    )
    .unwrap();

    // 5) Drive: burn -> submit -> confirm. The withdrawal engine reads custody from
    //    the fake rippled (funded enough to send), and we confirm the tx landed.
    let wr = FakeRippled::new();
    wr.set_account(acct(op + 5_000_000, 9_000_002));
    // burn
    assert_eq!(
        block_on(withdraw::drive_once(
            &wr, &ledger, &signer, &c, &custody, 2_100
        ))
        .unwrap(),
        withdraw::DriveAction::Burned(id)
    );
    assert_eq!(ledger.supply(), 3_000_000, "burn reduced supply by 2 XRP");
    assert_eq!(state::owed_drops(), 2_000_000);
    // submit
    assert_eq!(
        block_on(withdraw::drive_once(
            &wr, &ledger, &signer, &c, &custody, 2_200
        ))
        .unwrap(),
        withdraw::DriveAction::Submitted(id)
    );
    // confirm
    wr.set_tx_status(XrpTxStatus::Validated {
        ledger_index: 9_000_010,
    });
    assert_eq!(
        block_on(withdraw::drive_once(
            &wr, &ledger, &signer, &c, &custody, 2_300
        ))
        .unwrap(),
        withdraw::DriveAction::Confirmed(id)
    );
    assert_eq!(state::owed_drops(), 0);
    assert!(matches!(
        state::get_withdrawal(id).unwrap().state,
        WithdrawalState::Confirmed { .. }
    ));

    // 6) Invariant still holds: custody dropped by 2 XRP (sent), supply is 3 XRP.
    assert_reconcile_ok(&custody, op + 3_000_000, 9_000_011, &c);
}

#[test]
fn quarantine_then_governance_attribute_mints() {
    state::reset_for_test();
    let c = cfg();
    let signer = FakeSigner::default();
    let custody = signer.address();
    let minter = Principal::from_slice(&[1; 12]);

    // A deposit with an UNKNOWN tag is quarantined (no mint).
    let rippled = FakeRippled::with_deposit_tx(deposit_tx(&custody, 999_999, 4_000_000));
    let ledger = FakeLedger::default();
    let h = "B".repeat(64);
    let out = block_on(deposit::process_notify(
        &rippled, &ledger, &h, 1_000, &custody, &c,
    ))
    .unwrap();
    assert!(matches!(out, deposit::ProcessOutcome::Quarantined { .. }));
    assert_eq!(ledger.supply(), 0, "quarantined, not minted");
    assert_eq!(state::tallies().quarantined, 4_000_000);

    // Governance attributes it to a real account -> minted, quarantine cleared.
    let owner = Principal::from_slice(&[9; 12]);
    block_on(recovery::recover_quarantine(
        &ledger,
        &c,
        minter,
        h.to_uppercase(),
        recovery::RecoveryAction::AttributeAndMint {
            owner,
            subaccount: None,
        },
        2_000,
    ))
    .unwrap();
    assert_eq!(
        ledger.supply(),
        4_000_000,
        "attributed -> minted the verified drops"
    );
    assert_eq!(state::tallies().quarantined, 0, "quarantine bucket cleared");
    // The deposit is now backing 4 XRP of supply; invariant holds.
    assert_reconcile_ok(
        &custody,
        c.operator_capital_drops + 4_000_000,
        9_000_005,
        &c,
    );
    // Idempotent: re-attributing is rejected (consumable once).
    assert!(block_on(recovery::recover_quarantine(
        &ledger,
        &c,
        minter,
        h.to_uppercase(),
        recovery::RecoveryAction::AttributeAndMint {
            owner,
            subaccount: None,
        },
        3_000,
    ))
    .is_err());
    assert_eq!(ledger.supply(), 4_000_000, "no double mint");
}

#[test]
fn withdrawal_that_never_lands_is_refunded_and_keeps_invariant() {
    state::reset_for_test();
    let c = cfg();
    let signer = FakeSigner::default();
    let custody = signer.address();
    let user = StorableAccount::new(Principal::from_slice(&[7; 12]), None);
    let tag = state::with_registry_mut(|r| r.assign_tag(user.clone(), 10_000)).unwrap();

    // Deposit 5 XRP.
    let rippled = FakeRippled::with_deposit_tx(deposit_tx(&custody, tag, 5_000_000));
    let ledger = FakeLedger::default();
    let h = "C".repeat(64);
    block_on(deposit::process_notify(
        &rippled, &ledger, &h, 1_000, &custody, &c,
    ))
    .unwrap();
    assert_eq!(ledger.supply(), 5_000_000);

    // Withdraw 2 XRP; burn + submit, but the tx never lands and the LLS expires.
    let id = withdraw::request_withdraw(
        user.owner,
        None,
        2_000_000,
        "rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo".into(),
        None,
        2_000,
        &c,
    )
    .unwrap();
    let wr = FakeRippled::new();
    wr.set_account(acct(c.operator_capital_drops + 5_000_000, 9_000_002));
    block_on(withdraw::drive_once(
        &wr, &ledger, &signer, &c, &custody, 2_100,
    ))
    .unwrap(); // burn
    block_on(withdraw::drive_once(
        &wr, &ledger, &signer, &c, &custody, 2_200,
    ))
    .unwrap(); // submit
    assert_eq!(ledger.supply(), 3_000_000, "burned");
    // Not found + sequence not consumed + current ledger well past LLS -> refund.
    wr.set_tx_status(XrpTxStatus::NotFound);
    wr.set_account(acct(c.operator_capital_drops + 5_000_000, 9_001_000));
    assert_eq!(
        block_on(withdraw::drive_once(
            &wr, &ledger, &signer, &c, &custody, 2_300
        ))
        .unwrap(),
        withdraw::DriveAction::Refunded(id)
    );
    // Re-minted: supply back to 5 XRP, nothing owed, custody untouched -> invariant.
    assert_eq!(
        ledger.supply(),
        5_000_000,
        "refund re-minted the full amount"
    );
    assert_eq!(state::owed_drops(), 0);
    assert_reconcile_ok(
        &custody,
        c.operator_capital_drops + 5_000_000,
        9_001_001,
        &c,
    );
}
