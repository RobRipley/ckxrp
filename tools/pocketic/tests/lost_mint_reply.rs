#[cfg(feature = "independent-acceptance")]
mod legacy_pending_upgrade;

use std::time::Duration;

use candid::{encode_one, Nat};
use icrc_ledger_types::icrc1::{
    account::Account,
    transfer::{Memo, TransferArg, TransferError},
};
use serde_json::json;

use crate::accounting::ledger_transactions;
use crate::common::{no_args, DepositInfo, ExpectedRpc, Fixture, NotifyResult};
#[cfg(not(feature = "independent-acceptance"))]
use crate::common::{LEDGER_INDEX, PRIMARY_URL as RESERVE_PRIMARY};
#[cfg(feature = "independent-acceptance")]
use crate::independent::{notify_with_pair, payment, DELIVERED, RESERVE_PRIMARY};

type MintAttempt = (TransferArg, Result<Nat, TransferError>);

#[derive(Clone, Copy)]
enum Evidence {
    Original,
    #[cfg(not(feature = "independent-acceptance"))]
    NotFound,
    #[cfg(feature = "independent-acceptance")]
    Disagreement,
    #[cfg(feature = "independent-acceptance")]
    AgreedChangedAmount,
}

#[cfg(not(feature = "independent-acceptance"))]
const DELIVERED: u64 = 8_000_000;

#[cfg(not(feature = "independent-acceptance"))]
#[test]
fn xrp32_default_deposit_recovers_one_mint_after_lost_reply_and_pending_evidence() {
    recover_after_lost_reply("XRP-32", 0x32);
}

#[cfg(feature = "independent-acceptance")]
#[test]
fn xrp39_paired_mint_intent_survives_upgrade_and_conflicting_evidence() {
    recover_after_lost_reply("XRP-39", 0x39);
}

fn recover_after_lost_reply(label: &str, hash_byte: u8) {
    let f = Fixture::install_with_mint_reply_relay();
    let relay = f.minter_info().ledger_id;
    assert_ne!(relay, f.ledger);
    assert_eq!(
        f.query::<Option<Account>>(f.ledger, f.user, "icrc1_minting_account", no_args()),
        Some(Account::from(relay))
    );
    let deposit = f.deposit_info();
    let hash = format!("{hash_byte:02x}").repeat(32);

    let attempts = || f.query::<Vec<MintAttempt>>(relay, f.user, "mint_attempts", no_args());
    let checkpoint = |blocks, supply, events, derived| {
        let info = f.minter_info();
        assert_eq!(info.event_count, events);
        assert_eq!(info.derived_supply, Nat::from(derived));
        assert_eq!(info.quarantined_drops, Nat::from(0u8));
        assert!(!info.halted);
        assert_eq!(f.balance(f.user), Nat::from(supply));
        assert_eq!(f.supply(), Nat::from(supply));
        assert_eq!(f.balance(relay), Nat::from(0u8));
        ledger_transactions(&f, blocks)
    };

    checkpoint(0, 0u64, 0, 0u64);
    assert!(attempts().is_empty());
    let first = notify_with_evidence(&f, &deposit, &hash, Evidence::Original).unwrap_err();
    assert!(
        first.contains("XRP-32 relay withheld the committed mint reply"),
        "{first}"
    );
    let first_blocks = checkpoint(1, DELIVERED, 0, 0);
    let mint = first_blocks[0]
        .mint
        .as_ref()
        .expect("real stock ledger mint");
    let first_attempts = attempts();
    let [(first_arg, first_reply)] = first_attempts.as_slice() else {
        panic!("expected one forwarded mint: {first_attempts:?}");
    };
    assert_eq!(first_reply, &Ok(Nat::from(0u8)));
    assert_eq!(first_arg.to, Account::from(f.user));
    assert_eq!(first_arg.amount, Nat::from(DELIVERED));
    assert_eq!(first_arg.memo, Some(Memo::from(vec![hash_byte; 32])));
    assert_eq!(mint.to, first_arg.to);
    assert_eq!(mint.amount, first_arg.amount);
    assert_eq!(mint.memo, first_arg.memo);
    assert_eq!(mint.created_at_time, first_arg.created_at_time);
    let created_at_time = mint.created_at_time.expect("original mint timestamp");
    println!("{label} lost reply: stock ledger block 0 at timestamp {created_at_time}, balance and supply {DELIVERED}, zero minter events");

    #[cfg(feature = "independent-acceptance")]
    {
        f.upgrade_minter();
        assert_eq!(f.minter_info().ledger_id, relay);
        assert_eq!(f.deposit_info(), deposit);
        assert_eq!(attempts(), first_attempts);
        assert_eq!(checkpoint(1, DELIVERED, 0, 0), first_blocks);
        println!("{label} same-Wasm upgrade: same deposit route and committed ledger block; zero minter events");
    }

    #[cfg(not(feature = "independent-acceptance"))]
    let conflicts = [(Evidence::NotFound, "provider returned txnNotFound")];
    #[cfg(feature = "independent-acceptance")]
    let conflicts = [
        (
            Evidence::Disagreement,
            "providers disagreed by one delivered drop",
        ),
        (
            Evidence::AgreedChangedAmount,
            "both providers agreed on 7999999 drops, one below the committed mint",
        ),
    ];
    for &(evidence, description) in &conflicts {
        age_claim(&f, &deposit, label);
        assert_eq!(
            notify_with_evidence(&f, &deposit, &hash, evidence),
            Ok(NotifyResult::Pending),
            "{description}"
        );
        assert_eq!(attempts(), first_attempts, "{description}: no ledger call");
        assert_eq!(checkpoint(1, DELIVERED, 0, 0), first_blocks);
        #[cfg(not(feature = "independent-acceptance"))]
        {
            // The fresh pending claim returns without another provider or ledger call.
            assert_eq!(notify_cached(&f, &hash), Ok(NotifyResult::Pending));
            assert_eq!(attempts(), first_attempts);
        }
        println!("{label} pending after {description}: one total ledger request, block 0, balance and supply {DELIVERED}, zero minter events");
    }

    age_claim(&f, &deposit, label);
    let retry_time = f.pic.get_time().as_nanos_since_unix_epoch();
    let elapsed = Duration::from_secs(300 * (conflicts.len() as u64 + 1));
    assert!(retry_time - created_at_time >= elapsed.as_nanos() as u64);
    let expected = Ok(NotifyResult::Minted {
        block: 0,
        drops: Nat::from(DELIVERED),
    });
    assert_eq!(
        notify_with_evidence(&f, &deposit, &hash, Evidence::Original),
        expected
    );
    let settled = attempts();
    assert_eq!(
        settled,
        [
            (first_arg.clone(), Ok(Nat::from(0u8))),
            (
                first_arg.clone(),
                Err(TransferError::Duplicate {
                    duplicate_of: Nat::from(0u8),
                }),
            ),
        ],
        "real driver retries the exact mint arguments, including created_at_time"
    );
    assert_eq!(checkpoint(1, DELIVERED, 1, DELIVERED), first_blocks);
    assert_eq!(notify_cached(&f, &hash), expected);
    assert_eq!(attempts(), settled);
    assert_eq!(checkpoint(1, DELIVERED, 1, DELIVERED), first_blocks);
    println!("{label} successful retry at replica time {retry_time}: reused timestamp {created_at_time}, real ledger Duplicate of block 0, one credit and one minter mint event; repeat notify was cached");
}

fn age_claim(f: &Fixture, deposit: &DepositInfo, label: &str) {
    // At the five-minute claim lease boundary, the reserve timer also runs.
    // Simulate an unavailable reserve read so it cannot change breach state.
    f.timer_until(
        label,
        Duration::from_secs(301),
        &[ExpectedRpc {
            url: RESERVE_PRIMARY,
            method: "account_info",
            status: 503,
            respond: &|params| {
                assert_eq!(params, &json!({"account":deposit.custody_address,"ledger_index":"validated","strict":true}));
                json!({"result":{"error":"tooBusy"}})
            },
        }],
        || true,
    );
    f.assert_quiet_rounds(label);
}

fn notify_cached(f: &Fixture, hash: &str) -> Result<NotifyResult, String> {
    f.update(
        f.minter,
        f.user,
        "notify_deposit",
        encode_one(hash).unwrap(),
        &[],
    )
}

#[cfg(feature = "independent-acceptance")]
fn notify_with_evidence(
    f: &Fixture,
    deposit: &DepositInfo,
    hash: &str,
    evidence: Evidence,
) -> Result<NotifyResult, String> {
    let mut primary = payment(deposit, hash, false);
    let mut secondary = payment(deposit, hash, true);
    let changed = json!((DELIVERED - 1).to_string());
    match evidence {
        Evidence::Original => {}
        Evidence::Disagreement => secondary["result"]["meta"]["delivered_amount"] = changed,
        Evidence::AgreedChangedAmount => {
            primary["result"]["meta"]["delivered_amount"] = changed.clone();
            secondary["result"]["meta"]["delivered_amount"] = changed;
        }
    }
    notify_with_pair(f, f.user, hash, &primary, 200, &secondary)
}

#[cfg(not(feature = "independent-acceptance"))]
fn notify_with_evidence(
    f: &Fixture,
    deposit: &DepositInfo,
    hash: &str,
    evidence: Evidence,
) -> Result<NotifyResult, String> {
    f.update(
        f.minter,
        f.user,
        "notify_deposit",
        encode_one(hash).unwrap(),
        &[ExpectedRpc::primary("tx", &|params| {
            assert_eq!(params, &json!({"transaction":hash,"binary":false}));
            if matches!(evidence, Evidence::NotFound) {
                return json!({"result":{"error":"txnNotFound"}});
            }
            json!({"result":{
                "hash":hash,
                "validated":true,
                "ledger_index":LEDGER_INDEX,
                "tx_json":{
                    "TransactionType":"Payment",
                    "Account":xrpl_core::classic_address_from_account_id(&[0x32; 20]),
                    "Destination":deposit.custody_address,
                    "DestinationTag":deposit.destination_tag,
                    "Amount":DELIVERED.to_string()
                },
                "meta":{"TransactionResult":"tesSUCCESS","delivered_amount":DELIVERED.to_string()}
            }})
        })],
    )
}
