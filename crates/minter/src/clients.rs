//! Client trait seams for the external dependencies — the rippled JSON-RPC node
//! and the ckXRP ICRC ledger — so the deposit/withdraw state machines unit-test
//! against fakes (no network, no replica). Production impls wrap the HTTPS
//! outcalls in [`crate::xrpl::rpc`] and inter-canister calls to the ledger.
//!
//! Native `async fn` in traits with GENERIC dispatch (the drivers are
//! `fn(... , &impl RippledClient, &impl LedgerClient)`), so the canister's
//! non-`Send` futures are fine and no `async_trait` boxing is needed.

#![allow(async_fn_in_trait)]

use candid::{Nat, Principal};
use icrc_ledger_types::icrc1::account::Account;

use crate::types::{Drops, StorableAccount};
use crate::xrpl::rpc::{XrpAccountInfo, XrpTxOutcome, XrpTxStatus};

/// Network reserve parameters needed for the withdrawal reserve-check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReserveState {
    pub base_reserve: Drops,
    pub owner_reserve_inc: Drops,
    pub owner_count: u32,
}

impl ReserveState {
    /// Required reserve = base + owner_count * increment.
    pub fn required(&self) -> Drops {
        self.base_reserve.saturating_add(
            self.owner_reserve_inc
                .saturating_mul(u128::from(self.owner_count)),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LedgerError {
    /// The ledger returned a transfer/transfer_from error (mapped to a string).
    Transfer(String),
    /// The inter-canister call itself failed (rejection).
    Call(String),
    /// `created_at_time` fell outside the ledger's dedup window (`TooOld` /
    /// `CreatedInFuture`). The op is definitively NOT applied — a retry under the
    /// same (now-stale) timestamp can never succeed and must NOT silently loop.
    TimestampOutOfWindow,
}

/// Custody balance at the ledger used for reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustodyBalance {
    pub drops: Drops,
    pub ledger_index: u32,
}

impl From<XrpAccountInfo> for CustodyBalance {
    fn from(info: XrpAccountInfo) -> Self {
        Self {
            drops: info.balance_drops,
            ledger_index: info.ledger_index,
        }
    }
}

/// Reserve read failures classified for the public snapshot. Detail remains
/// available to the existing operator path only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReserveReadError {
    Unavailable(String),
    Disputed(String),
    Stale(String),
}

impl From<ReserveReadError> for String {
    fn from(error: ReserveReadError) -> Self {
        match error {
            ReserveReadError::Unavailable(detail)
            | ReserveReadError::Disputed(detail)
            | ReserveReadError::Stale(detail) => detail,
        }
    }
}

/// Reads/writes against a rippled node.
pub trait RippledClient {
    /// Look up a deposit tx for verification (reads `delivered_amount`).
    async fn deposit_tx(&self, tx_hash: &str) -> Result<XrpTxOutcome, String>;
    /// Validation status of a submitted withdrawal.
    async fn tx_status(&self, tx_hash: &str) -> Result<XrpTxStatus, String>;
    /// Sequence / balance / validated-ledger of an account.
    async fn account_info(&self, account: &str) -> Result<XrpAccountInfo, String>;
    /// Balance evidence used only by reconciliation.
    async fn reconcile_balance(&self, account: &str) -> Result<CustodyBalance, ReserveReadError> {
        self.account_info(account)
            .await
            .map(CustodyBalance::from)
            .map_err(ReserveReadError::Unavailable)
    }
    /// Base reserve (drops) from `server_state`.
    async fn reserve_base(&self) -> Result<Drops, String>;
    /// Submit a signed tx blob; returns the node-reported hash on acceptance.
    async fn submit(&self, tx_blob_hex: &str) -> Result<String, String>;
}

/// Threshold-Ed25519 custody key operations (derive the custody address; sign a
/// prepared `STX\0 ‖ blob` message). A trait so the withdraw signer unit-tests
/// without the management canister.
pub trait ThresholdSigner {
    /// Derive the custody (raw 32-byte pubkey, classic address).
    async fn custody(&self) -> Result<([u8; 32], String), String>;
    /// Sign `message` (the `STX\0 ‖ unsigned_blob`), returning the 64-byte sig.
    async fn sign(&self, message: Vec<u8>) -> Result<Vec<u8>, String>;
}

/// Production signer over `xrpl::ted25519` + the management canister.
pub struct RealSigner {
    pub custody_index: u32,
}

impl ThresholdSigner for RealSigner {
    async fn custody(&self) -> Result<([u8; 32], String), String> {
        let path = crate::xrpl::ted25519::custody_derivation_path(
            crate::xrpl::config::XRP_CHAIN_ID,
            self.custody_index,
        );
        crate::xrpl::ted25519::derive_xrp_address(path).await
    }
    async fn sign(&self, message: Vec<u8>) -> Result<Vec<u8>, String> {
        let path = crate::xrpl::ted25519::custody_derivation_path(
            crate::xrpl::config::XRP_CHAIN_ID,
            self.custody_index,
        );
        crate::xrpl::ted25519::sign_message(message, path).await
    }
}

/// Mint/burn/supply against the ckXRP ICRC ledger.
pub trait LedgerClient {
    /// Mint `drops` to `to`. Idempotent: `(memo, created_at_time)` make a retry a
    /// ledger-side duplicate, returning the original block. NO fee (minting acct).
    async fn mint(
        &self,
        to: StorableAccount,
        drops: Drops,
        memo: Vec<u8>,
        created_at_time: u64,
    ) -> Result<u64, LedgerError>;
    /// Burn (transfer_from `from` → minting account). Requires an ICRC-2 allowance.
    async fn burn_from(
        &self,
        from: StorableAccount,
        drops: Drops,
        memo: Vec<u8>,
        created_at_time: u64,
    ) -> Result<u64, LedgerError>;
    /// Current ckXRP `total_supply`.
    async fn total_supply(&self) -> Result<Drops, LedgerError>;
}

// ─── Production impls (exercised on-chain / in PocketIC, not in unit tests) ────

/// rippled client over the HTTPS-outcall functions in `xrpl::rpc`.
pub struct RealRippled;

impl RippledClient for RealRippled {
    async fn deposit_tx(&self, tx_hash: &str) -> Result<XrpTxOutcome, String> {
        crate::xrpl::rpc::fetch_deposit_tx(tx_hash).await
    }
    async fn tx_status(&self, tx_hash: &str) -> Result<XrpTxStatus, String> {
        crate::xrpl::rpc::fetch_tx_status(tx_hash).await
    }
    async fn account_info(&self, account: &str) -> Result<XrpAccountInfo, String> {
        crate::xrpl::rpc::fetch_account_info(account).await
    }
    #[cfg(feature = "independent-verification")]
    async fn reconcile_balance(&self, account: &str) -> Result<CustodyBalance, ReserveReadError> {
        crate::reserve_verification::verified_balance(account).await
    }
    async fn reserve_base(&self) -> Result<Drops, String> {
        crate::xrpl::rpc::fetch_reserve_base().await
    }
    async fn submit(&self, tx_blob_hex: &str) -> Result<String, String> {
        crate::xrpl::rpc::submit_blob(tx_blob_hex).await
    }
}

/// ICRC ledger client over inter-canister calls to the configured ledger.
pub struct RealLedger {
    pub ledger_id: Principal,
    /// The minter's own principal (= the minting account owner).
    pub minter: Principal,
}

fn nat_to_u64(n: &Nat) -> u64 {
    // Block indices fit u64; decimal string parse is robust across candid versions.
    n.to_string().replace('_', "").parse::<u64>().unwrap_or(0)
}

fn nat_to_u128(n: &Nat) -> u128 {
    n.to_string().replace('_', "").parse::<u128>().unwrap_or(0)
}

impl LedgerClient for RealLedger {
    async fn mint(
        &self,
        to: StorableAccount,
        drops: Drops,
        memo: Vec<u8>,
        created_at_time: u64,
    ) -> Result<u64, LedgerError> {
        use icrc_ledger_types::icrc1::transfer::{Memo, TransferArg, TransferError};
        let arg = TransferArg {
            from_subaccount: None, // the minter's default (minting) account
            to: to.into(),
            amount: Nat::from(drops),
            fee: None, // minting-account transfers are fee-exempt
            memo: Some(Memo::from(memo)),
            created_at_time: Some(created_at_time),
        };
        let (res,): (Result<Nat, TransferError>,) =
            ic_cdk::call(self.ledger_id, "icrc1_transfer", (arg,))
                .await
                .map_err(|(c, m)| LedgerError::Call(format!("{c:?}: {m}")))?;
        match res {
            Ok(block) => Ok(nat_to_u64(&block)),
            Err(TransferError::Duplicate { duplicate_of }) => Ok(nat_to_u64(&duplicate_of)),
            Err(TransferError::TooOld) | Err(TransferError::CreatedInFuture { .. }) => {
                Err(LedgerError::TimestampOutOfWindow)
            }
            Err(e) => Err(LedgerError::Transfer(format!("{e:?}"))),
        }
    }

    async fn burn_from(
        &self,
        from: StorableAccount,
        drops: Drops,
        memo: Vec<u8>,
        created_at_time: u64,
    ) -> Result<u64, LedgerError> {
        use icrc_ledger_types::icrc1::transfer::Memo;
        use icrc_ledger_types::icrc2::transfer_from::{TransferFromArgs, TransferFromError};
        let minting_account = Account {
            owner: self.minter,
            subaccount: None,
        };
        let arg = TransferFromArgs {
            spender_subaccount: None,
            from: from.into(),
            to: minting_account,
            amount: Nat::from(drops),
            fee: None,
            memo: Some(Memo::from(memo)),
            created_at_time: Some(created_at_time),
        };
        let (res,): (Result<Nat, TransferFromError>,) =
            ic_cdk::call(self.ledger_id, "icrc2_transfer_from", (arg,))
                .await
                .map_err(|(c, m)| LedgerError::Call(format!("{c:?}: {m}")))?;
        match res {
            Ok(block) => Ok(nat_to_u64(&block)),
            Err(TransferFromError::Duplicate { duplicate_of }) => Ok(nat_to_u64(&duplicate_of)),
            Err(TransferFromError::TooOld) | Err(TransferFromError::CreatedInFuture { .. }) => {
                Err(LedgerError::TimestampOutOfWindow)
            }
            Err(e) => Err(LedgerError::Transfer(format!("{e:?}"))),
        }
    }

    async fn total_supply(&self) -> Result<Drops, LedgerError> {
        let (supply,): (Nat,) = ic_cdk::call(self.ledger_id, "icrc1_total_supply", ())
            .await
            .map_err(|(c, m)| LedgerError::Call(format!("{c:?}: {m}")))?;
        Ok(nat_to_u128(&supply))
    }
}

// ─── Test fakes ───────────────────────────────────────────────────────────────

#[cfg(test)]
pub mod fakes {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// A fake threshold signer: a fixed pubkey (its address derived consistently)
    /// and a deterministic dummy signature. Sufficient to exercise the withdraw
    /// driver's flow (real signing is golden-vector-tested in `xrpl-core`).
    pub struct FakeSigner {
        pub pubkey: [u8; 32],
    }

    impl Default for FakeSigner {
        fn default() -> Self {
            FakeSigner { pubkey: [7u8; 32] }
        }
    }

    impl FakeSigner {
        pub fn address(&self) -> String {
            xrpl_core::classic_address_from_ed25519_pubkey(&self.pubkey)
        }
    }

    impl ThresholdSigner for FakeSigner {
        async fn custody(&self) -> Result<([u8; 32], String), String> {
            Ok((self.pubkey, self.address()))
        }
        async fn sign(&self, _message: Vec<u8>) -> Result<Vec<u8>, String> {
            Ok(vec![0xab; 64])
        }
    }

    /// A programmable rippled. Set the result each call should return.
    pub struct FakeRippled {
        pub deposit_tx: RefCell<Result<XrpTxOutcome, String>>,
        pub account: RefCell<Result<XrpAccountInfo, String>>,
        pub reconcile_error: RefCell<Option<ReserveReadError>>,
        pub reserve: RefCell<Result<Drops, String>>,
        pub submit: RefCell<Result<String, String>>,
        pub tx_status: RefCell<Result<XrpTxStatus, String>>,
    }

    impl FakeRippled {
        pub fn new() -> Self {
            FakeRippled {
                deposit_tx: RefCell::new(Err("unset".into())),
                account: RefCell::new(Err("unset".into())),
                reconcile_error: RefCell::new(None),
                reserve: RefCell::new(Ok(1_000_000)),
                submit: RefCell::new(Err("unset".into())),
                tx_status: RefCell::new(Err("unset".into())),
            }
        }
        pub fn with_deposit_tx(outcome: XrpTxOutcome) -> Self {
            let f = Self::new();
            *f.deposit_tx.borrow_mut() = Ok(outcome);
            f
        }
        pub fn set_account(&self, a: XrpAccountInfo) {
            *self.account.borrow_mut() = Ok(a);
        }
        pub fn set_submit(&self, hash: String) {
            *self.submit.borrow_mut() = Ok(hash);
        }
        pub fn set_tx_status(&self, s: XrpTxStatus) {
            *self.tx_status.borrow_mut() = Ok(s);
        }
    }

    impl Default for FakeRippled {
        fn default() -> Self {
            Self::new()
        }
    }

    impl RippledClient for FakeRippled {
        async fn deposit_tx(&self, _h: &str) -> Result<XrpTxOutcome, String> {
            self.deposit_tx.borrow().clone()
        }
        async fn tx_status(&self, _h: &str) -> Result<XrpTxStatus, String> {
            self.tx_status.borrow().clone()
        }
        async fn account_info(&self, _a: &str) -> Result<XrpAccountInfo, String> {
            self.account.borrow().clone()
        }
        async fn reconcile_balance(
            &self,
            account: &str,
        ) -> Result<CustodyBalance, ReserveReadError> {
            let error = self.reconcile_error.borrow().clone();
            if let Some(error) = error {
                return Err(error);
            }
            self.account_info(account)
                .await
                .map(CustodyBalance::from)
                .map_err(ReserveReadError::Unavailable)
        }
        async fn reserve_base(&self) -> Result<Drops, String> {
            self.reserve.borrow().clone()
        }
        async fn submit(&self, _b: &str) -> Result<String, String> {
            self.submit.borrow().clone()
        }
    }

    /// An idempotent fake ledger: dedups mints/burns by memo, counts calls, and can
    /// be told to fail the next mint (to exercise the trap-then-retry path).
    pub struct FakeLedger {
        minted: RefCell<HashMap<Vec<u8>, u64>>,
        burned: RefCell<HashMap<Vec<u8>, u64>>,
        next_block: RefCell<u64>,
        supply: RefCell<Drops>,
        pub mint_calls: RefCell<u64>,
        pub burn_calls: RefCell<u64>,
        fail_next_mint: RefCell<bool>,
        too_old_mint: RefCell<bool>,
    }

    impl Default for FakeLedger {
        fn default() -> Self {
            FakeLedger {
                minted: RefCell::new(HashMap::new()),
                burned: RefCell::new(HashMap::new()),
                next_block: RefCell::new(1),
                supply: RefCell::new(0),
                mint_calls: RefCell::new(0),
                burn_calls: RefCell::new(0),
                fail_next_mint: RefCell::new(false),
                too_old_mint: RefCell::new(false),
            }
        }
    }

    impl FakeLedger {
        pub fn supply(&self) -> Drops {
            *self.supply.borrow()
        }
        pub fn set_supply(&self, s: Drops) {
            *self.supply.borrow_mut() = s;
        }
        pub fn fail_next_mint(&self) {
            *self.fail_next_mint.borrow_mut() = true;
        }
        /// All subsequent mints fail with TimestampOutOfWindow (the 24h dedup-window
        /// edge).
        pub fn reject_mints_too_old(&self) {
            *self.too_old_mint.borrow_mut() = true;
        }
        pub fn mint_count(&self) -> u64 {
            *self.mint_calls.borrow()
        }
        fn next(&self) -> u64 {
            let mut nb = self.next_block.borrow_mut();
            let cur = *nb;
            *nb += 1;
            cur
        }
    }

    impl LedgerClient for FakeLedger {
        async fn mint(
            &self,
            _to: StorableAccount,
            drops: Drops,
            memo: Vec<u8>,
            _cat: u64,
        ) -> Result<u64, LedgerError> {
            *self.mint_calls.borrow_mut() += 1;
            if *self.too_old_mint.borrow() {
                return Err(LedgerError::TimestampOutOfWindow);
            }
            if *self.fail_next_mint.borrow() {
                *self.fail_next_mint.borrow_mut() = false;
                return Err(LedgerError::Transfer("induced failure".into()));
            }
            if let Some(b) = self.minted.borrow().get(&memo) {
                return Ok(*b); // idempotent: ledger dedups by memo
            }
            let b = self.next();
            self.minted.borrow_mut().insert(memo, b);
            *self.supply.borrow_mut() += drops;
            Ok(b)
        }

        async fn burn_from(
            &self,
            _from: StorableAccount,
            drops: Drops,
            memo: Vec<u8>,
            _cat: u64,
        ) -> Result<u64, LedgerError> {
            *self.burn_calls.borrow_mut() += 1;
            if let Some(b) = self.burned.borrow().get(&memo) {
                return Ok(*b);
            }
            let b = self.next();
            self.burned.borrow_mut().insert(memo, b);
            let new_supply = self.supply.borrow().saturating_sub(drops);
            *self.supply.borrow_mut() = new_supply;
            Ok(b)
        }

        async fn total_supply(&self) -> Result<Drops, LedgerError> {
            Ok(*self.supply.borrow())
        }
    }
}
