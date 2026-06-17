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
use ic_stable_structures::{DefaultMemoryImpl, StableCell};
use std::borrow::Cow;
use std::cell::RefCell;

use self::registry::Registry;

/// Concrete memory backing every stable structure.
pub type Memory = VirtualMemory<DefaultMemoryImpl>;

// ─── Memory-id allocation (assign once; never reuse a retired id) ────────────
const MEM_CONFIG: MemoryId = MemoryId::new(0);
const MEM_TAG_FWD: MemoryId = MemoryId::new(1);
const MEM_TAG_REV: MemoryId = MemoryId::new(2);
const MEM_TAG_PER_OWNER: MemoryId = MemoryId::new(3);
const MEM_RUNTIME: MemoryId = MemoryId::new(9);
// Reserved for later phases (declared so ids are never accidentally reused):
//   4 = event-log index, 5 = event-log data, 6 = seen-set,
//   7 = withdrawals, 8 = quarantine.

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
    set_runtime(rt);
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
