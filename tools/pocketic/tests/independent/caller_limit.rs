use super::{notify_from_both, payment, DELIVERED};
use crate::accounting::ledger_transactions;
use crate::common::{Fixture, NotifyResult};
use candid::{encode_one, Nat, Principal};
use icrc_ledger_types::icrc1::account::Account;
use serde_json::json;
use std::time::Duration;

// Public endpoint contract from crates/minter/src/guard.rs.
const ADMITTED_PER_WINDOW: usize = 8;
const WINDOW: Duration = Duration::from_secs(60);

#[test]
fn xrp19_notify_deposit_limits_each_caller_and_recovers_after_expiry() {
    let f = Fixture::install();
    let first_caller = f.user;
    let second_caller = Principal::self_authenticating(b"local PocketIC second wallet");
    let first_deposit = f.deposit_info_for(first_caller);
    let second_deposit = f.deposit_info_for(second_caller);
    assert_eq!(
        first_deposit.custody_address,
        second_deposit.custody_address
    );
    assert_ne!(
        first_deposit.destination_tag,
        second_deposit.destination_tag
    );

    let first_hash = "ab".repeat(32);
    let second_hash = "cd".repeat(32);
    let fresh_hash = "ef".repeat(32);
    let first_payment = payment(&first_deposit, &first_hash, true);
    let second_payment = payment(&second_deposit, &second_hash, true);
    let pending = json!({"result": {"error": "txnNotFound"}});
    let before = f.minter_info();
    assert_eq!(f.supply(), Nat::from(0u64));

    for _ in 0..ADMITTED_PER_WINDOW {
        // A validates the payment, so every allowed attempt must read B.
        // B's missing transaction keeps the same hash pending and retryable.
        assert_eq!(
            notify_from_both(&f, first_caller, &first_deposit, &first_hash, 200, &pending),
            Ok(NotifyResult::Pending)
        );
    }
    println!("caller A: eight admitted notifications, sixteen provider reads, no mint");

    // Neither a retry nor a fresh hash may start provider work once A
    // reaches its allowance. The empty mock script fails on any HTTP outcall.
    for hash in [&first_hash, &fresh_hash] {
        assert_eq!(
            notify_without_reads(&f, first_caller, hash),
            NotifyResult::Pending
        );
    }
    f.assert_quiet_rounds("rate-limited caller");
    assert_eq!(f.minter_info(), before);
    assert_eq!(f.supply(), Nat::from(0u64));
    assert_eq!(f.balance(first_caller), Nat::from(0u64));
    assert_eq!(f.balance(second_caller), Nat::from(0u64));

    f.pic.advance_time(WINDOW - Duration::from_secs(1));
    assert_eq!(
        notify_without_reads(&f, first_caller, &first_hash),
        NotifyResult::Pending
    );
    f.assert_quiet_rounds("rate limit just before expiry");
    println!("caller A: exhausted and still pending at 59 seconds, zero additional provider reads");

    let second_mint = NotifyResult::Minted {
        block: 0,
        drops: Nat::from(DELIVERED),
    };
    assert_eq!(
        notify_from_both(
            &f,
            second_caller,
            &second_deposit,
            &second_hash,
            200,
            &second_payment
        ),
        Ok(second_mint)
    );
    assert_eq!(f.balance(first_caller), Nat::from(0u64));
    assert_eq!(f.balance(second_caller), Nat::from(DELIVERED));
    assert_eq!(f.supply(), Nat::from(DELIVERED));
    println!("caller B: two provider reads and one mint while caller A remains limited");

    f.pic.advance_time(Duration::from_secs(1));
    let first_mint = NotifyResult::Minted {
        block: 1,
        drops: Nat::from(DELIVERED),
    };
    assert_eq!(
        notify_from_both(
            &f,
            first_caller,
            &first_deposit,
            &first_hash,
            200,
            &first_payment
        )
        .unwrap(),
        first_mint
    );
    let transactions = ledger_transactions(&f, 2);
    for (entry, owner) in transactions.iter().zip([second_caller, first_caller]) {
        let mint = entry
            .mint
            .as_ref()
            .expect("one mint to each registered account");
        assert_eq!(mint.to, Account::from(owner));
        assert_eq!(mint.amount, Nat::from(DELIVERED));
    }

    // Both the original caller and a different caller see the same terminal
    // result for the now-credited hash. Neither gets a new mint.
    for caller in [first_caller, second_caller] {
        assert_eq!(
            notify_without_reads(&f, caller, &first_hash.to_ascii_uppercase()),
            first_mint
        );
    }
    f.assert_quiet_rounds("cached notifications");
    assert_eq!(ledger_transactions(&f, 2), transactions);
    assert_eq!(f.balance(first_caller), Nat::from(DELIVERED));
    assert_eq!(f.balance(second_caller), Nat::from(DELIVERED));
    assert_eq!(f.balance(f.minter), Nat::from(0u64));
    assert_eq!(f.supply(), Nat::from(2 * DELIVERED));
    let info = f.minter_info();
    assert_eq!(info.event_count, 2);
    assert_eq!(info.derived_supply, Nat::from(2 * DELIVERED));
    assert_eq!(info.quarantined_drops, Nat::from(0u64));
    println!("caller A: same hash credited once after 60 seconds, repeat calls returned block 1 with zero reads and no new credit");
}

fn notify_without_reads(f: &Fixture, caller: Principal, hash: &str) -> NotifyResult {
    f.update::<Result<_, String>>(
        f.minter,
        caller,
        "notify_deposit",
        encode_one(hash).unwrap(),
        &[],
    )
    .unwrap()
}
