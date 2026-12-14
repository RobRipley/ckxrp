mod accounting;
mod common;
#[cfg(feature = "independent-acceptance")]
mod independent;
mod ledger_mint_retry;
#[cfg(feature = "mint-reply-acceptance")]
mod lost_mint_reply;
mod reserve_snapshot;

use candid::{encode_one, CandidType, Deserialize, Nat, Principal};
use common::{
    no_args, ExpectedRpc, Fixture, NotifyResult, APPROVAL_FEE, LEDGER_INDEX, NETWORK_FEE,
    OPERATOR_CAPITAL, SEQUENCE,
};
use icrc_ledger_types::icrc1::account::Account;
use serde_json::json;

#[derive(CandidType, Deserialize)]
struct Standard {
    name: String,
    url: String,
}

#[test]
fn xrp02_install_and_endpoints() {
    let f = Fixture::install();

    let minting_account: Option<Account> =
        f.query(f.ledger, f.user, "icrc1_minting_account", no_args());
    assert_eq!(minting_account, Some(Account::from(f.minter)));
    assert!(f.query::<bool>(f.ledger, f.user, "is_ledger_ready", no_args()));
    assert_eq!(
        f.query::<String>(f.ledger, f.user, "icrc1_symbol", no_args()),
        "ckXRP"
    );
    assert_eq!(
        f.query::<u8>(f.ledger, f.user, "icrc1_decimals", no_args()),
        6
    );
    assert_eq!(
        f.query::<Nat>(f.ledger, f.user, "icrc1_fee", no_args()),
        Nat::from(APPROVAL_FEE)
    );
    let standards: Vec<Standard> =
        f.query(f.ledger, f.user, "icrc1_supported_standards", no_args());
    for standard in ["ICRC-1", "ICRC-2", "ICRC-3"] {
        assert!(
            standards.iter().any(|s| s.name == standard),
            "missing {standard}"
        );
    }
    assert_eq!(f.balance(f.user), Nat::from(0u64));
    assert_eq!(f.balance(f.minter), Nat::from(0u64));
    assert_eq!(f.supply(), Nat::from(0u64));

    let info = f.minter_info();
    assert_eq!(info.ledger_id, f.ledger);
    assert_eq!(info.fee_drops, NETWORK_FEE);
    assert_eq!(info.decimals, 6);
    assert_eq!(info.custody_address, None);
    let deposit = f.deposit_info();
    assert_ne!(deposit.destination_tag, 0);
    xrpl_core::address::account_id_from_classic_address(&deposit.custody_address)
        .expect("classic custody address");
    assert_eq!(f.deposit_info(), deposit);
    let info = f.minter_info();
    assert_eq!(info.registered_tags, 1);
    assert_eq!(info.custody_address, Some(deposit.custody_address.clone()));

    let tx_hash = "01".repeat(32);
    let pending = f
        .update::<Result<NotifyResult, String>>(
            f.minter,
            f.user,
            "notify_deposit",
            encode_one(&tx_hash).unwrap(),
            &[ExpectedRpc::primary("tx", &|params| {
                assert_eq!(params, &json!({"transaction": tx_hash, "binary": false}));
                json!({"result":{"error":"txnNotFound"}})
            })],
        )
        .unwrap();
    assert_eq!(pending, NotifyResult::Pending);

    let anonymous = Principal::anonymous();
    assert!(f
        .update::<Result<String, String>>(f.minter, anonymous, "force_reconcile", no_args(), &[],)
        .is_err());
    let verdict = f.update::<Result<String, String>>(
        f.minter, f.governance, "force_reconcile", no_args(),
        &[ExpectedRpc::primary("account_info", &|params| {
            assert_eq!(params, &json!({"account": deposit.custody_address, "ledger_index": "validated", "strict": true}));
            json!({"result":{"account_data":{"Balance":OPERATOR_CAPITAL.to_string(),"Sequence":SEQUENCE},"ledger_index":LEDGER_INDEX}})
        })],
    ).unwrap();
    assert_eq!(verdict, "Ok");
    assert_eq!(f.balance(f.user), Nat::from(0u64));
    assert_eq!(f.supply(), Nat::from(0u64));
    println!("XRP-02: stock ledger ICRC-1/2/3, zero balance and supply, local tag, pending deposit, clean reconcile");
}
