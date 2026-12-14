use candid::{Nat, Principal};
use icrc_ledger_types::icrc1::{account::Account, transfer::Memo};

use crate::accounting::ledger_transactions;
use crate::common::{no_args, read_artifact, Fixture, NotifyResult};
use crate::independent::{notify_from_both, payment, DELIVERED};

use super::{age_claim, notify_cached, notify_with_evidence, Evidence, MintAttempt};

#[test]
fn xrp41_forward_upgrade_holds_legacy_pending_mint_and_accepts_new_deposit() {
    const HOLD: &str =
        "legacy pending deposit has unresolved mint history; governance review required";
    let f = Fixture::install_with_mint_reply_relay();
    let deposit = f.deposit_info();
    let relay = f.minter_info().ledger_id;
    assert_ne!(relay, f.ledger);
    assert_eq!(
        f.query::<Option<Account>>(f.ledger, f.user, "icrc1_minting_account", no_args()),
        Some(Account::from(relay))
    );
    let legacy_hash = "41".repeat(32);
    let attempts = || f.query::<Vec<MintAttempt>>(relay, f.user, "mint_attempts", no_args());
    assert!(attempts().is_empty());
    ledger_transactions(&f, 0);
    assert_eq!(f.balance(f.user), Nat::from(0u8));
    assert_eq!(f.supply(), Nat::from(0u8));
    let first = notify_with_evidence(&f, &deposit, &legacy_hash, Evidence::Original).unwrap_err();
    assert!(first.contains("XRP-32 relay withheld the committed mint reply"));

    let original_blocks = ledger_transactions(&f, 1);
    let original_attempts = attempts();
    let [(original_arg, original_reply)] = original_attempts.as_slice() else {
        panic!("expected one committed legacy mint: {original_attempts:?}");
    };
    assert_eq!(original_reply, &Ok(Nat::from(0u8)));
    assert_eq!(original_arg.to, Account::from(f.user));
    assert_eq!(original_arg.memo, Some(Memo::from(vec![0x41; 32])));
    assert_eq!(original_arg.amount, Nat::from(DELIVERED));
    let mint = original_blocks[0].mint.as_ref().expect("legacy mint block");
    let original_time = mint.created_at_time.expect("legacy mint timestamp");
    assert_eq!(mint.to, original_arg.to);
    assert_eq!(mint.memo, original_arg.memo);
    assert_eq!(mint.amount, original_arg.amount);
    assert_eq!(original_arg.created_at_time, Some(original_time));

    let assert_original_balance = || assert_eq!(f.balance(f.user), Nat::from(DELIVERED));
    let assert_unresolved = || {
        let info = f.minter_info();
        assert_eq!(info.ledger_id, relay);
        assert_eq!(info.event_count, 0);
        assert_eq!(info.derived_supply, Nat::from(0u8));
        assert_eq!(info.quarantined_drops, Nat::from(0u8));
        assert!(!info.halted);
        assert_eq!(attempts(), original_attempts);
        assert_eq!(ledger_transactions(&f, 1), original_blocks);
        assert_eq!(f.supply(), Nat::from(DELIVERED));
        assert_original_balance();
    };
    assert_eq!(notify_cached(&f, &legacy_hash), Ok(NotifyResult::Pending));
    assert_unresolved();
    println!("XRP-41 pre-binding mint: original timestamp {original_time}, stock block 0, balance and supply {DELIVERED}, legacy notify Pending with zero minter events");

    f.upgrade_minter_with_wasm(read_artifact("CKXRP_UPGRADE_MINTER_WASM"));
    assert_eq!(f.deposit_info(), deposit);
    assert_eq!(notify_cached(&f, &legacy_hash), Ok(NotifyResult::Pending));
    assert_unresolved();
    age_claim(&f, &deposit, "XRP-41 lease expiry");
    assert!(f.pic.get_time().as_nanos_since_unix_epoch() - original_time >= 300_000_000_000);
    // No expected outcalls. The harness fails if the held request starts a provider read.
    assert_eq!(notify_cached(&f, &legacy_hash), Err(HOLD.into()));
    f.assert_quiet_rounds("XRP-41 held legacy hash");
    assert_unresolved();
    println!("XRP-41 after forward upgrade and lease expiry: {HOLD}; zero new provider or ledger requests, zero events and quarantine, original route and balance retained");

    let new_user = Principal::self_authenticating(b"XRP-41 unrelated local depositor");
    let new_deposit = f.deposit_info_for(new_user);
    assert_eq!(new_deposit.custody_address, deposit.custody_address);
    assert_ne!(new_deposit.destination_tag, deposit.destination_tag);
    assert_eq!(f.balance(new_user), Nat::from(0u8));
    let new_hash = "42".repeat(32);
    assert_eq!(
        notify_from_both(
            &f,
            new_user,
            &new_deposit,
            &new_hash,
            200,
            &payment(&new_deposit, &new_hash, true),
        ),
        Ok(NotifyResult::Minted {
            block: 1,
            drops: Nat::from(DELIVERED),
        })
    );
    let settled_attempts = attempts();
    assert_eq!(settled_attempts.len(), 2);
    assert_eq!(settled_attempts[0], original_attempts[0]);
    let (new_arg, new_reply) = &settled_attempts[1];
    assert_eq!(new_reply, &Ok(Nat::from(1u8)));
    assert_eq!(new_arg.to, Account::from(new_user));
    assert_eq!(new_arg.memo, Some(Memo::from(vec![0x42; 32])));
    assert_eq!(new_arg.amount, Nat::from(DELIVERED));
    let settled_blocks = ledger_transactions(&f, 2);
    assert_eq!(settled_blocks[0], original_blocks[0]);
    let new_mint = settled_blocks[1]
        .mint
        .as_ref()
        .expect("unrelated mint block");
    assert_eq!(new_mint.to, new_arg.to);
    assert_eq!(new_mint.memo, new_arg.memo);
    assert_eq!(new_mint.amount, new_arg.amount);
    assert_eq!(new_mint.created_at_time, new_arg.created_at_time);
    assert_original_balance();
    assert_eq!(f.balance(new_user), Nat::from(DELIVERED));
    assert_eq!(f.supply(), Nat::from(DELIVERED * 2));
    assert_eq!(f.deposit_info(), deposit);
    assert_eq!(notify_cached(&f, &legacy_hash), Err(HOLD.into()));
    assert_eq!(attempts(), settled_attempts);
    assert_eq!(ledger_transactions(&f, 2), settled_blocks);
    let info = f.minter_info();
    assert_eq!(info.event_count, 1);
    assert_eq!(info.derived_supply, Nat::from(DELIVERED));
    assert_eq!(info.quarantined_drops, Nat::from(0u8));
    assert!(!info.halted);
    println!("XRP-41 unrelated deposit settled at block 1: both balances {DELIVERED}, stock supply {}, one mint event and {DELIVERED} derived supply; legacy hash still held", DELIVERED * 2);
}
