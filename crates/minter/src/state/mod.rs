//! Stable-memory layout and typed accessors for the minter's authoritative state.
//!
//! All persistent state lives in `ic-stable-structures` over a `MemoryManager`, so
//! it survives upgrades WITHOUT a full event-log replay (the log is an audit trail,
//! not the rebuild mechanism — see [`events`]). Each structure owns a fixed
//! [`MemoryId`]; ids are assigned here once and never reused.

pub mod events;
pub mod invariant;
pub mod registry;

use candid::{CandidType, Decode, Deserialize, Encode, Principal};
use ic_stable_structures::memory_manager::{MemoryId, MemoryManager, VirtualMemory};
use ic_stable_structures::storable::{Bound, Storable};
use ic_stable_structures::{DefaultMemoryImpl, StableBTreeMap, StableCell, StableLog};
use std::borrow::Cow;
use std::cell::RefCell;

use self::events::{Event, SupplyTally};
use self::registry::Registry;
use crate::types::{Drops, TxHash};

/// Concrete memory backing every stable structure.
pub type Memory = VirtualMemory<DefaultMemoryImpl>;

// ─── Memory-id allocation (assign once; never reuse a retired id) ────────────
const MEM_CONFIG: MemoryId = MemoryId::new(0);
const MEM_TAG_FWD: MemoryId = MemoryId::new(1);
const MEM_TAG_REV: MemoryId = MemoryId::new(2);
const MEM_TAG_PER_OWNER: MemoryId = MemoryId::new(3);
const MEM_EVENTLOG_INDEX: MemoryId = MemoryId::new(4);
const MEM_EVENTLOG_DATA: MemoryId = MemoryId::new(5);
const MEM_SEEN: MemoryId = MemoryId::new(6);
const MEM_QUARANTINE: MemoryId = MemoryId::new(7);
const MEM_WITHDRAWALS: MemoryId = MemoryId::new(8);
const MEM_RUNTIME: MemoryId = MemoryId::new(9);
const MEM_TALLIES: MemoryId = MemoryId::new(10);

/// Minter configuration, set once at `#[init]` and adjustable by governance.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    /// The principal allowed to halt/resume/recover/force-reconcile. NOT the
    /// canister controllers (controllers manage code, not money).
    pub governance_principal: Principal,
    /// The ckXRP ICRC ledger canister this minter mints on.
    pub ledger_id: Principal,
    /// Threshold-Ed25519 key name (`test_key_1` testnet, `key_1` mainnet); also the
    /// rippled mainnet/testnet switch.
    pub schnorr_key_name: String,
    /// Custody-account derivation index (0 today; the rotating-pool seam).
    pub custody_index: u32,
    /// Fixed XRPL fee in drops the user bears (Phase 1; conservative, above p99).
    pub fee_drops: u64,
    /// Minimum delivered drops that mints; below this → quarantine (dust bound).
    pub min_deposit_drops: u128,
    /// Hard ceiling on a single mint (Phase-1 single-cluster-trust risk cap).
    pub max_mint_per_tx_drops: u128,
    /// Hard ceiling on minting within `mint_window_secs`.
    pub max_mint_per_window_drops: u128,
    pub mint_window_secs: u64,
    /// `LastLedgerSequence = validated_ledger + this` on every custody Payment.
    pub last_ledger_buffer: u32,
    /// Per-principal distinct-tag cap (anti-enumeration).
    pub max_tags_per_owner: u32,
    /// Operator-funded genesis reserve / fee buffer (drops). Excluded from user
    /// backing and never recovery-mintable; the reconcile floor offset.
    pub operator_capital_drops: Drops,
    /// Reconcile tolerance (drops) absorbing single-op timing skew before a
    /// supply-mismatch / surplus is flagged.
    pub reconcile_tolerance_drops: Drops,
    /// Seconds between automatic reconcile cycles (0 disables the timer).
    pub reconcile_interval_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        // Placeholders for the principals (overwritten at #[init]); conservative
        // testnet-leaning numeric defaults.
        Config {
            governance_principal: Principal::anonymous(),
            ledger_id: Principal::anonymous(),
            schnorr_key_name: "test_key_1".to_string(),
            custody_index: 0,
            fee_drops: 100,
            min_deposit_drops: 100_000, // 0.1 XRP — keeps credited dust withdrawable
            max_mint_per_tx_drops: 1_000_000_000_000, // 1,000,000 XRP
            max_mint_per_window_drops: 5_000_000_000_000, // 5,000,000 XRP
            mint_window_secs: 3_600,
            last_ledger_buffer: 75,
            max_tags_per_owner: registry::DEFAULT_MAX_TAGS_PER_OWNER,
            operator_capital_drops: 1_000_000, // 1 XRP base reserve seed
            reconcile_tolerance_drops: 0,
            reconcile_interval_secs: 300,
        }
    }
}

impl Storable for Config {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode Config"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode Config")
    }
    const BOUND: Bound = Bound::Bounded {
        max_size: 1024,
        is_fixed_size: false,
    };
}

/// Mutable runtime state (vs the mostly-static `Config`): the halt flag and the
/// cached custody address/pubkey (derived once from the threshold key).
#[derive(CandidType, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Runtime {
    pub halted: bool,
    pub halt_reason: Option<String>,
    /// Cached custody classic address (`r…`), resolved once via the threshold key.
    pub custody_address: Option<String>,
    /// Cached custody raw 32-byte Ed25519 pubkey (hex), for building Payments.
    pub custody_pubkey_hex: Option<String>,
    /// Start of the current per-window mint accounting window (nanos).
    pub mint_window_start_nanos: u64,
    /// Drops minted since `mint_window_start_nanos` (Phase-1 rolling mint cap).
    pub minted_in_window: Drops,
    /// Consecutive reconcile cycles that found a breach (halt after a threshold, so
    /// a single transient interleaving does not spuriously halt).
    pub consecutive_breaches: u32,
    /// Durable custody-account next-Sequence counter (None until initialized from
    /// the chain). The authoritative sequence — never read live per-withdrawal.
    pub custody_next_sequence: Option<u32>,
    /// The single in-flight (Submitted) withdrawal id, if any. Full serialization:
    /// at most one signed custody tx exists at a time (gap-free sequencing).
    pub in_flight_withdrawal: Option<u64>,
    /// Monotonic withdrawal-id counter.
    pub next_withdrawal_id: u64,
    /// ckXRP burned but not yet delivered (the invariant's owed-unsent term).
    pub owed_drops: Drops,
    /// In-flight deposit verifications (cap to bound cycle-drain via the outcall).
    pub verifications_in_flight: u32,
    /// True while a reconcile cycle is running (single-flight guard).
    pub reconcile_running: bool,
    /// True while a withdrawal-engine tick is running (single-flight guard, so the
    /// timer and a manual drive — or overlapping ticks — can't race the FSM steps).
    pub drive_running: bool,
    /// Highest validated ledger index a reconcile has run at (monotonic guard).
    pub last_reconcile_ledger_index: u32,
    /// Set on a withdrawal anomaly (sequence advanced past ours, tx not found):
    /// blocks new burns/signs until governance investigates + clears it.
    pub operator_hold: bool,
}

impl Storable for Runtime {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode Runtime"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode Runtime")
    }
    const BOUND: Bound = Bound::Bounded {
        max_size: 512,
        is_fixed_size: false,
    };
}

/// The lifecycle state of a notified deposit, keyed by tx hash in the seen-set.
/// Persisting this is the primary exactly-once mechanism (the idempotent ledger
/// mint is the backstop for the narrow trap window after the mint await returns).
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq)]
pub enum SeenState {
    /// Claimed for verification. `created_at_time` is fixed at first claim and
    /// REUSED on every retry so the ledger dedups a re-mint; `since_nanos` ages the
    /// claim so a trapped/abandoned verification can be reclaimed.
    Pending {
        since_nanos: u64,
        created_at_time: u64,
    },
    /// Credited: `drops` minted at ledger `block` under `tag`.
    Minted { drops: Drops, block: u64, tag: u32 },
    /// Held for governance recovery (not credited).
    Quarantined { drops: Drops },
    /// Validated but structurally unusable (failed / non-Payment / wrong dest).
    Rejected,
}

impl Storable for SeenState {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode SeenState"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode SeenState")
    }
    const BOUND: Bound = Bound::Bounded {
        max_size: 96,
        is_fixed_size: false,
    };
}

/// Result of the synchronous seen-set claim (compare-and-set, no await within).
#[derive(Clone, Debug, PartialEq)]
pub enum ClaimResult {
    /// The caller now owns the verification; use `created_at_time` for the mint.
    Claimed { created_at_time: u64 },
    /// A fresh claim is in progress by another call — return Pending, don't verify.
    InProgress,
    /// Already terminal — return this outcome idempotently.
    AlreadyDone(SeenState),
}

/// A quarantined (uncreditable) deposit held for governance recovery.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq)]
pub struct QuarantineRecord {
    pub drops: Drops,
    pub destination_tag: Option<u32>,
    /// The sending XRPL address, if known — for refund-to-source recovery.
    pub source: Option<String>,
    pub reason: String,
    /// Set once resolved (refunded or attributed) — consumable exactly once.
    pub resolved: bool,
}

impl Storable for QuarantineRecord {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode QuarantineRecord"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode QuarantineRecord")
    }
    const BOUND: Bound = Bound::Bounded {
        max_size: 256,
        is_fixed_size: false,
    };
}

/// Lifecycle state of a withdrawal. The burn is the commit point; thereafter the
/// owed XRP is delivered (Confirmed), re-minted (Refunded), or stuck (Failed).
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq)]
pub enum WithdrawalState {
    /// Intent committed, burn not yet done (no obligation yet).
    Requested,
    /// Burn committed on the ledger — the owed obligation now exists.
    Burned { block: u64 },
    /// Signed + submitted to rippled. `attempts` counts (re)submissions.
    Submitted {
        sequence: u32,
        last_ledger_sequence: u32,
        local_tx_hash: String,
        attempts: u32,
    },
    /// Delivered (tesSUCCESS) — obligation discharged.
    Confirmed { ledger_index: u32, tx_hash: String },
    /// Undeliverable — the burned amount was re-minted to the user.
    Refunded { block: u64 },
    /// Stuck, needs operator attention (still owed until refunded).
    Failed { reason: String },
}

/// What a withdrawal is FOR — determines its failure handling.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq)]
pub enum WithdrawalKind {
    /// A user withdrawal: a burn backs it; on failure the burned ckXRP is re-minted.
    User,
    /// A governance refund of a quarantined deposit back to its source XRPL
    /// address: no ckXRP is involved; on confirm the quarantine is resolved, and on
    /// failure nothing is re-minted (the quarantine stays for retry).
    QuarantineRefund { tx_hash: String },
}

/// A withdrawal request and its lifecycle. `created_at_time` keys the idempotent
/// burn (and any refund re-mint).
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq)]
pub struct WithdrawalRecord {
    pub id: u64,
    pub kind: WithdrawalKind,
    pub owner: Principal,
    pub subaccount: Option<[u8; 32]>,
    pub amount: Drops,
    pub destination: String,
    pub destination_tag: Option<u32>,
    pub send_drops: u64,
    pub created_at_time: u64,
    /// Burn attempts so far (bounds a persistently-failing burn so it can't pin
    /// the engine head — e.g. the user revoked their ICRC-2 approval).
    pub burn_attempts: u32,
    pub state: WithdrawalState,
}

impl Storable for WithdrawalRecord {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode WithdrawalRecord"))
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Decode!(&bytes, Self).expect("decode WithdrawalRecord")
    }
    const BOUND: Bound = Bound::Bounded {
        max_size: 512,
        is_fixed_size: false,
    };
}

thread_local! {
    static MEMORY_MANAGER: RefCell<MemoryManager<DefaultMemoryImpl>> =
        RefCell::new(MemoryManager::init(DefaultMemoryImpl::default()));

    static CONFIG: RefCell<StableCell<Config, Memory>> = RefCell::new(
        StableCell::init(
            MEMORY_MANAGER.with(|m| m.borrow().get(MEM_CONFIG)),
            Config::default(),
        )
        .expect("init CONFIG cell"),
    );

    static REGISTRY: RefCell<Registry<Memory>> = RefCell::new(Registry::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(MEM_TAG_FWD)),
        MEMORY_MANAGER.with(|m| m.borrow().get(MEM_TAG_REV)),
        MEMORY_MANAGER.with(|m| m.borrow().get(MEM_TAG_PER_OWNER)),
    ));

    static RUNTIME: RefCell<StableCell<Runtime, Memory>> = RefCell::new(
        StableCell::init(
            MEMORY_MANAGER.with(|m| m.borrow().get(MEM_RUNTIME)),
            Runtime::default(),
        )
        .expect("init RUNTIME cell"),
    );

    static TALLIES: RefCell<StableCell<SupplyTally, Memory>> = RefCell::new(
        StableCell::init(
            MEMORY_MANAGER.with(|m| m.borrow().get(MEM_TALLIES)),
            SupplyTally::default(),
        )
        .expect("init TALLIES cell"),
    );

    static EVENT_LOG: RefCell<StableLog<Event, Memory, Memory>> = RefCell::new(
        StableLog::init(
            MEMORY_MANAGER.with(|m| m.borrow().get(MEM_EVENTLOG_INDEX)),
            MEMORY_MANAGER.with(|m| m.borrow().get(MEM_EVENTLOG_DATA)),
        )
        .expect("init EVENT_LOG"),
    );

    static SEEN: RefCell<StableBTreeMap<TxHash, SeenState, Memory>> = RefCell::new(
        StableBTreeMap::init(MEMORY_MANAGER.with(|m| m.borrow().get(MEM_SEEN))),
    );

    static QUARANTINE: RefCell<StableBTreeMap<TxHash, QuarantineRecord, Memory>> = RefCell::new(
        StableBTreeMap::init(MEMORY_MANAGER.with(|m| m.borrow().get(MEM_QUARANTINE))),
    );

    static WITHDRAWALS: RefCell<StableBTreeMap<u64, WithdrawalRecord, Memory>> = RefCell::new(
        StableBTreeMap::init(MEMORY_MANAGER.with(|m| m.borrow().get(MEM_WITHDRAWALS))),
    );
}

// ─── Config accessors ────────────────────────────────────────────────────────

/// Current configuration (cloned; `Config` is small).
pub fn config() -> Config {
    CONFIG.with(|c| c.borrow().get().clone())
}

/// Overwrite the configuration (at `#[init]` or by governance).
pub fn set_config(cfg: Config) {
    CONFIG.with(|c| {
        c.borrow_mut().set(cfg).expect("set CONFIG cell");
    });
}

// ─── Registry accessors ──────────────────────────────────────────────────────

/// Run `f` with mutable access to the tag registry.
pub fn with_registry_mut<R>(f: impl FnOnce(&mut Registry<Memory>) -> R) -> R {
    REGISTRY.with(|r| f(&mut r.borrow_mut()))
}

/// Run `f` with read access to the tag registry.
pub fn with_registry<R>(f: impl FnOnce(&Registry<Memory>) -> R) -> R {
    REGISTRY.with(|r| f(&r.borrow()))
}

// ─── Runtime accessors ───────────────────────────────────────────────────────

pub fn runtime() -> Runtime {
    RUNTIME.with(|r| r.borrow().get().clone())
}

fn set_runtime(rt: Runtime) {
    RUNTIME.with(|r| {
        r.borrow_mut().set(rt).expect("set RUNTIME cell");
    });
}

/// Is the minter halted (blocks new mints and new withdrawals)?
pub fn is_halted() -> bool {
    runtime().halted
}

/// Set/clear the halt flag with a reason (governance or automatic-on-breach).
pub fn set_halted(halted: bool, reason: Option<String>) {
    let mut rt = runtime();
    rt.halted = halted;
    rt.halt_reason = if halted { reason } else { None };
    if !halted {
        rt.consecutive_breaches = 0; // resume clears the breach streak
    }
    set_runtime(rt);
}

/// Record a reconcile breach; returns the new consecutive-breach count.
pub fn record_breach() -> u32 {
    let mut rt = runtime();
    rt.consecutive_breaches = rt.consecutive_breaches.saturating_add(1);
    let n = rt.consecutive_breaches;
    set_runtime(rt);
    n
}

/// Clear the breach streak after a clean reconcile cycle.
pub fn clear_breaches() {
    let mut rt = runtime();
    if rt.consecutive_breaches != 0 {
        rt.consecutive_breaches = 0;
        set_runtime(rt);
    }
}

/// The cached custody address + raw pubkey, if already resolved.
pub fn custody_cache() -> Option<(String, String)> {
    let rt = runtime();
    match (rt.custody_address, rt.custody_pubkey_hex) {
        (Some(addr), Some(pk)) => Some((addr, pk)),
        _ => None,
    }
}

/// Cache the resolved custody address + raw pubkey (hex).
pub fn set_custody_cache(address: String, pubkey_hex: String) {
    let mut rt = runtime();
    rt.custody_address = Some(address);
    rt.custody_pubkey_hex = Some(pubkey_hex);
    set_runtime(rt);
}

// ─── Event log + running tally ───────────────────────────────────────────────

/// Append an audit event AND update the running tally in one step, so the two can
/// never drift. The tally feeds the event-derived-supply leg of the reconcile.
pub fn append_event(ev: Event) {
    TALLIES.with(|t| {
        let mut cur = *t.borrow().get();
        events::apply(&mut cur, &ev);
        t.borrow_mut().set(cur).expect("set TALLIES");
    });
    EVENT_LOG.with(|log| {
        log.borrow().append(&ev).expect("append EVENT_LOG");
    });
}

/// The running supply tally (incrementally maintained).
pub fn tallies() -> SupplyTally {
    TALLIES.with(|t| *t.borrow().get())
}

/// Number of audit events appended (for the dashboard).
pub fn event_count() -> u64 {
    EVENT_LOG.with(|log| log.borrow().len())
}

// ─── Seen-set (deposit exactly-once) ─────────────────────────────────────────

/// Synchronous compare-and-set claim of a deposit hash. NO await occurs within, so
/// two concurrent callers can never both claim. A fresh `Pending` blocks others; a
/// stale claim (older than `stale_nanos`) is reclaimed, REUSING the original
/// `created_at_time` so the idempotent mint still dedups across the retry.
pub fn claim_deposit(hash: &TxHash, now_nanos: u64, stale_nanos: u64) -> ClaimResult {
    SEEN.with(|s| {
        let mut map = s.borrow_mut();
        match map.get(hash) {
            Some(SeenState::Pending {
                since_nanos,
                created_at_time,
            }) => {
                if now_nanos.saturating_sub(since_nanos) >= stale_nanos {
                    map.insert(
                        hash.clone(),
                        SeenState::Pending {
                            since_nanos: now_nanos,
                            created_at_time,
                        },
                    );
                    ClaimResult::Claimed { created_at_time }
                } else {
                    ClaimResult::InProgress
                }
            }
            Some(done) => ClaimResult::AlreadyDone(done),
            None => {
                map.insert(
                    hash.clone(),
                    SeenState::Pending {
                        since_nanos: now_nanos,
                        created_at_time: now_nanos,
                    },
                );
                ClaimResult::Claimed {
                    created_at_time: now_nanos,
                }
            }
        }
    })
}

/// Write a deposit's terminal outcome (the idempotent terminal write).
pub fn finish_deposit(hash: &TxHash, state: SeenState) {
    SEEN.with(|s| {
        s.borrow_mut().insert(hash.clone(), state);
    });
}

/// Drop a claim so a later notify re-verifies (used when the tx isn't validated).
pub fn release_deposit(hash: &TxHash) {
    SEEN.with(|s| {
        s.borrow_mut().remove(hash);
    });
}

pub fn get_deposit(hash: &TxHash) -> Option<SeenState> {
    SEEN.with(|s| s.borrow().get(hash))
}

// ─── Quarantine ──────────────────────────────────────────────────────────────

pub fn insert_quarantine(hash: &TxHash, record: QuarantineRecord) {
    QUARANTINE.with(|q| {
        q.borrow_mut().insert(hash.clone(), record);
    });
}

pub fn get_quarantine(hash: &TxHash) -> Option<QuarantineRecord> {
    QUARANTINE.with(|q| q.borrow().get(hash))
}

/// Up to `limit` quarantine records (for the governance dashboard).
pub fn quarantine_list(limit: usize) -> Vec<(TxHash, QuarantineRecord)> {
    QUARANTINE.with(|q| q.borrow().iter().take(limit).collect())
}

/// Mark a quarantine record resolved exactly once; returns false if absent or
/// already resolved (so it can never be both refunded and attributed, and a
/// refund-to-source cannot be enqueued twice).
pub fn mark_quarantine_resolved(hash: &TxHash) -> bool {
    QUARANTINE.with(|q| {
        let mut map = q.borrow_mut();
        match map.get(hash) {
            Some(mut rec) if !rec.resolved => {
                rec.resolved = true;
                map.insert(hash.clone(), rec);
                true
            }
            _ => false,
        }
    })
}

/// Re-open a quarantine record (clear `resolved`) — used when an enqueued
/// refund-to-source ultimately failed to deliver, so governance can retry it.
pub fn reopen_quarantine(hash: &TxHash) {
    QUARANTINE.with(|q| {
        let mut map = q.borrow_mut();
        if let Some(mut rec) = map.get(hash) {
            if rec.resolved {
                rec.resolved = false;
                map.insert(hash.clone(), rec);
            }
        }
    });
}

// ─── Rolling mint-cap window (Phase-1 risk control) ──────────────────────────

/// Atomically reserve `drops` against the rolling window BEFORE the mint await
/// (so concurrent in-flight mints cannot collectively exceed the cap — the
/// read-check-then-record-after-await TOCTOU the review flagged). Resets the
/// window if expired. Returns false (reserving nothing) if it would exceed `max`.
pub fn try_reserve_window(now_nanos: u64, drops: Drops, window_secs: u64, max: Drops) -> bool {
    let mut rt = runtime();
    let window_nanos = window_secs.saturating_mul(1_000_000_000);
    let in_window = if now_nanos.saturating_sub(rt.mint_window_start_nanos) >= window_nanos {
        0
    } else {
        rt.minted_in_window
    };
    if in_window.saturating_add(drops) > max {
        return false;
    }
    if in_window == 0 {
        rt.mint_window_start_nanos = now_nanos;
        rt.minted_in_window = drops;
    } else {
        rt.minted_in_window = in_window.saturating_add(drops);
    }
    set_runtime(rt);
    true
}

/// Release a window reservation (a redundant concurrent attempt, or a failed mint).
pub fn release_window(drops: Drops) {
    let mut rt = runtime();
    rt.minted_in_window = rt.minted_in_window.saturating_sub(drops);
    set_runtime(rt);
}

/// CAS terminal write: transition `hash` to `new_state` ONLY if it is still
/// `Pending` (i.e. this attempt still owns the claim). Returns true if it
/// transitioned — so the caller appends the `DepositMinted` event / records the
/// mint exactly once, even when a stale-reclaim ran a duplicate (deduped) mint.
pub fn finish_deposit_if_pending(hash: &TxHash, new_state: SeenState) -> bool {
    SEEN.with(|s| {
        let mut map = s.borrow_mut();
        match map.get(hash) {
            Some(SeenState::Pending { .. }) => {
                map.insert(hash.clone(), new_state);
                true
            }
            _ => false,
        }
    })
}

// ─── In-flight verification cap (cycle-drain guard) ──────────────────────────

/// Try to begin a deposit verification; returns false if `max` are already in
/// flight (bounds concurrent verify outcalls so they can't bleed cycles).
pub fn try_begin_verification(max: u32) -> bool {
    let mut rt = runtime();
    if rt.verifications_in_flight >= max {
        false
    } else {
        rt.verifications_in_flight += 1;
        set_runtime(rt);
        true
    }
}

pub fn end_verification() {
    let mut rt = runtime();
    if rt.verifications_in_flight > 0 {
        rt.verifications_in_flight -= 1;
        set_runtime(rt);
    }
}

// ─── Reconcile single-flight + monotonic-ledger guard ────────────────────────

/// Claim the reconcile single-flight slot (no overlapping cycles double-counting
/// breaches). Returns false if a cycle is already running.
pub fn try_begin_reconcile() -> bool {
    let mut rt = runtime();
    if rt.reconcile_running {
        false
    } else {
        rt.reconcile_running = true;
        set_runtime(rt);
        true
    }
}

pub fn end_reconcile() {
    let mut rt = runtime();
    if rt.reconcile_running {
        rt.reconcile_running = false;
        set_runtime(rt);
    }
}

/// Claim the withdrawal-engine single-flight slot (so the timer + a manual drive,
/// or overlapping ticks, can't race the FSM steps). Returns false if a tick is
/// already running.
pub fn try_begin_drive() -> bool {
    let mut rt = runtime();
    if rt.drive_running {
        false
    } else {
        rt.drive_running = true;
        set_runtime(rt);
        true
    }
}

pub fn end_drive() {
    let mut rt = runtime();
    if rt.drive_running {
        rt.drive_running = false;
        set_runtime(rt);
    }
}

/// Enforce monotonic non-decreasing reconcile ledger index: returns false (and
/// does nothing) if `ledger_index` regressed below the last reconcile; otherwise
/// records it and returns true.
pub fn advance_reconcile_ledger(ledger_index: u32) -> bool {
    let mut rt = runtime();
    if ledger_index < rt.last_reconcile_ledger_index {
        false
    } else {
        rt.last_reconcile_ledger_index = ledger_index;
        set_runtime(rt);
        true
    }
}

// ─── Withdrawals + sequence + single-in-flight serialization ─────────────────

/// Allocate a fresh withdrawal id (monotonic).
pub fn next_withdrawal_id() -> u64 {
    let mut rt = runtime();
    let id = rt.next_withdrawal_id;
    rt.next_withdrawal_id = id.saturating_add(1);
    set_runtime(rt);
    id
}

pub fn put_withdrawal(rec: WithdrawalRecord) {
    WITHDRAWALS.with(|w| {
        w.borrow_mut().insert(rec.id, rec);
    });
}

/// Increment a withdrawal's burn-attempt counter; returns the new count (bounds a
/// persistently-failing burn).
pub fn bump_burn_attempts(id: u64) -> u32 {
    WITHDRAWALS.with(|w| {
        let mut map = w.borrow_mut();
        match map.get(&id) {
            Some(mut rec) => {
                rec.burn_attempts = rec.burn_attempts.saturating_add(1);
                let n = rec.burn_attempts;
                map.insert(id, rec);
                n
            }
            None => 0,
        }
    })
}

/// CAS: transition a withdrawal `Requested -> Burned{block}` ONLY if it is still
/// `Requested`. Returns true iff it transitioned — so the driver records the owed
/// obligation + `BurnAccepted` event exactly once, even if a concurrent tick ran a
/// duplicate (ledger-deduped) burn.
pub fn burn_withdrawal_cas(id: u64, block: u64) -> bool {
    WITHDRAWALS.with(|w| {
        let mut map = w.borrow_mut();
        match map.get(&id) {
            Some(mut rec) if matches!(rec.state, WithdrawalState::Requested) => {
                rec.state = WithdrawalState::Burned { block };
                map.insert(id, rec);
                true
            }
            _ => false,
        }
    })
}

pub fn get_withdrawal(id: u64) -> Option<WithdrawalRecord> {
    WITHDRAWALS.with(|w| w.borrow().get(&id))
}

/// The oldest withdrawal whose intent is committed but burn not yet done.
pub fn first_requested_withdrawal() -> Option<WithdrawalRecord> {
    WITHDRAWALS.with(|w| {
        w.borrow()
            .iter()
            .find(|(_, rec)| matches!(rec.state, WithdrawalState::Requested))
            .map(|(_, rec)| rec)
    })
}

/// The oldest withdrawal awaiting signing (lowest id first), if any.
pub fn first_burned_withdrawal() -> Option<WithdrawalRecord> {
    WITHDRAWALS.with(|w| {
        w.borrow()
            .iter()
            .find(|(_, rec)| matches!(rec.state, WithdrawalState::Burned { .. }))
            .map(|(_, rec)| rec)
    })
}

/// The oldest withdrawal in `Submitted` state (for re-deriving the in-flight slot
/// if it was orphaned by a trap/upgrade — the saga-resume safety net).
pub fn first_submitted_withdrawal() -> Option<WithdrawalRecord> {
    WITHDRAWALS.with(|w| {
        w.borrow()
            .iter()
            .find(|(_, rec)| matches!(rec.state, WithdrawalState::Submitted { .. }))
            .map(|(_, rec)| rec)
    })
}

/// Current custody next-Sequence, initializing from the chain value if unset.
pub fn current_sequence(chain_sequence: u32) -> u32 {
    let mut rt = runtime();
    match rt.custody_next_sequence {
        Some(s) => s,
        None => {
            rt.custody_next_sequence = Some(chain_sequence);
            set_runtime(rt);
            chain_sequence
        }
    }
}

/// Advance the sequence — a tx consumed it (tesSUCCESS or a landed tec).
pub fn advance_sequence() {
    let mut rt = runtime();
    if let Some(s) = rt.custody_next_sequence {
        rt.custody_next_sequence = Some(s.saturating_add(1));
        set_runtime(rt);
    }
}

/// Force the local Sequence counter to a value (re-sync to the chain after an
/// anomaly where the on-chain sequence advanced past ours).
pub fn set_sequence(seq: u32) {
    let mut rt = runtime();
    rt.custody_next_sequence = Some(seq);
    set_runtime(rt);
}

/// Operator-hold: set on a withdrawal anomaly; blocks new burns/signs (the drive
/// engine checks it) until governance investigates and clears it.
pub fn operator_hold() -> bool {
    runtime().operator_hold
}

pub fn set_operator_hold(hold: bool) {
    let mut rt = runtime();
    rt.operator_hold = hold;
    set_runtime(rt);
}

/// Reset the TRANSIENT single-flight/concurrency guards. IC traps don't run Drop,
/// so a trap (or an upgrade) mid-cycle can leak `reconcile_running` /
/// `verifications_in_flight`; this is called from `post_upgrade` and is exposed to
/// governance for mid-session recovery (the in-flight WITHDRAWAL slot is NOT reset
/// — it tracks a real submitted tx and is re-derived/confirmed, not cleared).
pub fn reset_transient_guards() {
    let mut rt = runtime();
    rt.reconcile_running = false;
    rt.drive_running = false;
    rt.verifications_in_flight = 0;
    set_runtime(rt);
}

/// Claim the single in-flight slot for `id` (synchronous; no await within). The
/// claim IS the signing lock — at most one signed custody tx exists at a time.
pub fn try_set_in_flight(id: u64) -> bool {
    let mut rt = runtime();
    if rt.in_flight_withdrawal.is_some() {
        false
    } else {
        rt.in_flight_withdrawal = Some(id);
        set_runtime(rt);
        true
    }
}

pub fn in_flight_withdrawal() -> Option<u64> {
    runtime().in_flight_withdrawal
}

pub fn clear_in_flight() {
    let mut rt = runtime();
    if rt.in_flight_withdrawal.is_some() {
        rt.in_flight_withdrawal = None;
        set_runtime(rt);
    }
}

/// Owed-but-unsent obligation (the invariant's `owed_unsent_withdrawals` term).
pub fn add_owed(drops: Drops) {
    let mut rt = runtime();
    rt.owed_drops = rt.owed_drops.saturating_add(drops);
    set_runtime(rt);
}

pub fn sub_owed(drops: Drops) {
    let mut rt = runtime();
    rt.owed_drops = rt.owed_drops.saturating_sub(drops);
    set_runtime(rt);
}

pub fn owed_drops() -> Drops {
    runtime().owed_drops
}

/// Reset all singleton + collection state to empty — TEST ONLY, for isolating
/// driver tests that share the thread-local stable structures.
#[cfg(test)]
pub fn reset_for_test() {
    set_runtime(Runtime::default());
    set_config(Config::default());
    TALLIES.with(|t| {
        t.borrow_mut()
            .set(SupplyTally::default())
            .expect("reset tallies");
    });
    WITHDRAWALS.with(|w| {
        let keys: Vec<u64> = w.borrow().iter().map(|(k, _)| k).collect();
        let mut m = w.borrow_mut();
        for k in keys {
            m.remove(&k);
        }
    });
    SEEN.with(|s| {
        let keys: Vec<TxHash> = s.borrow().iter().map(|(k, _)| k).collect();
        let mut m = s.borrow_mut();
        for k in keys {
            m.remove(&k);
        }
    });
    QUARANTINE.with(|q| {
        let keys: Vec<TxHash> = q.borrow().iter().map(|(k, _)| k).collect();
        let mut m = q.borrow_mut();
        for k in keys {
            m.remove(&k);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_through_stable_cell() {
        let cfg = Config {
            governance_principal: Principal::from_slice(&[1; 16]),
            ledger_id: Principal::from_slice(&[2; 16]),
            schnorr_key_name: "key_1".to_string(),
            custody_index: 0,
            fee_drops: 42,
            min_deposit_drops: 1_000,
            max_mint_per_tx_drops: 10,
            max_mint_per_window_drops: 100,
            mint_window_secs: 60,
            last_ledger_buffer: 75,
            max_tags_per_owner: 5,
            operator_capital_drops: 1_000_000,
            reconcile_tolerance_drops: 10,
            reconcile_interval_secs: 0,
        };
        set_config(cfg.clone());
        assert_eq!(config(), cfg);
    }

    #[test]
    fn config_storable_within_bound() {
        let cfg = Config::default();
        assert!(cfg.to_bytes().len() <= 1024);
        assert_eq!(Config::from_bytes(cfg.to_bytes()), cfg);
    }
}
