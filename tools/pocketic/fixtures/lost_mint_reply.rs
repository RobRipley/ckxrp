//! Disposable PocketIC relay. It forwards the real mint to the stock ledger,
//! then rejects the first successful reply to the minter after recording it.

use std::cell::{Cell, RefCell};

use candid::{Nat, Principal};
use ic_cdk::api::call::{call, reject, reply};
use icrc_ledger_types::icrc1::transfer::{TransferArg, TransferError};

type MintReply = Result<Nat, TransferError>;
type MintAttempt = (TransferArg, MintReply);

thread_local! {
    static CONFIG: Cell<Option<(Principal, Principal)>> = const { Cell::new(None) };
    static ATTEMPTS: RefCell<Vec<MintAttempt>> = const { RefCell::new(Vec::new()) };
}

#[ic_cdk::init]
fn init(stock_ledger: Principal, minter: Principal) {
    CONFIG.set(Some((stock_ledger, minter)));
}

#[ic_cdk::update(manual_reply = true)]
async fn icrc1_transfer(arg: TransferArg) {
    let (stock_ledger, minter) = CONFIG.get().expect("initialized relay");
    assert_eq!(ic_cdk::caller(), minter, "only the local test minter");
    let (result,): (MintReply,) = call(stock_ledger, "icrc1_transfer", (arg.clone(),))
        .await
        .expect("stock ledger call completed");
    let first = ATTEMPTS.with_borrow_mut(|attempts| {
        attempts.push((arg, result.clone()));
        attempts.len() == 1
    });
    if first && result.is_ok() {
        reject("XRP-32 relay withheld the committed mint reply");
    } else {
        reply((result,));
    }
}

#[ic_cdk::query]
fn mint_attempts() -> Vec<MintAttempt> {
    ATTEMPTS.with_borrow(Clone::clone)
}
