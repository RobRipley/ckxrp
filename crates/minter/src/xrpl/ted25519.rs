//! Threshold Ed25519 (Schnorr) key derivation + signing for the XRP Ledger.
//!
//! The management canister's threshold Schnorr Ed25519 signer signs the full
//! message with NO prehash, which is exactly what XRPL Ed25519 (PureEdDSA) wants
//! (the SHA-512 happens inside Ed25519). The signing message is
//! `STX\0 ‖ unsigned_blob` (see `xrpl_core::sign::signing_message`).
//!
//! ic-cdk's typed `schnorr` module is not used here; the management canister is
//! called directly with the candid structs hand-mirrored below (verified against
//! the management canister .did).
//!
//! XRP gets its OWN derivation path (the chain-id-144 prefix) so its keypair is
//! distinct from any other chain that shares the same Ed25519 key name.

use candid::{CandidType, Deserialize, Principal};

use super::config::{xrp_schnorr_key_name, ChainId};
use xrpl_core::classic_address_from_ed25519_pubkey;

// ─── Derivation paths ────────────────────────────────────────────────────────

/// The custody account derivation path: `[chain_id LE, "custody", index LE]`.
///
/// ckXRP uses a SINGLE custody account (`index == 0`) plus per-user destination
/// tags (the exchange model). The `index` parameter is the seam for a future
/// rotating pool of custody accounts: each index yields a distinct XRPL address
/// under the same threshold key, so growing to N accounts is a localized change
/// that does not touch the tag registry or the deposit/withdraw machinery.
pub fn custody_derivation_path(chain: ChainId, index: u32) -> Vec<Vec<u8>> {
    vec![
        chain.0.to_le_bytes().to_vec(),
        b"custody".to_vec(),
        index.to_le_bytes().to_vec(),
    ]
}

// ─── Management-canister Schnorr candid structs (hand-mirrored) ──────────────
// Source: management canister .did.

#[derive(CandidType, Deserialize, Clone, Debug)]
pub enum SchnorrAlgorithm {
    #[serde(rename = "ed25519")]
    Ed25519,
    #[serde(rename = "bip340secp256k1")]
    Bip340Secp256k1,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct SchnorrKeyId {
    pub algorithm: SchnorrAlgorithm,
    pub name: String,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct SchnorrPublicKeyArgument {
    pub canister_id: Option<Principal>,
    pub derivation_path: Vec<Vec<u8>>,
    pub key_id: SchnorrKeyId,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct SchnorrPublicKeyResponse {
    pub public_key: Vec<u8>,
    pub chain_code: Vec<u8>,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct SignWithSchnorrArgument {
    pub message: Vec<u8>,
    pub derivation_path: Vec<Vec<u8>>,
    pub key_id: SchnorrKeyId,
}

#[derive(CandidType, Deserialize, Clone, Debug)]
pub struct SignWithSchnorrResponse {
    pub signature: Vec<u8>,
}

fn key_id() -> SchnorrKeyId {
    SchnorrKeyId {
        algorithm: SchnorrAlgorithm::Ed25519,
        name: xrp_schnorr_key_name(),
    }
}

/// Validate a management-canister Ed25519 pubkey is exactly 32 bytes.
fn require_pubkey32(bytes: &[u8]) -> Result<[u8; 32], String> {
    bytes
        .try_into()
        .map_err(|_| format!("expected 32-byte Ed25519 pubkey, got {}", bytes.len()))
}

/// Async: derive the raw 32-byte Ed25519 pubkey AND its XRPL classic address from
/// the management canister. `schnorr_public_key` is FREE (no cycles attached).
pub async fn derive_xrp_address(
    derivation_path: Vec<Vec<u8>>,
) -> Result<([u8; 32], String), String> {
    let arg = SchnorrPublicKeyArgument {
        canister_id: None,
        derivation_path,
        key_id: key_id(),
    };
    let (res,): (SchnorrPublicKeyResponse,) = ic_cdk::api::call::call(
        Principal::management_canister(),
        "schnorr_public_key",
        (arg,),
    )
    .await
    .map_err(|(code, msg)| format!("{code:?}: {msg}"))?;
    let pubkey = require_pubkey32(&res.public_key)?;
    let address = classic_address_from_ed25519_pubkey(&pubkey);
    Ok((pubkey, address))
}

/// Cycles for one threshold-Ed25519 signature. Published cost is ~26B; attach 30B
/// of headroom (unused cycles are refunded). We sign only on real ops.
const SIGN_WITH_SCHNORR_CYCLES: u128 = 30_000_000_000;

/// Async: sign `message` with threshold Ed25519 at `derivation_path`, returning
/// the 64-byte Ed25519 signature. For XRPL, `message` is `STX\0 ‖ unsigned_blob`
/// (the signer must NOT prehash).
pub async fn sign_message(
    message: Vec<u8>,
    derivation_path: Vec<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let arg = SignWithSchnorrArgument {
        message,
        derivation_path,
        key_id: key_id(),
    };
    let (res,): (SignWithSchnorrResponse,) = ic_cdk::api::call::call_with_payment128(
        Principal::management_canister(),
        "sign_with_schnorr",
        (arg,),
        SIGN_WITH_SCHNORR_CYCLES,
    )
    .await
    .map_err(|(code, msg)| format!("{code:?}: {msg}"))?;
    if res.signature.len() != 64 {
        return Err(format!(
            "expected 64-byte Ed25519 signature, got {}",
            res.signature.len()
        ));
    }
    Ok(res.signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xrpl::config::XRP_CHAIN_ID;

    #[test]
    fn custody_path_is_deterministic_and_index_distinct() {
        // The single custody account is index 0; it must be stable across calls
        // (the address is derived from it and must never move).
        assert_eq!(
            custody_derivation_path(XRP_CHAIN_ID, 0),
            custody_derivation_path(XRP_CHAIN_ID, 0)
        );
        // A future pool: each index is a distinct path (distinct address).
        assert_ne!(
            custody_derivation_path(XRP_CHAIN_ID, 0),
            custody_derivation_path(XRP_CHAIN_ID, 1)
        );
    }

    #[test]
    fn custody_path_is_chain_scoped() {
        // The chain-id prefix keeps XRP custody paths distinct from any other
        // chain that might share the same Ed25519 key name.
        assert_ne!(
            custody_derivation_path(XRP_CHAIN_ID, 0),
            custody_derivation_path(ChainId(501), 0)
        );
    }

    #[test]
    fn custody_path_shape_is_chain_label_index() {
        let p = custody_derivation_path(XRP_CHAIN_ID, 7);
        assert_eq!(p.len(), 3);
        assert_eq!(p[0], 144u64.to_le_bytes().to_vec());
        assert_eq!(p[1], b"custody".to_vec());
        assert_eq!(p[2], 7u32.to_le_bytes().to_vec());
    }

    #[test]
    fn require_pubkey32_rejects_wrong_length() {
        assert!(require_pubkey32(&[0u8; 31]).is_err());
        assert!(require_pubkey32(&[0u8; 33]).is_err());
        assert!(require_pubkey32(&[0u8; 32]).is_ok());
    }
}
