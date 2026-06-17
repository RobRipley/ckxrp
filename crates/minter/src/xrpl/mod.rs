//! XRP Ledger integration glue for the ckXRP minter — the IC-coupled half of the
//! XRPL rail (the pure address/codec/sign primitives live in the `xrpl-core`
//! crate).
//!
//! - [`config`]   — chain id, decimals, the Schnorr key name (the mainnet/testnet
//!   switch), and the `ChainId` newtype used by derivation paths.
//! - [`ted25519`] — threshold Ed25519 derive/sign via the management canister and
//!   the custody-account derivation path.
//! - [`rpc`]      — rippled JSON-RPC over HTTPS outcalls: consensus-safe transforms,
//!   parsers (including the partial-payment-safe `delivered_amount`), and the
//!   consensus-retry-wrapped async calls.

pub mod config;
pub mod rpc;
pub mod ted25519;
