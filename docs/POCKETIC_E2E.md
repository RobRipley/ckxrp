# Real-replica end-to-end test (PocketIC)

Two layers of end-to-end coverage:

1. **Network-free flow test (CI guard, runs today):**
   [`crates/minter/src/e2e.rs`](../crates/minter/src/e2e.rs) composes the whole
   minter through the `RippledClient` / `LedgerClient` / `ThresholdSigner` trait
   fakes — deposit → mint → reconcile, withdraw → burn → submit → confirm →
   reconcile, quarantine → attribute-and-mint, and never-lands → refund — asserting
   the supply invariant holds across the lifecycle. Runs under plain `cargo test`.

2. **Real-replica test (audit / pre-testnet, requires artifacts):** validate the
   minter against a **stock `ic-icrc1-ledger`** under PocketIC, which is the only
   way to confirm the deploy-time assumptions the fakes cannot:
   - a burn (`icrc2_transfer_from` user → minting account) decreases
     `icrc1_total_supply` by **exactly** the requested amount (minting-account
     transfers are fee-exempt — see [`ledger/README.md`](../ledger/README.md));
   - a mint increases it by exactly the amount;
   - the real candid encoding of every endpoint round-trips.

## Running the real-replica test

The minter reaches rippled via **HTTPS outcalls**, so the harness mocks those with
PocketIC's canister-HTTP API (canned `tx` / `account_info` / `submit` / `server_state`
responses) — there is no mock-rippled canister. Steps:

```sh
# Pin the versions you audit.
IC_COMMIT=<dfinity/ic release commit> ./tools/fetch-test-artifacts.sh
POCKET_IC_BIN=.test-artifacts/pocket-ic \
  cargo test -p ckxrp-minter --features pocketic_e2e -- --ignored
```

The harness installs the minter + a real `ic-icrc1-ledger` (minting account = the
minter), then for each scenario step provides the matching mocked rippled outcall
response and asserts the on-ledger `total_supply` delta equals the credited/burned
amount. It is feature-gated (`pocketic_e2e`) and `--ignored` so the default build
stays network- and artifact-free; wire it into CI once the pinned versions are
chosen. The `pocket-ic` dev-dependency is added only under that feature.

> Status: the fakes-based flow (layer 1) is the verified CI guard today. The
> real-replica harness (layer 2) is wired for the audit/testnet milestone, when the
> exact `ic-icrc1-ledger` release and `pocket-ic` version are pinned. The spec
> requires proving the system on XRPL **altnet** before any real funds — that
> testnet run is the final layer beyond PocketIC.
