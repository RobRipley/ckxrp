# XRP-11 reserve evidence on XRPL Testnet

On 2026-12-13 UTC, Ripple and Honeycluster reported the same validated ledger and the same balance for the public protocol genesis account. Both `account_info` reads at ledger 466,184 returned HTTP 200, `validated: true`, account `rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh`, and 184,927,982 drops. Both responses and both ledger headers reported hash `B76A6C727693C18AD6F5553B156018B8732F0323B045A5706D47ADC87A8E9CDD`. [XRPL operator directory](https://xrpl.org/docs/tutorials/public-servers#test-networks) · [XRPL special addresses](https://xrpl.org/docs/concepts/accounts/addresses#special-addresses)

The four requests used HTTPS JSON-RPC with certificate verification, a 5-second connection timeout, a 12-second request timeout, and a 16 KiB response limit. The Ripple `ledger` request selected `"validated"`. The Honeycluster `ledger` request used index `466184`. Both set `transactions` and `expand` to `false`. Each `account_info` request specified the genesis account, the numeric index `466184`, and `strict: true`. Both endpoints are documented as Testnet services. Their matching validated ledger and state hashes establish a common ledger for this sample. Tatum was unnecessary. [Normalized response pair and provenance](capture-466184.json)

Replay the captured response pair with the opt-in build via Cargo on the host:

```sh
cargo test --offline -j 2 -p ckxrp-minter --lib \
  --features independent-verification testnet_reserve_capture
```

The host replay checks ledger hashes against the captured headers, then runs both bodies through the canister's reserve transform and verifier. The control adds one drop to the captured secondary balance in memory and expects a dispute. The verifier compares account, ledger index, and balance. Hash agreement is corroborated separately in this capture.

Run the same pair through the opt-in minter and stock ledger in PocketIC:

```sh
tools/run-pocketic-e2e.sh reserve-replay
```

The harness checks the original account and ledger hashes, then substitutes the local custody address in both bodies for canister replay. Both manual and timer reconciliation first ask for the validated ledger, then pin the second request to numeric index `466184`. The matching pair reports a surplus of 183,927,982 drops against the local fixture. The one-drop mismatch returns a dispute manually and logs a dispute on the timer. A probe at `466183` succeeds after the disputed timer turn and fails as stale after the matching timer turn, proving which turn advanced the checkpoint.

The opt-in canister's reserve reads use `https://reserve-primary.invalid/` and `https://reserve-c.invalid/`, which PocketIC intercepts locally. The public capture URLs are provenance for the recorded responses. Provider uptime, backend independence, and live canister HTTPS transport remain unverified. This sample records one observation at one ledger.
