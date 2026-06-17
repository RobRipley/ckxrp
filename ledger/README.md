# ckXRP ledger

ckXRP is a standard ICRC-1/2/3 token on DFINITY's stock `ic-icrc1-ledger`. The
**minter canister is the ledger's minting account**: minting = a transfer FROM the
minting account (deposits), burning = a transfer TO the minting account
(withdrawals). There is no custom ledger code — this directory holds only the
deployment artifacts and init args.

## Getting the ledger wasm + candid

The `ic-icrc1-ledger` wasm and candid are published with each IC release. Fetch the
versions you intend to audit/deploy and drop them here as:

- `ledger/ic-icrc1-ledger.wasm.gz`
- `ledger/ledger.did`

For a pinned release `<IC_COMMIT>`:

```sh
curl -sSL -o ledger/ic-icrc1-ledger.wasm.gz \
  "https://download.dfinity.systems/ic/<IC_COMMIT>/canisters/ic-icrc1-ledger.wasm.gz"
curl -sSL -o ledger/ledger.did \
  "https://raw.githubusercontent.com/dfinity/ic/<IC_COMMIT>/rs/ledger_suite/icrc1/ledger/ledger.did"
```

These are downloaded artifacts (git-ignored: `*.wasm.gz`); pin the commit in the
deploy runbook so the audited bytes are reproducible.

## Init args (the parameters that matter)

ckXRP uses **6 decimals** so 1 ckXRP base unit ≡ 1 drop (1 XRP = 1,000,000 drops),
making mint/burn exact. The minting account is the deployed minter principal.

```candid
(variant {
  Init = record {
    token_symbol = "ckXRP";
    token_name = "Chain-Key XRP";
    decimals = opt 6;
    minting_account = record { owner = principal "<MINTER_CANISTER_ID>" };
    transfer_fee = 1_000 : nat;          // 0.001 ckXRP; tune as needed
    metadata = vec {};
    initial_balances = vec {};
    feature_flags = opt record { icrc2 = true };   // ICRC-2 ON (withdraw uses approve)
    archive_options = record {
      num_blocks_to_archive = 1_000 : nat64;
      trigger_threshold = 2_000 : nat64;
      controller_id = principal "<GOVERNANCE_OR_MINTER>";
      cycles_for_archive_creation = opt (10_000_000_000_000 : nat64);
      max_message_size_bytes = null;
      node_max_memory_size_bytes = opt (3_221_225_472 : nat64);
      max_transactions_per_response = null;
      more_controller_ids = null;
    };
  }
})
```

### Assertions the minter relies on (verified in the P4 PocketIC e2e)

- **Minting-account transfers are fee-exempt.** A burn
  (`icrc2_transfer_from` user → minting account) must decrease `total_supply` by
  *exactly* the requested amount, and a mint (minting account → user) must increase
  it by exactly the amount. The minter builds each owed obligation from the
  **actual `total_supply` delta / returned block**, not the request, so a
  misconfigured fee surfaces as a reconcile mismatch rather than a silent loss —
  but the deploy MUST keep minting-account transfers fee-exempt.
- **ICRC-2 is enabled** (`feature_flags.icrc2 = true`) — withdrawals use
  `icrc2_approve` + `icrc2_transfer_from`.
- **`decimals = 6`.**
