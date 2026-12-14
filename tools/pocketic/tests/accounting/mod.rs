use crate::common::{
    no_args, DepositInfo, ExpectedRpc, Fixture, NotifyResult, APPROVAL_FEE, LEDGER_INDEX,
    NETWORK_FEE, OPERATOR_CAPITAL, PRIMARY_URL, SEQUENCE,
};
use candid::{encode_one, CandidType, Deserialize, Nat};
use icrc_ledger_types::{
    icrc1::account::Account,
    icrc2::{
        allowance::{Allowance, AllowanceArgs},
        approve::{ApproveArgs, ApproveError},
    },
    icrc3::transactions::{GetTransactionsRequest, GetTransactionsResponse, Transaction},
};
use serde_json::{json, Value};
use std::{cell::RefCell, time::Duration};
use xrpl_core::{
    account_id_from_classic_address, classic_address_from_account_id,
    classic_address_from_ed25519_pubkey, serialize_signed, serialize_unsigned, signing_message,
    tx_hash, Payment,
};

const REQUESTED_DEPOSIT: u64 = 10_000_000;
const DELIVERED_DEPOSIT: u64 = 8_000_000;
const WITHDRAWAL: u64 = 5_000_000;
const DESTINATION_TAG: u32 = 12;
const LAST_LEDGER_BUFFER: u32 = 75;
const PAID_LEDGER_INDEX: u32 = LEDGER_INDEX + 1;
// Production withdrawal driver cadence. Stay below the 300 s reserve timer.
const WITHDRAWAL_INTERVAL: Duration = Duration::from_secs(15);

#[derive(CandidType)]
struct WithdrawArg {
    amount: Nat,
    destination: String,
    destination_tag: Option<u32>,
}

#[derive(CandidType, Deserialize, Debug)]
struct WithdrawResult {
    withdrawal_id: u64,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub(crate) enum WithdrawalState {
    Requested,
    Burned {
        block: u64,
    },
    Submitted {
        attempts: u32,
        local_tx_hash: String,
        last_ledger_sequence: u32,
        sequence: u32,
    },
    Confirmed {
        ledger_index: u32,
        tx_hash: String,
    },
    Refunded {
        block: u64,
    },
    Failed {
        reason: String,
    },
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub(crate) struct WithdrawalView {
    id: u64,
    destination: String,
    destination_tag: Option<u32>,
    amount: Nat,
    pub(crate) state: WithdrawalState,
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Confirmed,
    FailedWithFee,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirmation {
    Manual,
    AfterUpgrade,
}

#[test]
fn xrp03_success() {
    round_trip(Outcome::Confirmed, Confirmation::Manual);
}

#[test]
fn xrp03_definitive_failure() {
    round_trip(Outcome::FailedWithFee, Confirmation::Manual);
}

#[test]
fn xrp04_upgrade_delayed_success() {
    round_trip(Outcome::Confirmed, Confirmation::AfterUpgrade);
}

#[test]
fn xrp04_upgrade_definitive_failure() {
    round_trip(Outcome::FailedWithFee, Confirmation::AfterUpgrade);
}

fn round_trip(outcome: Outcome, confirmation: Confirmation) {
    let f = Fixture::install();
    let deposit = f.deposit_info();
    let tx = "02".repeat(32);
    let recipient = classic_address_from_account_id(&[0x56; 20]);
    let minter_account = Account::from(f.minter);
    let user_account = Account::from(f.user);
    checkpoint(&f, "baseline", 0, 0, 0, 0);
    reconcile(&f, &deposit, OPERATOR_CAPITAL, SEQUENCE, LEDGER_INDEX, "Ok");

    let result = notify(
        &f,
        &tx,
        &[ExpectedRpc {
            url: PRIMARY_URL,
            status: 200,
            method: "tx",
            respond: &|params| {
                assert_eq!(params, &json!({"transaction": tx, "binary": false}));
                json!({"result":{
                    "validated":true,
                    "ledger_index":LEDGER_INDEX,
                    "tx_json":{
                        "TransactionType":"Payment",
                        "Account":recipient,
                        "Destination":deposit.custody_address,
                        "DestinationTag":deposit.destination_tag,
                        "Flags":0x0002_0000u32,
                        "Amount":REQUESTED_DEPOSIT.to_string()
                    },
                    "meta":{"TransactionResult":"tesSUCCESS","delivered_amount":DELIVERED_DEPOSIT.to_string()}
                }})
            },
        }],
    );
    assert_eq!(
        result,
        NotifyResult::Minted {
            block: 0,
            drops: Nat::from(DELIVERED_DEPOSIT)
        }
    );
    let minted = ledger_transactions(&f, 1)
        .remove(0)
        .mint
        .expect("deposit mint");
    assert_eq!(minted.to, user_account);
    assert_eq!(minted.amount, Nat::from(DELIVERED_DEPOSIT));
    checkpoint(&f, "mint", DELIVERED_DEPOSIT, 0, 0, 1);
    let funded_custody = OPERATOR_CAPITAL + DELIVERED_DEPOSIT;
    reconcile(&f, &deposit, funded_custody, SEQUENCE, LEDGER_INDEX, "Ok");

    assert_eq!(notify(&f, &tx, &[]), result);
    ledger_transactions(&f, 1);
    checkpoint(&f, "repeat notify", DELIVERED_DEPOSIT, 0, 0, 1);
    reconcile(&f, &deposit, funded_custody, SEQUENCE, LEDGER_INDEX, "Ok");

    let approval_block = approve_withdrawal(&f, WITHDRAWAL);
    assert_eq!(approval_block, Nat::from(1u64));
    let approval = ledger_transactions(&f, 2)
        .remove(1)
        .approve
        .expect("approval block");
    assert_eq!(approval.fee, Some(Nat::from(APPROVAL_FEE)));
    assert_eq!(approval.amount, Nat::from(WITHDRAWAL));
    let allowance_args = encode_one(AllowanceArgs {
        account: user_account,
        spender: minter_account,
    })
    .unwrap();
    assert_eq!(
        f.query::<Allowance>(f.ledger, f.user, "icrc2_allowance", allowance_args.clone())
            .allowance,
        Nat::from(WITHDRAWAL)
    );
    checkpoint(&f, "approve", DELIVERED_DEPOSIT, 0, APPROVAL_FEE, 1);
    let approval_surplus = format!("UnexplainedSurplus {{ surplus: {APPROVAL_FEE} }}");
    reconcile(
        &f,
        &deposit,
        funded_custody,
        SEQUENCE,
        LEDGER_INDEX,
        &approval_surplus,
    );

    let id = request_withdrawal(&f, WITHDRAWAL, recipient.clone(), Some(DESTINATION_TAG));
    assert_eq!(status(&f, id).state, WithdrawalState::Requested);
    checkpoint(&f, "request", DELIVERED_DEPOSIT, 0, APPROVAL_FEE, 2);

    assert_eq!(drive(&f, &[]), format!("Burned({id})"));
    assert_eq!(status(&f, id).state, WithdrawalState::Burned { block: 2 });
    let burn = ledger_transactions(&f, 3)
        .remove(2)
        .burn
        .expect("withdrawal burn");
    assert_eq!(burn.from, user_account);
    assert_eq!(burn.amount, Nat::from(WITHDRAWAL));
    assert_eq!(
        f.query::<Allowance>(f.ledger, f.user, "icrc2_allowance", allowance_args)
            .allowance,
        Nat::from(0u64)
    );
    let burned_supply = DELIVERED_DEPOSIT - WITHDRAWAL;
    checkpoint(&f, "burn", burned_supply, WITHDRAWAL, APPROVAL_FEE, 3);
    reconcile(
        &f,
        &deposit,
        funded_custody,
        SEQUENCE,
        LEDGER_INDEX,
        &approval_surplus,
    );

    // The ordered outcall script accepts exactly one submission. Decode the
    // signing fields, compare the transaction against the expected Payment, and
    // verify the signature using the public key bound to the derived address.
    let submitted_hash = RefCell::new(None);
    assert_eq!(
        drive(
            &f,
            &[
                ExpectedRpc {
                    url: PRIMARY_URL,
                    status: 200,
                    method: "account_info",
                    respond: &|params| {
                        account_info(params, &deposit, funded_custody, SEQUENCE, LEDGER_INDEX)
                    }
                },
                ExpectedRpc {
                    url: PRIMARY_URL,
                    status: 200,
                    method: "server_state",
                    respond: &|params| {
                        assert_eq!(params, &json!({}));
                        json!({"result":{"state":{"validated_ledger":{"reserve_base":OPERATOR_CAPITAL}}}})
                    }
                },
                ExpectedRpc {
                    url: PRIMARY_URL,
                    status: 200,
                    method: "submit",
                    respond: &|params| {
                        let hash = inspect_payment(params, &deposit.custody_address, &recipient);
                        assert!(submitted_hash.replace(Some(hash.clone())).is_none());
                        json!({"result":{"engine_result":"tesSUCCESS","tx_json":{"hash":hash}}})
                    }
                },
            ]
        ),
        format!("Submitted({id})")
    );
    let hash = submitted_hash.into_inner().expect("one mock submit");
    let submitted = status(&f, id);
    assert_eq!(submitted.id, id);
    assert_eq!(
        submitted.state,
        WithdrawalState::Submitted {
            attempts: 1,
            local_tx_hash: hash.clone(),
            last_ledger_sequence: LEDGER_INDEX + LAST_LEDGER_BUFFER,
            sequence: SEQUENCE,
        }
    );
    checkpoint(&f, "submit", burned_supply, WITHDRAWAL, APPROVAL_FEE, 5);
    let ledger_before_confirmation = ledger_transactions(&f, 3);
    reconcile(
        &f,
        &deposit,
        funded_custody,
        SEQUENCE,
        LEDGER_INDEX,
        &approval_surplus,
    );

    let (result, paid, refunded, expected_events) = match outcome {
        Outcome::Confirmed => ("tesSUCCESS", WITHDRAWAL - NETWORK_FEE, 0, 6),
        Outcome::FailedWithFee => ("tecPATH_DRY", 0, WITHDRAWAL, 7),
    };
    let settled_custody = funded_custody - paid - NETWORK_FEE;
    if confirmation == Confirmation::AfterUpgrade {
        let minter_before_upgrade = f.minter_info();
        f.upgrade_minter();
        assert_eq!(status(&f, id), submitted);
        assert_eq!(f.minter_info(), minter_before_upgrade);
        assert_eq!(ledger_transactions(&f, 3), ledger_before_confirmation);
        checkpoint(
            &f,
            "upgraded and still owed",
            burned_supply,
            WITHDRAWAL,
            APPROVAL_FEE,
            5,
        );
        // With the same independent custody balance and ledger supply, the
        // unchanged surplus requires the full owed amount to survive upgrade.
        reconcile(
            &f,
            &deposit,
            funded_custody,
            SEQUENCE,
            LEDGER_INDEX,
            &approval_surplus,
        );
        println!("upgrade preserved withdrawal {id}, hash {hash}, obligation {WITHDRAWAL}");

        if matches!(outcome, Outcome::Confirmed) {
            let pending = WithdrawalView {
                state: WithdrawalState::Submitted {
                    attempts: 2,
                    local_tx_hash: hash.clone(),
                    last_ledger_sequence: LEDGER_INDEX + LAST_LEDGER_BUFFER,
                    sequence: SEQUENCE,
                },
                ..submitted
            };
            // The validated account has advanced, but the transaction lookup
            // lags. The attempt counter counts these polls as well as the initial
            // submission; the ordered HTTP trace requires zero extra submits.
            f.timer_until(
                "withdrawal timer",
                WITHDRAWAL_INTERVAL,
                &[
                    ExpectedRpc {
                        url: PRIMARY_URL,
                        status: 200,
                        method: "tx",
                        respond: &|params| {
                            assert_eq!(params, &json!({"transaction":hash,"binary":false}));
                            json!({"result":{"error":"txnNotFound"}})
                        },
                    },
                    ExpectedRpc {
                        url: PRIMARY_URL,
                        status: 200,
                        method: "account_info",
                        respond: &|params| {
                            account_info(
                                params,
                                &deposit,
                                settled_custody,
                                SEQUENCE + 1,
                                PAID_LEDGER_INDEX,
                            )
                        },
                    },
                ],
                || status(&f, id) == pending,
            );
            checkpoint(
                &f,
                "timer lookup lag",
                burned_supply,
                WITHDRAWAL,
                APPROVAL_FEE,
                5,
            );
            assert_eq!(ledger_transactions(&f, 3), ledger_before_confirmation);
        }
    }

    let (state, ledger_length, drive_action) = match outcome {
        Outcome::Confirmed => (
            WithdrawalState::Confirmed {
                ledger_index: PAID_LEDGER_INDEX,
                tx_hash: hash.clone(),
            },
            3,
            format!("Confirmed({id})"),
        ),
        Outcome::FailedWithFee => (
            WithdrawalState::Refunded { block: 3 },
            4,
            format!("Refunded({id})"),
        ),
    };
    let terminal = WithdrawalView {
        id,
        destination: recipient,
        destination_tag: Some(DESTINATION_TAG),
        amount: Nat::from(WITHDRAWAL),
        state,
    };
    let confirmation_outcalls = [
        ExpectedRpc {
            url: PRIMARY_URL,
            status: 200,
            method: "tx",
            respond: &|params| {
                assert_eq!(params, &json!({"transaction":hash,"binary":false}));
                json!({"result":{"validated":true,"ledger_index":PAID_LEDGER_INDEX,"meta":{"TransactionResult":result}}})
            },
        },
        ExpectedRpc {
            url: PRIMARY_URL,
            status: 200,
            method: "account_info",
            respond: &|params| {
                account_info(
                    params,
                    &deposit,
                    settled_custody,
                    SEQUENCE + 1,
                    PAID_LEDGER_INDEX,
                )
            },
        },
    ];
    match confirmation {
        Confirmation::Manual => assert_eq!(drive(&f, &confirmation_outcalls), drive_action),
        Confirmation::AfterUpgrade => {
            f.timer_until(
                "withdrawal timer",
                WITHDRAWAL_INTERVAL,
                &confirmation_outcalls,
                || status(&f, id) == terminal,
            );
            println!("withdrawal timer settled {id} as {:?}", terminal.state);
        }
    }
    assert_eq!(status(&f, id), terminal);
    for _ in 0..2 {
        match confirmation {
            Confirmation::Manual => assert_eq!(drive(&f, &[]), "Idle"),
            Confirmation::AfterUpgrade => f.assert_quiet_timer_turn(WITHDRAWAL_INTERVAL),
        }
    }
    assert_eq!(status(&f, id), terminal);
    let settled_ledger = ledger_transactions(&f, ledger_length);
    assert_eq!(settled_ledger[..3], ledger_before_confirmation);
    if matches!(outcome, Outcome::FailedWithFee) {
        let refund = settled_ledger[3].mint.as_ref().expect("refund mint");
        assert_eq!(refund.to, user_account);
        assert_eq!(refund.amount, Nat::from(WITHDRAWAL));
    }
    checkpoint(
        &f,
        "settled",
        burned_supply + refunded,
        0,
        APPROVAL_FEE,
        expected_events,
    );

    // Burning the approval fee lowers ledger supply without taking any XRP
    // out of custody. A validated tec consumes the XRP fee without delivery.
    let extra_custody =
        settled_custody - (OPERATOR_CAPITAL + burned_supply + refunded - APPROVAL_FEE);
    let expected_surplus = match outcome {
        Outcome::Confirmed => APPROVAL_FEE,
        Outcome::FailedWithFee => APPROVAL_FEE - NETWORK_FEE,
    };
    assert_eq!(extra_custody, expected_surplus);
    reconcile(
        &f,
        &deposit,
        settled_custody,
        SEQUENCE + 1,
        PAID_LEDGER_INDEX,
        &format!("UnexplainedSurplus {{ surplus: {expected_surplus} }}"),
    );
    println!("{confirmation:?} {outcome:?}: payout={paid}, XRP fee={NETWORK_FEE}, refund={refunded}, one submit, one terminal lookup");
}

fn notify(f: &Fixture, hash: &str, expectations: &[ExpectedRpc<'_>]) -> NotifyResult {
    f.update::<Result<_, String>>(
        f.minter,
        f.user,
        "notify_deposit",
        encode_one(hash).unwrap(),
        expectations,
    )
    .expect("notify_deposit")
}

pub(crate) fn approve_withdrawal(f: &Fixture, amount: u64) -> Nat {
    f.update::<Result<Nat, ApproveError>>(
        f.ledger,
        f.user,
        "icrc2_approve",
        encode_one(ApproveArgs {
            from_subaccount: None,
            spender: Account::from(f.minter),
            amount: Nat::from(amount),
            expected_allowance: Some(Nat::from(0u64)),
            expires_at: None,
            fee: Some(Nat::from(APPROVAL_FEE)),
            memo: None,
            created_at_time: None,
        })
        .unwrap(),
        &[],
    )
    .expect("approve exact withdrawal amount plus separately charged fee")
}

pub(crate) fn request_withdrawal(
    f: &Fixture,
    amount: u64,
    destination: String,
    destination_tag: Option<u32>,
) -> u64 {
    f.update::<Result<WithdrawResult, String>>(
        f.minter,
        f.user,
        "withdraw_xrp",
        encode_one(WithdrawArg {
            amount: Nat::from(amount),
            destination,
            destination_tag,
        })
        .unwrap(),
        &[],
    )
    .unwrap()
    .withdrawal_id
}

pub(crate) fn drive(f: &Fixture, expectations: &[ExpectedRpc<'_>]) -> String {
    f.update::<Result<_, String>>(
        f.minter,
        f.governance,
        "drive_withdrawals",
        no_args(),
        expectations,
    )
    .expect("drive_withdrawals")
}

pub(crate) fn status(f: &Fixture, id: u64) -> WithdrawalView {
    f.query::<Option<_>>(
        f.minter,
        f.user,
        "get_withdrawal_status",
        encode_one(id).unwrap(),
    )
    .expect("registered withdrawal")
}

pub(crate) fn ledger_transactions(f: &Fixture, count: usize) -> Vec<Transaction> {
    let log: GetTransactionsResponse = f.query(
        f.ledger,
        f.user,
        "get_transactions",
        encode_one(GetTransactionsRequest {
            start: Nat::from(0u64),
            length: Nat::from(10u64),
        })
        .unwrap(),
    );
    assert_eq!(log.first_index, Nat::from(0u64));
    assert_eq!(log.log_length, Nat::from(count as u64));
    assert!(log.archived_transactions.is_empty());
    assert_eq!(log.transactions.len(), count);
    log.transactions
}

fn checkpoint(f: &Fixture, label: &str, derived: u64, owed: u64, approval_fees: u64, events: u64) {
    let supply = derived - approval_fees;
    assert_eq!(f.balance(f.user), Nat::from(supply), "{label} wallet");
    assert_eq!(
        f.balance(f.minter),
        Nat::from(0u64),
        "{label} minting account"
    );
    assert_eq!(f.supply(), Nat::from(supply), "{label} ledger supply");
    let info = f.minter_info();
    assert_eq!(
        info.derived_supply,
        Nat::from(derived),
        "{label} event-derived supply"
    );
    assert_eq!(info.event_count, events, "{label} event count");
    assert_eq!(
        info.quarantined_drops,
        Nat::from(0u64),
        "{label} quarantine"
    );
    assert_eq!(info.consecutive_breaches, 0, "{label} reconcile breaches");
    assert!(
        !info.halted && !info.operator_hold,
        "{label} minter availability"
    );
    println!("{label}: wallet={supply}, supply={supply}, event-derived={derived}, expected owed={owed}, quarantined=0, pending mints=0");
}

fn reconcile(
    f: &Fixture,
    deposit: &DepositInfo,
    balance: u64,
    sequence: u32,
    index: u32,
    expected: &str,
) {
    let verdict = f
        .update::<Result<String, String>>(
            f.minter,
            f.governance,
            "force_reconcile",
            no_args(),
            &[ExpectedRpc {
                url: PRIMARY_URL,
                status: 200,
                method: "account_info",
                respond: &|params| account_info(params, deposit, balance, sequence, index),
            }],
        )
        .unwrap();
    assert_eq!(verdict, expected);
    println!("reconcile: mocked custody={balance}, operator capital={OPERATOR_CAPITAL}, {verdict}");
}

fn account_info(
    params: &Value,
    deposit: &DepositInfo,
    balance: u64,
    sequence: u32,
    index: u32,
) -> Value {
    assert_eq!(
        params,
        &json!({"account":deposit.custody_address,"ledger_index":"validated","strict":true})
    );
    json!({"result":{"account_data":{"Balance":balance.to_string(),"Sequence":sequence},"ledger_index":index}})
}

fn inspect_payment(params: &Value, custody: &str, recipient: &str) -> String {
    let blob = hex::decode(params["tx_blob"].as_str().expect("signed Payment blob")).unwrap();
    // The canonical tail is two AccountIDs (44 bytes), followed backwards by
    // the signature field (66 bytes) and the signing key's 33-byte value.
    let key_offset = blob
        .len()
        .checked_sub(44 + 66 + 33)
        .expect("canonical Payment tail");
    let signing_pub_key: [u8; 33] = blob[key_offset..key_offset + 33].try_into().unwrap();
    assert_eq!(signing_pub_key[0], 0xED);
    let ed25519: [u8; 32] = signing_pub_key[1..].try_into().unwrap();
    assert_eq!(classic_address_from_ed25519_pubkey(&ed25519), custody);
    let signature = &blob[key_offset + 35..key_offset + 99];
    let payment = Payment {
        account: account_id_from_classic_address(custody).unwrap(),
        destination: account_id_from_classic_address(recipient).unwrap(),
        amount_drops: WITHDRAWAL - NETWORK_FEE,
        fee_drops: NETWORK_FEE,
        sequence: SEQUENCE,
        last_ledger_sequence: LEDGER_INDEX + LAST_LEDGER_BUFFER,
        destination_tag: Some(DESTINATION_TAG),
        signing_pub_key,
    };
    assert_eq!(serialize_signed(&payment, signature), blob);
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, ed25519)
        .verify(&signing_message(&serialize_unsigned(&payment)), signature)
        .expect("PocketIC local Ed25519 signature");
    let hash = hex::encode_upper(tx_hash(&blob));
    println!(
        "mock submit: payment={}, fee={}, hash={hash}",
        payment.amount_drops, payment.fee_drops
    );
    hash
}
