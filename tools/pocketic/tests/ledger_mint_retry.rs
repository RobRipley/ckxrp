use std::time::Duration;

use candid::{decode_one, encode_one, Nat, Principal};
use icrc_ledger_types::{
    icrc1::{
        account::Account,
        transfer::{Memo, TransferArg, TransferError},
    },
    icrc3::transactions::{GetTransactionsRequest, GetTransactionsResponse, Mint},
};
use pocket_ic::Time;

use crate::common::{install_stock_ledger, no_args, pocket_ic_builder};

#[test]
fn xrp30_stock_ledger_mint_retry_deduplicates_only_with_original_timestamp() {
    const AMOUNT: u64 = 8_000_000;
    const ORIGINAL_TIME: u64 = 1_800_000_000_000_000_000;

    let pic = pocket_ic_builder().with_application_subnet().build();
    pic.set_time(Time::from_nanos_since_unix_epoch(ORIGINAL_TIME));
    let ledger = pic.create_canister();
    let mint_authority = Principal::self_authenticating(b"XRP-30 local mint authority");
    let recipient = Account::from(Principal::self_authenticating(b"XRP-30 local recipient"));
    install_stock_ledger(&pic, ledger, Account::from(mint_authority), mint_authority);

    let read = |method, args| {
        pic.query_call(ledger, Principal::anonymous(), method, args)
            .unwrap_or_else(|err| panic!("{method}: {err:?}"))
    };
    let balance = |account| -> Nat {
        decode_one(&read("icrc1_balance_of", encode_one(account).unwrap())).unwrap()
    };
    let supply = || -> Nat { decode_one(&read("icrc1_total_supply", no_args())).unwrap() };
    let mints = |count: usize| -> Vec<Mint> {
        let args = GetTransactionsRequest {
            start: Nat::from(0u8),
            length: Nat::from(3u8),
        };
        let log: GetTransactionsResponse =
            decode_one(&read("get_transactions", encode_one(args).unwrap())).unwrap();
        assert_eq!(log.first_index, Nat::from(0u8));
        assert_eq!(log.log_length, Nat::from(count));
        assert_eq!(log.transactions.len(), count);
        assert!(log.archived_transactions.is_empty());
        log.transactions
            .into_iter()
            .map(|entry| {
                assert_eq!(entry.kind, "mint");
                entry.mint.expect("stock ledger mint record")
            })
            .collect()
    };
    let assert_balances = |expected| {
        let expected = Nat::from(expected);
        assert_eq!(balance(recipient), expected);
        assert_eq!(supply(), expected);
        assert_eq!(balance(Account::from(mint_authority)), Nat::from(0u8));
    };
    let mint = |args: Vec<u8>| -> Result<Nat, TransferError> {
        let result = pic
            .update_call(ledger, mint_authority, "icrc1_transfer", args)
            .expect("local ledger icrc1_transfer reply");
        assert!(pic.get_canister_http().is_empty());
        decode_one(&result).unwrap()
    };

    assert_balances(0u64);
    mints(0);
    let original = TransferArg {
        from_subaccount: None,
        to: recipient,
        fee: None,
        memo: Some(Memo::from(vec![0x30; 32])),
        amount: Nat::from(AMOUNT),
        created_at_time: Some(ORIGINAL_TIME),
    };
    let original_args = encode_one(&original).unwrap();
    let first_reply = mint(original_args.clone());
    assert_eq!(first_reply, Ok(Nat::from(0u8)));
    assert_balances(AMOUNT);
    let first_log = mints(1);
    assert_eq!(first_log[0].to, recipient);
    assert_eq!(first_log[0].amount, original.amount);
    assert_eq!(first_log[0].memo, original.memo);
    assert_eq!(first_log[0].created_at_time, original.created_at_time);
    println!("XRP-30 original timestamp {ORIGINAL_TIME}: {first_reply:?}, balance and supply {AMOUNT}, one mint block");

    // Both retries occur after this clock advance. Only the second retry changes
    // the wire timestamp. Keep the original reply as an oracle for block identity.
    pic.advance_time(Duration::from_secs(1));
    let fresh_time = pic.get_time().as_nanos_since_unix_epoch();
    assert!(fresh_time > ORIGINAL_TIME);
    let exact_retry = mint(original_args);
    assert_eq!(
        exact_retry,
        Err(TransferError::Duplicate {
            duplicate_of: Nat::from(0u8),
        })
    );
    assert_balances(AMOUNT);
    assert_eq!(mints(1), first_log);
    println!("XRP-30 unchanged timestamp {ORIGINAL_TIME}: {exact_retry:?}, balance and supply {AMOUNT}, one mint block");

    let changed = TransferArg {
        created_at_time: Some(fresh_time),
        ..original
    };
    let changed_retry = mint(encode_one(&changed).unwrap());
    assert_eq!(changed_retry, Ok(Nat::from(1u8)));
    assert_balances(2 * AMOUNT);
    assert_eq!(
        mints(2),
        [
            first_log[0].clone(),
            Mint {
                created_at_time: Some(fresh_time),
                ..first_log[0].clone()
            },
        ]
    );
    println!("XRP-30 changed timestamp {fresh_time}: {changed_retry:?}, balance and supply {}, two mint blocks", 2 * AMOUNT);
}
