//! Native-XRP chain configuration for the ckXRP minter.
//!
//! ckXRP custodies native XRP on the XRP Ledger at a single threshold-Ed25519
//! account and mints an IC-native ICRC token 1:1. Mainnet vs testnet is selected
//! by the rippled RPC URL in `rpc`, keyed off the Schnorr key name, NOT by the
//! chain id here.

use candid::{CandidType, Deserialize};

/// Internal key for the XRP Ledger derivation domain. XRP has no EVM-style
/// numeric chain id, so we use its SLIP-44 coin type (144) as a stable, mnemonic
/// constant that prefixes every threshold-key derivation path — keeping ckXRP's
/// keys distinct from any other chain that shares the same Ed25519 key name.
#[derive(CandidType, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChainId(pub u64);

/// The XRP Ledger derivation domain (SLIP-44 coin type 144).
pub const XRP_CHAIN_ID: ChainId = ChainId(144);

/// Native XRP is 6 decimals: 1 XRP = 1_000_000 drops. ckXRP uses the SAME 6
/// decimals so 1 ckXRP base unit ≡ 1 drop and minting is exact (no rounding).
/// (Drops are the on-wire integer unit; `Amount`/`Fee`/`Balance` in `rpc` are all
/// drops.)
pub const XRP_NATIVE_DECIMALS: u8 = 6;

/// Threshold-Ed25519 key name. `test_key_1` is the IC test key used on
/// testnet/staging; switch to `key_1` for production mainnet. The XRP rail keeps
/// its keys distinct from any other chain by using a DIFFERENT derivation path
/// (the chain-id 144 prefix), not a different key name — see `ted25519`.
///
/// The `rpc` module selects the rippled cluster (mainnet vs altnet testnet) by
/// this same name, so the key name is the single switch between environments.
pub fn xrp_schnorr_key_name() -> String {
    "test_key_1".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xrp_chain_id_is_slip44_144() {
        // SLIP-44: XRP = 144. This constant prefixes every derivation path; a
        // change here re-derives every address, so it is pinned by this test.
        assert_eq!(XRP_CHAIN_ID.0, 144);
    }

    #[test]
    fn native_decimals_is_six() {
        assert_eq!(XRP_NATIVE_DECIMALS, 6);
    }

    #[test]
    fn default_key_name_is_test_key() {
        // Production deploys must flip this to `key_1`; the default is the test
        // key so a misconfigured deploy talks to altnet, never mainnet.
        assert_eq!(xrp_schnorr_key_name(), "test_key_1");
    }
}
