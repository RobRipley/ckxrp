//! ckXRP minter canister — 1:1 chain-key wrapped XRP on the Internet Computer.
//!
//! Deposit native XRP → mint ckXRP 1:1; burn ckXRP → withdraw native XRP. Real XRP
//! is custodied on the XRP Ledger at a single threshold-Ed25519 account; ckXRP is a
//! standard ICRC-1/2/3 token whose minting account is this canister.
//!
//! This file is the canister surface: lifecycle hooks, the public endpoints (with
//! authorization + halt gating), and the transform `#[query]` shims that activate
//! the rippled HTTPS outcalls. The deposit/withdraw state machines, the ledger
//! client, and reconciliation are layered in by later build phases; endpoints not
//! yet implemented return an explicit error rather than a silent stub.
//!
//! Status: **NOT for real funds until independently audited.** Phase 1 reads a
//! single rippled cluster — see the threat model.

pub mod clients;
pub mod deposit;
pub mod guard;
pub mod management;
pub mod recovery;
#[cfg(feature = "independent-verification")]
mod reserve_verification;
pub mod state;
pub mod types;
pub mod withdraw;
pub mod xrpl;

#[cfg(test)]
mod e2e;
#[cfg(test)]
mod verification_experiments;

use candid::{CandidType, Deserialize, Principal};
use ic_cdk::api::management_canister::http_request::{HttpResponse, TransformArgs};

use crate::state::Config;
use crate::types::StorableAccount;
use crate::xrpl::config::{XRP_CHAIN_ID, XRP_NATIVE_DECIMALS};

// ─── Endpoint argument / result types ────────────────────────────────────────

/// Initialization argument. Numeric config falls back to conservative defaults.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct InitArg {
    /// Principal allowed to halt/resume/recover (NOT the canister controllers).
    pub governance_principal: Principal,
    /// The ckXRP ICRC ledger canister.
    pub ledger_id: Principal,
    /// `test_key_1` (testnet/altnet) or `key_1` (mainnet). Defaults to test.
    pub schnorr_key_name: Option<String>,
    pub fee_drops: Option<u64>,
    pub min_deposit_drops: Option<u128>,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct DepositInfo {
    /// The custody classic address to send XRP to.
    pub custody_address: String,
    /// The destination tag that routes the deposit to the caller's account.
    pub destination_tag: u32,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub enum NotifyResult {
    /// Verified and credited: `drops` ckXRP minted at ledger `block`.
    Minted { block: u64, drops: u128 },
    /// Held for governance recovery (uncreditable: bad/zero/unknown tag, dust,
    /// over-cap, or undeterminable delivered amount).
    Quarantined { reason: String },
    /// Structurally not a creditable deposit (failed, non-Payment, wrong dest).
    Rejected { reason: String },
    /// Verification is incomplete or temporarily limited. Retry later.
    Pending,
}

impl From<deposit::ProcessOutcome> for NotifyResult {
    fn from(o: deposit::ProcessOutcome) -> Self {
        match o {
            deposit::ProcessOutcome::Minted { block, drops } => {
                NotifyResult::Minted { block, drops }
            }
            deposit::ProcessOutcome::Quarantined { reason } => NotifyResult::Quarantined { reason },
            deposit::ProcessOutcome::Rejected { reason } => NotifyResult::Rejected { reason },
            deposit::ProcessOutcome::Pending => NotifyResult::Pending,
        }
    }
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct WithdrawArg {
    /// ckXRP base units (drops) to burn and withdraw.
    pub amount: u128,
    /// Destination XRPL classic address (`r…`).
    pub destination: String,
    /// Optional destination tag for the outbound Payment.
    pub destination_tag: Option<u32>,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct WithdrawResult {
    pub withdrawal_id: u64,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct MinterInfo {
    pub custody_address: Option<String>,
    pub halted: bool,
    pub halt_reason: Option<String>,
    /// A withdrawal anomaly is under investigation; new burns/signs are paused.
    pub operator_hold: bool,
    pub ledger_id: Principal,
    pub fee_drops: u64,
    pub min_deposit_drops: u128,
    pub decimals: u8,
    /// Number of registered deposit tags (a count only — the mapping is private).
    pub registered_tags: u64,
    /// Event-log-derived ckXRP supply (minted − burned).
    pub derived_supply: u128,
    /// Currently-quarantined drops awaiting governance recovery.
    pub quarantined_drops: u128,
    /// Consecutive breached reconcile cycles (0 = healthy).
    pub consecutive_breaches: u32,
    /// Total audit events appended.
    pub event_count: u64,
}

// ─── Caller-guard helpers (wrap the pure checks in `guard`) ───────────────────

fn require_not_anonymous() -> Result<Principal, String> {
    let caller = ic_cdk::caller();
    guard::ensure_not_anonymous(caller)
        .map(|_| caller)
        .map_err(|e| e.message().to_string())
}

fn require_governance() -> Result<Principal, String> {
    let caller = ic_cdk::caller();
    guard::ensure_governance(caller, state::config().governance_principal)
        .map(|_| caller)
        .map_err(|e| e.message().to_string())
}

fn require_not_halted() -> Result<(), String> {
    if state::is_halted() {
        Err(guard::AuthError::Halted.message().to_string())
    } else {
        Ok(())
    }
}

// ─── Custody address resolution (threshold key) ──────────────────────────────

/// Return the cached custody (address, raw-pubkey-hex), deriving + caching it from
/// the threshold key on first use. Deterministic, so a re-derive always matches.
async fn resolve_custody() -> Result<(String, String), String> {
    if let Some(cached) = state::custody_cache() {
        return Ok(cached);
    }
    let path = xrpl::ted25519::custody_derivation_path(XRP_CHAIN_ID, state::config().custody_index);
    let (pubkey, address) = xrpl::ted25519::derive_xrp_address(path).await?;
    let pubkey_hex = hex::encode(pubkey);
    state::set_custody_cache(address.clone(), pubkey_hex.clone());
    Ok((address, pubkey_hex))
}

// ─── Lifecycle ───────────────────────────────────────────────────────────────

#[ic_cdk::init]
fn init(arg: InitArg) {
    let d = Config::default();
    let cfg = Config {
        governance_principal: arg.governance_principal,
        ledger_id: arg.ledger_id,
        schnorr_key_name: arg.schnorr_key_name.unwrap_or(d.schnorr_key_name),
        fee_drops: arg.fee_drops.unwrap_or(d.fee_drops),
        min_deposit_drops: arg.min_deposit_drops.unwrap_or(d.min_deposit_drops),
        ..Config::default()
    };
    state::set_config(cfg);
    start_timers();
}

#[ic_cdk::post_upgrade]
fn post_upgrade() {
    // Authoritative state lives in stable structures and persists automatically;
    // there is nothing to replay here. Saga-resume against the XRP Ledger is wired
    // by a post-replay timer in a later phase. We deliberately do NOT re-run init.
    //
    // Reset the TRANSIENT single-flight/concurrency guards: IC traps don't run
    // Drop, so a trap/upgrade mid-cycle can leak `reconcile_running` /
    // `verifications_in_flight`. (The in-flight WITHDRAWAL slot is intentionally
    // NOT reset — it tracks a real submitted tx the confirm path reconciles.)
    state::reset_transient_guards();
    start_timers();
}

/// How often the withdrawal engine advances one unit of work (seconds).
const WITHDRAW_DRIVE_INTERVAL_SECS: u64 = 15;

/// Start the periodic timers (no-op if `reconcile_interval_secs == 0`, the
/// background-work switch).
fn start_timers() {
    let interval = state::config().reconcile_interval_secs;
    if interval == 0 {
        return;
    }
    // Reconcile timer.
    ic_cdk_timers::set_timer_interval(std::time::Duration::from_secs(interval), || {
        ic_cdk::spawn(management::cycle_alarm::check());
        ic_cdk::spawn(async {
            if let Ok((addr, _)) = resolve_custody().await {
                let cfg = state::config();
                let rippled = clients::RealRippled;
                let ledger = clients::RealLedger {
                    ledger_id: cfg.ledger_id,
                    minter: ic_cdk::id(),
                };
                let result = management::reconcile_once(&rippled, &ledger, &cfg, &addr).await;
                #[cfg(not(feature = "independent-verification"))]
                let _ = result;
                #[cfg(feature = "independent-verification")]
                if let Err(error) = result {
                    ic_cdk::println!("Reconciliation skipped: {error}");
                }
            } else {
                management::record_custody_unavailable();
            }
        });
    });
    // Withdrawal engine timer (burn -> sign -> submit -> confirm/refund).
    ic_cdk_timers::set_timer_interval(
        std::time::Duration::from_secs(WITHDRAW_DRIVE_INTERVAL_SECS),
        || {
            ic_cdk::spawn(async {
                if let Ok((addr, _)) = resolve_custody().await {
                    let cfg = state::config();
                    let rippled = clients::RealRippled;
                    let ledger = clients::RealLedger {
                        ledger_id: cfg.ledger_id,
                        minter: ic_cdk::id(),
                    };
                    let signer = clients::RealSigner {
                        custody_index: cfg.custody_index,
                    };
                    let _ = withdraw::drive_once(
                        &rippled,
                        &ledger,
                        &signer,
                        &cfg,
                        &addr,
                        ic_cdk::api::time(),
                    )
                    .await;
                }
            });
        },
    );
}

// ─── Endpoints ───────────────────────────────────────────────────────────────

/// Return (allocating on first call) the caller's deposit address + tag. Idempotent
/// per `(caller, subaccount)`. Allowed while halted (deposits may still arrive; it
/// is minting that halts).
#[ic_cdk::update]
async fn get_deposit_info(subaccount: Option<[u8; 32]>) -> Result<DepositInfo, String> {
    let caller = require_not_anonymous()?;
    let (custody_address, _pubkey) = resolve_custody().await?;
    let account = StorableAccount::new(caller, subaccount);
    let max = state::config().max_tags_per_owner;
    let tag = state::with_registry_mut(|r| r.assign_tag(account, max))
        .map_err(|e| format!("tag allocation failed: {e:?}"))?;
    Ok(DepositInfo {
        custody_address,
        destination_tag: tag,
    })
}

/// Notify the minter of a deposit transaction hash to verify and credit.
#[ic_cdk::update]
async fn notify_deposit(tx_hash: String) -> Result<NotifyResult, String> {
    let caller = require_not_anonymous()?;
    require_not_halted()?;
    let (custody_address, _pubkey) = resolve_custody().await?;
    let cfg = state::config();
    let rippled = clients::RealRippled;
    let ledger = clients::RealLedger {
        ledger_id: cfg.ledger_id,
        minter: ic_cdk::id(),
    };
    let now = ic_cdk::api::time();
    let outcome = deposit::process_notify_with_admission(
        &rippled,
        &ledger,
        &tx_hash,
        now,
        &custody_address,
        &cfg,
        || guard::deposit_rate::admit(caller, now),
    )
    .await?;
    Ok(outcome.into())
}

/// Burn ckXRP and withdraw native XRP. Requires a prior `icrc2_approve` of the
/// minter for `amount`. Returns a withdrawal id to poll; the burn + XRPL Payment
/// are driven asynchronously (idempotently) by the withdrawal engine.
#[ic_cdk::update]
fn withdraw_xrp(arg: WithdrawArg) -> Result<WithdrawResult, String> {
    let caller = require_not_anonymous()?;
    require_not_halted()?;
    let cfg = state::config();
    let id = withdraw::request_withdraw(
        caller,
        None, // burn from the caller's default account (where the approval lives)
        arg.amount,
        arg.destination,
        arg.destination_tag,
        ic_cdk::api::time(),
        &cfg,
    )
    .map_err(|e| format!("{e:?}"))?;
    Ok(WithdrawResult { withdrawal_id: id })
}

/// Advance the withdrawal engine one unit of work (governance — also the manual
/// nudge for deterministic e2e tests; in production a timer drives this).
#[ic_cdk::update]
async fn drive_withdrawals() -> Result<String, String> {
    require_governance()?;
    let (custody_address, _pubkey) = resolve_custody().await?;
    let cfg = state::config();
    let rippled = clients::RealRippled;
    let ledger = clients::RealLedger {
        ledger_id: cfg.ledger_id,
        minter: ic_cdk::id(),
    };
    let signer = clients::RealSigner {
        custody_index: cfg.custody_index,
    };
    let action = withdraw::drive_once(
        &rippled,
        &ledger,
        &signer,
        &cfg,
        &custody_address,
        ic_cdk::api::time(),
    )
    .await?;
    Ok(format!("{action:?}"))
}

/// A withdrawal's status — visible only to its owner or governance (don't leak
/// other users' withdrawals or even their existence).
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct WithdrawalView {
    pub id: u64,
    pub amount: u128,
    pub destination: String,
    pub destination_tag: Option<u32>,
    pub state: state::WithdrawalState,
}

#[ic_cdk::query]
fn get_withdrawal_status(id: u64) -> Option<WithdrawalView> {
    let caller = ic_cdk::caller();
    let rec = state::get_withdrawal(id)?;
    if caller != rec.owner && caller != state::config().governance_principal {
        return None; // not authorized — indistinguishable from not-found
    }
    Some(WithdrawalView {
        id: rec.id,
        amount: rec.amount,
        destination: rec.destination,
        destination_tag: rec.destination_tag,
        state: rec.state,
    })
}

/// Public minter status (no registry contents — that mapping is private).
#[ic_cdk::query]
fn get_minter_info() -> MinterInfo {
    let cfg = state::config();
    let rt = state::runtime();
    let t = state::tallies();
    MinterInfo {
        custody_address: rt.custody_address,
        halted: rt.halted,
        halt_reason: rt.halt_reason,
        operator_hold: rt.operator_hold,
        ledger_id: cfg.ledger_id,
        fee_drops: cfg.fee_drops,
        min_deposit_drops: cfg.min_deposit_drops,
        decimals: XRP_NATIVE_DECIMALS,
        registered_tags: state::with_registry(|r| r.len()),
        derived_supply: t.derived_supply(),
        quarantined_drops: t.quarantined,
        consecutive_breaches: rt.consecutive_breaches,
        event_count: state::event_count(),
    }
}

// ─── Governance endpoints ────────────────────────────────────────────────────

#[ic_cdk::update]
fn halt(reason: String) -> Result<(), String> {
    require_governance()?;
    state::set_halted(true, Some(reason));
    Ok(())
}

#[ic_cdk::update]
fn resume() -> Result<(), String> {
    require_governance()?;
    state::set_halted(false, None);
    // Resume also clears a withdrawal operator-hold — governance asserting the
    // anomaly is investigated/resolved and the engine may sign again.
    state::set_operator_hold(false);
    Ok(())
}

/// Reset the transient single-flight/concurrency guards (governance) — mid-session
/// recovery if a trap leaked `reconcile_running` / the verification counter (Drop
/// does not run on an IC trap). Does NOT touch the in-flight withdrawal slot.
#[ic_cdk::update]
fn reset_runtime_guards() -> Result<(), String> {
    require_governance()?;
    state::reset_transient_guards();
    Ok(())
}

/// Resolve a quarantined deposit (governance): refund-to-source or attribute-and-
/// mint. Capped at the verified delivered amount; consumable exactly once.
#[ic_cdk::update]
async fn recover_quarantine(
    tx_hash: String,
    action: recovery::RecoveryAction,
) -> Result<String, String> {
    require_governance()?;
    let cfg = state::config();
    let ledger = clients::RealLedger {
        ledger_id: cfg.ledger_id,
        minter: ic_cdk::id(),
    };
    recovery::recover_quarantine(
        &ledger,
        &cfg,
        ic_cdk::id(),
        tx_hash,
        action,
        ic_cdk::api::time(),
    )
    .await
}

/// A quarantined deposit awaiting governance recovery.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct QuarantineView {
    pub tx_hash: String,
    pub drops: u128,
    pub destination_tag: Option<u32>,
    pub source: Option<String>,
    pub reason: String,
    pub resolved: bool,
}

/// List quarantined deposits (governance only).
#[ic_cdk::query]
fn list_quarantine(limit: u32) -> Result<Vec<QuarantineView>, String> {
    require_governance()?;
    Ok(state::quarantine_list(limit as usize)
        .into_iter()
        .map(|(h, r)| QuarantineView {
            tx_hash: h.0,
            drops: r.drops,
            destination_tag: r.destination_tag,
            source: r.source,
            reason: r.reason,
            resolved: r.resolved,
        })
        .collect())
}

/// Run a reconcile cycle on demand (governance). Returns the verdict string.
#[ic_cdk::update]
async fn force_reconcile() -> Result<String, String> {
    require_governance()?;
    let (custody_address, _pubkey) = resolve_custody()
        .await
        .inspect_err(|_| management::record_custody_unavailable())?;
    let cfg = state::config();
    let rippled = clients::RealRippled;
    let ledger = clients::RealLedger {
        ledger_id: cfg.ledger_id,
        minter: ic_cdk::id(),
    };
    let verdict = management::reconcile_once(&rippled, &ledger, &cfg, &custody_address).await?;
    Ok(format!("{verdict:?}"))
}

/// Latest reconciliation evidence and the current halt flag. Query only.
#[ic_cdk::query]
fn get_reserve_snapshot() -> management::ReserveSnapshot {
    management::reserve_snapshot(ic_cdk::api::time(), state::config().reconcile_interval_secs)
}

// ─── Transform shims (activate the rippled HTTPS outcalls) ────────────────────
// The IC resolves `TransformContext::from_name("xrp_transform_*")` against these
// query methods. They MUST be exported for the outcalls in `xrpl::rpc` to run.

#[ic_cdk::query]
fn xrp_transform_account(args: TransformArgs) -> HttpResponse {
    xrpl::rpc::transform_account(args)
}

#[cfg(feature = "independent-verification")]
#[ic_cdk::query]
fn xrp_transform_reserve_balance(args: TransformArgs) -> HttpResponse {
    reserve_verification::transform_balance(args)
}

#[ic_cdk::query]
fn xrp_transform_server(args: TransformArgs) -> HttpResponse {
    xrpl::rpc::transform_server(args)
}

#[ic_cdk::query]
fn xrp_transform_submit(args: TransformArgs) -> HttpResponse {
    xrpl::rpc::transform_submit(args)
}

#[ic_cdk::query]
fn xrp_transform_tx(args: TransformArgs) -> HttpResponse {
    xrpl::rpc::transform_tx(args)
}

// Export the candid interface (consumed by `candid-extractor`).
ic_cdk::export_candid!();
