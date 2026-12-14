# ckXRP local integration with PocketIC

The isolated [PocketIC test crate](../tools/pocketic/Cargo.toml) installs the current minter Wasm and DFINITY's stock ICRC ledger. The default suite covers XRP-02 through XRP-04. The opt-in XRP-09 suite exercises independent deposit and reserve verification through the installed canister. The production Cargo workspace still runs its [in-process flow tests](../crates/minter/src/e2e.rs) with `cargo test --locked`.

## Run the local suite

Use Rust 1.92.0, the `wasm32-unknown-unknown` target, and a host that can start a PocketIC loopback listener. On a fresh machine, populate the dependency caches first.

```sh
rustup target add wasm32-unknown-unknown
cargo fetch --locked
cargo fetch --locked --manifest-path tools/pocketic/Cargo.toml
./tools/fetch-test-artifacts.sh
```

The fetch script stages PocketIC 9.0.3 and the Wasm named by [the ledger release pin](../ledger/.ic-commit) under the ignored `target/pocketic-artifacts/` directory. The runner also accepts an existing `POCKET_IC_BIN` and `CKXRP_LEDGER_WASM`. Its default ledger lookup checks `ledger/ic-icrc1-ledger.wasm.gz` before the fetched copy, and it verifies the SHA256 before installation. The tracked Candid files are read-only inputs.

```sh
./tools/run-pocketic-e2e.sh smoke       # XRP-02
./tools/run-pocketic-e2e.sh accounting  # both XRP-03 scenarios
./tools/run-pocketic-e2e.sh upgrade     # both XRP-04 scenarios
./tools/run-pocketic-e2e.sh             # all five tests
```

The runner builds the minter from the current checkout and compiles the host harness offline with two Cargo build jobs. Tests run serially, with a fresh replica state for each scenario. The harness drives ingress one round at a time with virtual time fixed during manual steps. It advances by one withdrawal interval per timer turn in XRP-04. It feeds explicit JSON-RPC responses through PocketIC's HTTP mock API, checks the destination URL and method of each request, and checks ordering where one read depends on another. Schnorr public-key derivation and Ed25519 signing use PocketIC's local fiduciary-subnet test key. A platform sandbox that blocks loopback binding will prevent the replica from starting.

Run XRP-09 after the deposit and reserve implementations are present in the checkout.

```sh
./tools/run-pocketic-e2e.sh independent
./tools/run-pocketic-e2e.sh reserve-replay
./tools/run-pocketic-e2e.sh caller-limit
```

These commands build the minter with `independent-verification`. The `independent` command selects the three XRP-09 tests, and `reserve-replay` selects the two XRP-11 tests. Both use `target/pocketic-independent-minter/`. The `caller-limit` command selects the XRP-19 limiter test and builds a frozen copy of the sources in a disposable directory. It uses Python 3.11 or later to create and verify that snapshot.

## Verified inputs on 12 December 2026

PocketIC Rust client **9.0.2** with server **9.0.3** on Apple Silicon macOS. Ledger revision **`93274f1726d9575389004069c4a46a32084051f5`**. The fresh downloads matched the cached PocketIC executable and ledger gzip byte for byte. The pre-existing instructions referred to a missing `pocketic_e2e` feature and the old fetch script defaulted to server 14.0.0. The isolated crate and runner are the replacements. The pinned ledger's Candid init uses both `icrc2` and `icrc152` flags. The fixture sets them to `true` and `false` respectively and leaves the fee collector unset.

| Input | SHA256 |
| --- | --- |
| Stock ledger gzip | `f4582af3f64829ea137fa2e9d8a2af81d6e366ca8ae8ee825c608ac0de8fc6ef` |
| PocketIC 9.0.3 arm64-darwin executable | `e4daad1f7cb6617505f21829bf02737bfe43707a3dc1c06282f37c863433ff3d` |
| Ledger Candid | `6ce029d5dc6a430bd9cdc8adcabfb32f7e497dcafaa360974d3d1770b225df52` |
| Minter Candid | `0e7988c910afb43a325beca307873c309b7cd33ef5464a8b5a1ec13070319346` |
| Rebuilt minter Wasm | `276996430e79ea88609243d621676338eee132beb30516c4304a7bc4695be50e` |

Minter build source was HEAD `1ecc5d96375160e651de05157142488477aaba82` with concurrent local changes present. The tracked build input diff SHA256 was `fbca28c3482d78d8333cf671310a05cd49df5e217fec7f6004d5dbf361c7939a`. The runner prints the build input status, a hash of its tracked diff and the hashes of both Cargo lockfiles. The Wasm hash identifies the installed artifact.

## XRP-02 and XRP-03 observations

The smoke test verifies the ledger is ready, advertises ICRC-1/2/3, uses six decimals and reports the minter as its minting account. The user's balance, the minting account balance and total supply start at zero. The minter returns a valid custody address and the same registered tag on a repeated call. A simulated `txnNotFound` deposit stays pending with zero supply. Reconciliation returns `Ok` with the 1,000,000-drop custody reserve.

Each accounting case starts with an empty ledger. The deposit asks for 10,000,000 drops and delivers 8,000,000. Repeat notification returns the original mint block and adds zero ledger entries. All amounts below are integer drops or ckXRP base units. The wallet and total supply are equal in this fixture. Quarantine is zero at each checkpoint, and pending mints are zero at the quiescent checks.

| Checkpoint | Wallet and supply | Event-derived supply | Mock custody | Owed | Custody above obligations |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fresh baseline | 0 | 0 | 1,000,000 | 0 | 0 |
| Mint and repeat notify | 8,000,000 | 8,000,000 | 9,000,000 | 0 | 0 |
| Approval | 7,999,000 | 8,000,000 | 9,000,000 | 0 | 1,000 |
| Burn and submit | 2,999,000 | 3,000,000 | 9,000,000 | 5,000,000 | 1,000 |
| Validated success | 2,999,000 | 3,000,000 | 4,000,000 | 0 | 1,000 |
| Validated `tecPATH_DRY` | 7,999,000 | 8,000,000 | 8,999,980 | 0 | 980 |

The stock ledger records one deposit mint, one 1,000-unit approval fee and one 5,000,000-unit burn in each case. The ledger supply stays 1,000 units below event-derived supply after approval because the ledger burns that fee. The harness checks the locally signed Payment's destination, tag, amount, fee and hash. Each scenario receives one simulated submit and a confirmation lookup by the same hash. Success simulates a 4,999,980-drop payout and a 20-drop fee with no refund. A validated failure simulates zero payout and a 20-drop fee, and the ledger records exactly one full 5,000,000-unit refund. Two further manual drives stay idle in each terminal case.

The mocked reserve includes 1,000,000 drops of operator capital. Approval burns ckXRP without spending XRP, leaving 1,000 drops above recorded obligations. The definitive-failure fee consumes 20 of those drops. The minter reports the resulting 1,000- and 980-drop amounts as `UnexplainedSurplus`. The fixture explains both and verifies zero breach streak, halt or operator hold. The reconciliation verdict and terminal ledger entries provide the evidence for cleared obligations.

## XRP-04 upgrade observations

The upgrade filter passed both scenarios on 12 December 2026. The full suite then passed all five tests against the artifact hashes above.

Both scenarios call PocketIC's `upgrade_canister` with the same Wasm and minter ID, after the mocked submit has returned and while the withdrawal is still `Submitted`. The ledger stays installed with its original three blocks. Withdrawal ID `0`, amount 5,000,000, sequence 42, last ledger sequence 9,000,075 and hash `EB9608836D370C3AE47348C2592A1958729137077BDBDFB52E5AE01A78E7FDF0` read back identically across the upgrade. With 9,000,000 drops of mock custody and 2,999,000 units of ledger supply, the unchanged 1,000-drop reconciliation surplus accounts for a preserved 5,000,000-drop obligation.

| Fresh scenario | Timer turns after upgrade | Terminal ledger and withdrawal evidence |
| --- | --- | --- |
| Delayed success | At +15 s, lookup of the saved hash returned `txnNotFound` while the account sequence had advanced to 43. The withdrawal stayed submitted with the same ID and hash. At +30 s, lookup of the same hash returned validated `tesSUCCESS`. | `Confirmed` at ledger 9,000,001, three original blocks, no refund, supply 2,999,000, zero owed. |
| Definitive failure | At +15 s, lookup of the saved hash returned validated `tecPATH_DRY`. | `Refunded` at ledger block 3, one new mint of 5,000,000 to the original wallet, supply 7,999,000, zero owed. |

Each full outcall trace contains one submit before upgrade and one terminal lookup. The delayed result adds one read-only lookup. The minter's `attempts` field rises from 1 to 2 on that pending poll, while the HTTP trace accounts for the actual submit count. Two further timer intervals per scenario produced no XRPL requests, ledger entries or status changes. Final reconciliation showed only the fee-related 1,000- and 980-drop surpluses described above.

The evidence covers a same-Wasm lifecycle upgrade with mocked XRPL and virtual time. Outstanding obligations are inferred from reconciliation against the known fixture reserves and verified ledger supply. The duplicate check covers the two observed intervals after settlement. The test makes no manual withdrawal-drive calls after upgrade.

## XRP-09 independent verification

All three XRP-09 tests passed on 12 December 2026 against opt-in minter Wasm SHA256 `2088a6ef3506d0a8054371b68533aa95e1a564b89114d0b1dc6b4f5a881a0a3c`, with the same pinned ledger and PocketIC server. The build used HEAD `1ecc5d96375160e651de05157142488477aaba82` and local implementation changes. The tracked build input diff SHA256 was `13d8f06d31362e9e80c026a91af69cf522168af63c373dc1997e122980944e27`. The runner also reports hashes for any untracked files under `crates/`.

The five default integration tests passed against the same checkout with default minter Wasm SHA256 `4c9ef5cbe671804279900cf1193c5d33b15454b19938021b07968f865d68d77b`. This regression run covered withdrawal signing, submission and timer-driven settlement.

The deposit fixture gives `deposit-a.invalid` a flat XRPL v1 response and `deposit-b.invalid` a v2 response with nested `tx_json`. Each identifies the validated transaction by hash and ledger index and supplies the Payment fields and `meta.delivered_amount`. The opt-in reserve fixture returns validated `account_info` data from `reserve-primary.invalid` and requires the `reserve-c.invalid` request to pin the primary response's numeric ledger index.

| Scenario | Observed result |
| --- | --- |
| Matching deposit observations | A 10,000,000-drop requested Payment that delivers 8,000,000 has exactly one mint to the registered account. A repeat returns the original mint block without further XRPL reads. |
| Conflicting deposit observations or missing source | Different delivered amount, wrong transaction hash, different validated index and HTTP 503 each leave the deposit pending with zero new credit. A matching retry mints the delivered amount once. |
| Reserve agreement and invalid evidence | Matching adequate reserves return `Ok`. A conflicting balance, HTTP 503, incorrect account, unvalidated response and stale index each produce a reserve evidence error with no new breach. |
| Confirmed shortfall | Two matching 120-drop shortfalls at separate ledger indices increment the breach count from zero to one to two and halt the minter. A source outage between them leaves the first confirmed breach intact. The ledger balance and supply remain at 8,000,000. |

The fixture exercises the installed minter's Candid calls and HTTP transforms, using separate scripted origins. Live provider independence, real-time availability and production network behavior remain outside this evidence.

## XRP-11 captured reserve replay

Both XRP-11 tests passed on 13 December 2026 against opt-in minter Wasm SHA256 `ab61f89a8d995ca478ef91ede6dc116f7b5946f13cb242e03e5381ff35d8a89f`. The [Ripple and Honeycluster capture](../tools/testnet/reserve/capture-466184.json) has SHA256 `0e56ed7ad05419fcd2b8d22b76132f8b81233d717b7595ca8a67d7d9308aec45`. The harness checks the captured account identity, validated ledger index and ledger and state hashes before replacing only the response `Account` field with the local canister's custody address derived with a PocketIC test key. The captured balance remains 184,927,982 drops.

The follow-up regression run passed all three XRP-09 tests with the same opt-in Wasm and all five default tests.

Both entry points send `account_info` to `reserve-primary.invalid` at `"validated"`, then to `reserve-c.invalid` pinned to numeric ledger **466,184**. In the one-drop negative control, only the secondary balance rises to 184,927,983. Manual `force_reconcile` returns the explicit balance dispute. Agreement returns `UnexplainedSurplus { surplus: 183927982 }` with the stock ledger at zero supply and 1,000,000 drops of configured operator capital.

The timer runs on a fresh fixture with 300-second advances of replica time. After the disputed timer turn, an agreed synthetic probe at **466,183** returns `Ok`. After the matching timer turn at **466,184**, the same probe fails with `reconcile skipped: validated ledger index regressed`. This verifies the timer advances the last accepted ledger only on agreement. Both timer turns preserve the public breach count, halt state and event count. The replay exercises the minter's canister HTTP path entirely with PocketIC mocks. Live canister connectivity, provider independence and actual ckXRP reserves remain outside this evidence.

## XRP-19 public per-caller deposit limiter

The fixture calls `notify_deposit` on a disposable minter alongside the stock ledger. It registers separate destination tags for two synthetic callers and uses the feature-enabled independent verification path. One mocked source recognizes a fixed payment while the other initially returns `txnNotFound`. A successful response pair delivers 8,000,000 drops. Virtual time advances first by 59 seconds and then by one second. The mock driver fails on unexpected HTTP requests, and the test inspects the exact mint blocks, wallet balances, supply and minter events.

The focused test passed on **13 December 2026 Pacific time** against minter Wasm SHA256 `2fdbe424385a2f22812eeeca0180c0d2bb6f4e86ef0cef9f81b06d97b7186178`. The first caller's eight admitted attempts made 16 mock provider reads and minted zero. Both an excess retry of the same hash and an excess request with a fresh hash made zero reads. A further retry at 59 seconds stayed pending with zero reads. The second caller then completed with both provider reads and its own mint at block 0. When virtual time reached 60 seconds, the first caller's original hash completed with both reads and one mint at block 1. Later calls from both principals returned block 1 without another read or mint. The stock ledger ended with two 8,000,000-unit mints, one to each registered wallet, and 16,000,000 total supply.

The corrected run uses HEAD `1ecc5d96375160e651de05157142488477aaba82` with tracked production diff SHA256 `dc4294a7d7acf4371af3e6662e88f325dc742dac817b1d5bd9bb618b93320216`. The 44-file manifest, tracked diff, and exact dirty and untracked inputs are inside the [frozen source archive](../tools/pocketic/evidence/xrp19-2026-12-13-corrected-inputs.tar.gz) with SHA256 `c470ec72af8938c174eb7128d2f0bb285bae7d113a1a23109f4ede918e3f6919`. Before compiling, the runner confirmed the input hashes were stable across the copy. The [run log](../tools/pocketic/evidence/xrp19-2026-12-13-corrected.log) records the manifest hash, source file hashes, runtime artifact hashes, trace and test result. The [first attempt](../tools/pocketic/evidence/xrp19-2026-12-13.log) stopped during host compilation on a fixture assertion, before it started PocketIC.

The focused evidence covers two sequential callers in one feature-enabled installation with mocked responses. It leaves concurrent caller churn, limiter behavior across upgrades, and live provider traffic unverified. Reserve query verification is tracked separately.

Run `caller-limit` to check the current checkout. For an exact source replay from the retained archive, run the commands below from the repository root after populating the dependency and artifact caches.

```sh
checkout="$PWD"
(
  snapshot=$(mktemp -d)
  trap 'rm -rf "$snapshot"' EXIT
  tar -xzf "$checkout/tools/pocketic/evidence/xrp19-2026-12-13-corrected-inputs.tar.gz" -C "$snapshot"
  cd "$snapshot"
  CARGO_TARGET_DIR="$snapshot/minter-target" cargo build --offline --locked -j 2 \
    --release --target wasm32-unknown-unknown -p ckxrp-minter --features independent-verification
  POCKET_IC_BIN="$checkout/target/pocketic-artifacts/pocket-ic" \
    CKXRP_LEDGER_WASM="$checkout/target/pocketic-artifacts/ic-icrc1-ledger.wasm.gz" \
    CKXRP_MINTER_WASM="$snapshot/minter-target/wasm32-unknown-unknown/release/ckxrp_minter.wasm" \
    CARGO_TARGET_DIR="$snapshot/harness-target" cargo test --offline --locked -j 2 \
      --manifest-path tools/pocketic/Cargo.toml --features independent-acceptance --test e2e xrp19 \
      -- --nocapture --test-threads=1
)
```

## XRP-23 public reserve snapshot

Run the two reserve snapshot tests from the repository root after populating the pinned PocketIC and stock ledger artifact caches.

```sh
./tools/pocketic/run_reserve_snapshot.sh
```

The runner freezes one source snapshot before compiling either profile. It builds and tests the default minter and the opt-in paired-source minter sequentially with two offline Cargo jobs. Every reserve and deposit HTTP response is mocked. Each test calls the public `get_reserve_snapshot` query as an anonymous caller.

The [frozen source archive](../tools/pocketic/evidence/xrp23-2026-12-13-inputs.tar.gz) contains 47 verified input hashes, the exact tracked and untracked sources, and the production diff. The snapshot used HEAD `1ecc5d96375160e651de05157142488477aaba82`, tracked diff SHA256 `80108df307654e11fd14e100916b142234eefa5feece183459889826de1fd0ef`, and archive SHA256 `f4e36a919ba4c055ac67af58d669d41fe2ea5ec07328e71a62cbad41be1c330f`. The [run log](../tools/pocketic/evidence/xrp23-2026-12-13.log) records the separate Wasm and runtime artifact hashes. Set `CKXRP_FROZEN_SOURCE_OUT` to an unused absolute path to retain a new source archive.

Both focused tests passed on **13 December 2026 Pacific time**. The default Wasm SHA256 was `e8a463b0f8193888267a3cd2d622b6b38314ae8c653e344c0beaeb57cfa64e3b`. The paired-source Wasm SHA256 was `18c293217c3670136c053a8bbcd035a14da716e578197b2e2b793310664bf15f`.

| Check | Public query observation |
| --- | --- |
| Fresh install and first observation | Both profiles start at `NoObservation` with empty timestamps and completed history. The default profile reports `SingleSource` and observes 1,000,000 custody drops with zero supply. The opt-in profile reports `PairedSources` and observes 8,999,000 custody drops, 1,000,000 operator capital, 7,999,000 actual ledger supply and 8,000,000 event-derived supply after the stock ledger burns a 1,000-unit approval fee. Both initial observations are at ledger 9,000,000 with verdict `Ok`. Both report zero pending mints, quarantine, owed withdrawals and tolerance. |
| Stale and renewed evidence | Two 300-second timer turns at ledger 9,000,000 retain its first-observed timestamp. The second turn yields `Stale` with the inputs still available. Ledger 9,000,001 restores `Observed` with a new first-observed timestamp. |
| Dispute and outage | A one-drop disagreement and a secondary HTTP 503 yield `Disputed` and `Unavailable`. The attempt timestamps advance while the last completed ledger, inputs, verdict and observation timestamps remain unchanged. Neither case increments the breach streak. |
| Halt, guard reset and upgrade | Two confirmed 120-drop shortfalls halt the minter. A later healthy verdict and a governance guard reset preserve the halt and completed evidence. A real same-Wasm upgrade clears the public observation history and keeps the halt, stock ledger balances, and stable ledger checkpoint. A regressed index is still rejected as stale. A newer agreed observation restores the readback, and governance resume clears the halt flag while preserving that evidence. |

The test exercises the query and two scheduled confirmations on a disposable replica. Live provider behavior, frontend rendering, cross-version migration and nonzero pending-mint, quarantine or withdrawal liabilities remain unverified by XRP-23.

## XRP-26 nonzero liabilities in the public reserve snapshot

Run the focused paired-source acceptance case from the repository root with the pinned PocketIC and stock ledger artifact caches populated.

```sh
./tools/pocketic/run_reserve_snapshot.sh xrp26
```

The runner freezes the source once before an offline build with two Cargo jobs and reuses the cached runtime artifacts. A disposable installed minter accepts an 8,000,000-drop mock deposit into the local test account. A second payment delivers 8,000,000 drops with destination tag zero, enters quarantine after both simulated deposit providers agree, and leaves the stock ledger transaction log unchanged. The local test account approves a 5,000,000-unit withdrawal and pays the 1,000-unit approval fee on the stock ledger.

The test holds replica time fixed and drives the withdrawal once. It checks the `Requested` to `Burned` transition and verifies the real ICRC burn of 5,000,000 units at block 2. The harness accepts only the expected provider reads, checks the secondary reserve request pins the primary ledger index, and ends while the withdrawal is still `Burned`, before XRPL signing and submission.

The paired case passed on **13 December 2026 Pacific time**. The anonymous `get_reserve_snapshot` query reported `Observed` with `PairedSources` at all four observations. The burn moved 5,000,000 units from circulating ckXRP supply to the owed bucket. Quarantine stayed at 8,000,000 drops.

| Validated ledger | Mock custody drops | Stock ledger supply | Owed drops | Recorded verdict |
| --- | ---: | ---: | ---: | --- |
| 9,000,000, before burn | 17,000,000 | 7,999,000 | 0 | `UnexplainedSurplus` of 1,000 drops |
| 9,000,001, after burn | 17,000,000 | 2,999,000 | 5,000,000 | `UnexplainedSurplus` of 1,000 drops |
| 9,000,002, at floor | 16,999,000 | 2,999,000 | 5,000,000 | `Ok` |
| 9,000,003, below floor | 16,998,999 | 2,999,000 | 5,000,000 | `UnderBacked` by 1 drop |

The post-burn floor was **16,999,000 drops** from 1,000,000 operator capital + 2,999,000 actual ledger supply + 8,000,000 quarantine + 5,000,000 owed. Event-derived supply was 3,000,000 after the burn. The 1,000-unit approval fee accounts for the difference from ledger supply and the observed surplus at 17,000,000 custody drops. Tolerance was zero throughout.

The [run log](../tools/pocketic/evidence/xrp26-2026-12-13.log) records the four public query payloads, both mock origins and the artifact hashes. The [frozen source archive](../tools/pocketic/evidence/xrp26-2026-12-13-inputs.tar.gz) contains 47 verified input hashes. It used source HEAD `1ecc5d96375160e651de05157142488477aaba82`, tracked build input diff SHA256 `80108df307654e11fd14e100916b142234eefa5feece183459889826de1fd0ef` and archive SHA256 `872ea14d24a28e426096fb5ec8f6112ceb71c70a528c80acf985964e2bde3494`. The paired Wasm matched the XRP-23 artifact, SHA256 `18c293217c3670136c053a8bbcd035a14da716e578197b2e2b793310664bf15f`.

`pending_mints` is asserted to be `0` at every completed observation. An in-flight mint and a nonzero pending-mint input remain unverified. The case covers the public Candid query used by the reserve UI. Frontend rendering and live providers remain outside this test.

## XRP-30 stock ledger mint retry timestamps

Run the isolated regression from the repository root with the pinned PocketIC and stock ledger artifact caches populated.

```sh
./tools/pocketic/run_reserve_snapshot.sh xrp30
```

The runner freezes the inputs and builds the Rust harness offline with two Cargo jobs. PocketIC installs only the stock ledger on a disposable application subnet. A dummy local mint authority calls `icrc1_transfer` to a dummy recipient with an 8,000,000-unit amount, a fixed 32-byte memo and a `created_at_time`. After the initial mint, the fixture advances replica time by one second. It replays the original request bytes, then repeats the call with a fresh `created_at_time` and the same sender, recipient, amount, fee and memo. It reads the balance, total supply and mint records after each call.

The focused test passed on **13 December 2026 Pacific time**. The stock ledger started with zero balance and supply. The dummy minting account kept a zero balance throughout.

| Call | `created_at_time` (ns) | Ledger reply | Recipient balance and total supply | Mint blocks |
| --- | ---: | --- | ---: | --- |
| Initial mint | 1,800,000,000,000,000,000 | `Ok(0)` | 8,000,000 each | 0 |
| Original request replay | 1,800,000,000,000,000,000 | `Duplicate { duplicate_of: 0 }` | 8,000,000 each | 0 |
| Timestamp-only change | 1,800,000,001,000,000,002 | `Ok(1)` | 16,000,000 each | 0 and 1 |

Both stored mint records carry the same memo, recipient and amount. The exact replay leaves the first record unchanged. The second mint records the fresh timestamp.

The [run log](../tools/pocketic/evidence/xrp30-2026-12-13.log) records the ledger replies and runtime hashes. The stock ledger is pinned to IC commit `93274f1726d9575389004069c4a46a32084051f5` and Wasm gzip SHA256 `f4582af3f64829ea137fa2e9d8a2af81d6e366ca8ae8ee825c608ac0de8fc6ef`. The [frozen source archive](../tools/pocketic/evidence/xrp30-2026-12-13-inputs.tar.gz) has 48 verified input hashes, source HEAD `1ecc5d96375160e651de05157142488477aaba82` and archive SHA256 `170c500a667b97b0e2264d076a27634308c34cec4f0350a06cc9af5d12cccd3c`.

This exercises the stock ledger behavior underlying the retry finding in [Audit preparation](AUDIT_PREP.md). The test uses the first ledger reply as an oracle for the original block. The ckXRP minter is absent from the replica, so this run leaves the lost-reply handling and the corrected deposit driver unverified.

## XRP-32 installed minter recovery after a lost mint reply

Run the focused default-profile test from the repository root with the pinned PocketIC and stock ledger artifact caches populated.

```sh
./tools/pocketic/run_reserve_snapshot.sh xrp32
```

The runner freezes the inputs and builds the ordinary default-profile minter Wasm offline. It then adds an example declaration to the disposable build copy of `crates/minter/Cargo.toml` and builds the [test relay](../tools/pocketic/fixtures/lost_mint_reply.rs) as a separate canister with the same locked dependencies. The minter sources and ordinary build remain untouched.

The relay is the minter's configured ledger endpoint and the stock ledger's mint authority in this fixture. It forwards the complete `TransferArg` from the installed minter unchanged. After real stock-ledger acceptance it records the reply and returns a synthetic IC call rejection on the first mint. It forwards the second ledger response unchanged. The test queries the stock ledger directly for blocks, balance and supply. This creates a deterministic uncertain outcome for the minter through its normal inter-canister ledger client.

The test waits past the five-minute claim lease, returns `txnNotFound` on the same hash, then waits past the renewed lease and returns matching validated evidence. The reserve timer runs during both time advances. Its mocked HTTP 503 responses keep reserve policy from changing the deposit state while the incident is in progress.

The focused test passed on **13 December 2026 Pacific time**. The original mint used `created_at_time = 1800000000000000011` ns. The relay captured exactly the same `TransferArg` from the minter on retry, over 600 seconds later in replica time. The stock ledger returned `Duplicate { duplicate_of: 0 }`, and the minter settled the hash as `Minted { block: 0, drops: 8000000 }`.

| Point in the scenario | Stock ledger mint blocks | Recipient balance and total supply | Minter events and derived supply |
| --- | --- | ---: | --- |
| Stock ledger accepted first mint, relay rejected reply | Block `0` | 8,000,000 each | 0 events, 0 derived |
| Reclaimed hash returned `Pending` | Block `0` | 8,000,000 each | 0 events, 0 derived |
| Reclaimed hash validated and recovered | Block `0` | 8,000,000 each | 1 event, 8,000,000 derived |
| Repeated notify used the cached result | Block `0` | 8,000,000 each | 1 event, 8,000,000 derived |

The pending attempt did not reach the relay. The final repeat made neither a new provider read nor a new ledger attempt. The public minter event count and event-derived supply establish one mint event. The test covers the default deposit profile with mocked provider reads and a synthetic IC call rejection. The paired profile and real callback loss remain outside this run.

The [run log](../tools/pocketic/evidence/xrp32-2026-12-13.log) records both pre- and post-relay-build minter hashes, which match at `99fcebe35140517f5e6ca2d24e74feab27b71a1bf34468ce79ee263ad4dd7d5c`. The separate relay Wasm SHA256 is `c19eb005c67483c089bb789e3268caa4c2dd014283fc4469f53201bd9e0f0ab5`. The [frozen source archive](../tools/pocketic/evidence/xrp32-2026-12-13-inputs.tar.gz) holds 50 verified input hashes and source HEAD `1ecc5d96375160e651de05157142488477aaba82`. Its archive SHA256 is `4e11babdde2cece6f37f9f452a976861da9efede1732d230c0cade56976842c2`.

## XRP-39 paired mint intent across upgrade and conflicting evidence

Run the paired case from the repository root with the pinned PocketIC and stock ledger artifacts already cached.

```sh
./tools/pocketic/run_reserve_snapshot.sh xrp39
```

The runner freezes the handed-off source before an offline build with two Cargo jobs. It builds the minter with `independent-verification` and reuses the XRP-32 stock ledger and separate mint-reply relay. Cargo registers the relay in the disposable source copy after compiling the ordinary paired minter Wasm.

Both `.invalid` deposit origins first agree that the payment delivered 8,000,000 drops. The stock ledger commits the mint and the relay rejects the reply. The test upgrades the minter in place to the same Wasm while keeping the stock ledger and relay installed. It verifies that the deposit route, original ledger block, balance and supply are still present.

On the first reclaimed claim, one provider reports 8,000,000 delivered drops and the other reports 7,999,999. On the next reclaimed claim, both providers agree on 7,999,999 drops for the same hash, ledger index and payment facts. Each conflict must return `Pending` and preserve the one original ledger request, block, balance and supply, with zero minter events. The agreed changed amount exercises the XRP-37 check against the bound mint intent after upgrade, since it passes the two-provider agreement check.

When both providers return the original amount, the minter must replay the exact `TransferArg`, including `created_at_time`. The stock ledger must return `Duplicate { duplicate_of: 0 }` and the minter must settle the hash with one 8,000,000-unit credit and one mint event. A final notify must return the cached result without more reads or mint attempts.

The [development run](../tools/pocketic/evidence/xrp39-development-xrp32-baseline.log) passed against the preserved XRP-32 minter source with the paired feature enabled. The ledger credited 8,000,000 units at block `0` and stayed at that balance and supply through the dispute and matching retry. The minter reused `created_at_time = 1800000000000000012` ns and recorded exactly one mint event. This run used the older frozen minter baseline.

The integrated XRP-37 run passed on **13 December 2026 Pacific time**. The post-upgrade retry preserved `created_at_time = 1800000000000000012` ns. The table uses cumulative ledger request counts captured by the relay, with balances and block history read directly from the stock ledger.

| Checkpoint | Minter result | Ledger requests | Ledger mint blocks | Recipient balance and supply | Minter mint events |
| --- | --- | ---: | --- | ---: | ---: |
| Original credit with lost reply | Call error | 1 | `0` | 8,000,000 each | 0 |
| Same-Wasm minter upgrade | Deposit route preserved | 1 | `0` | 8,000,000 each | 0 |
| Providers disagree on delivered amount | `Pending` | 1 | `0` | 8,000,000 each | 0 |
| Both providers agree on the changed 7,999,999 drops | `Pending` | 1 | `0` | 8,000,000 each | 0 |
| Both providers agree on the original 8,000,000 drops | `Minted` at block `0` after the stock ledger returns `Duplicate` | 2 | `0` | 8,000,000 each | 1 |
| Final notify | Cached `Minted` at block `0` | 2 | `0` | 8,000,000 each | 1 |

The [integrated run log](../tools/pocketic/evidence/xrp39-2026-12-13-integrated.log) records all provider reads, the in-place upgrade, and minter Wasm SHA256 `33a786a51ef9dbdfa63b2a2e6408b7f124e34ef35723d63d8f14a70a49986675`. The [integrated frozen inputs](../tools/pocketic/evidence/xrp39-2026-12-13-integrated-inputs.tar.gz) have 50 verified hashes and archive SHA256 `47ffe2c3576ff3aa9cb4eb45173b1eea9620e20c0bffbef93b41b25feacd3d8d`. They contain source HEAD `1ecc5d96375160e651de05157142488477aaba82` with tracked build input diff SHA256 `d105f991631d7ac07391f60b9cf2e7f780935ec8fa7d2acd0f066794977b7b94`.

This run covers a synthetic IC mint-reply rejection, mocked XRPL providers, and a same-Wasm upgrade of a deposit whose intent was already recorded by the fixed build. Actual callback loss and migration of legacy pending deposits across versions remain outside its scope.

## XRP-41 forward upgrade with a legacy pending mint

Run the isolated paired-profile compatibility test with the pinned PocketIC and stock ledger artifacts already cached.

```sh
./tools/pocketic/run_reserve_snapshot.sh xrp41
```

The runner verifies and extracts the frozen XRP-32 and XRP-39 source archives and stages only the XRP-41 harness changes on top of the latter. It builds both minters offline with `independent-verification` and compares the Wasm hashes against the earlier runs. The replica installs the pre-binding minter and upgrades that canister forward once to the revised Wasm. The stock ledger and mint-reply relay remain installed throughout.

The old minter opens a real deposit claim, then the stock ledger commits an 8,000,000-unit mint and the relay rejects the reply. The old public endpoint reports `Pending` with zero minter events. The test verifies the deposit route and balance after the upgrade, then advances one claim lease. A notify of the legacy hash must return `legacy pending deposit has unresolved mint history; governance review required` before either provider or ledger is called. The reserve timer receives a mocked outage during the time advance.

A different local principal and destination tag then receive an unrelated deposit through two matching mock providers. The test expects block `1` and one minter mint event from that unrelated deposit. The legacy hash must remain held, with its original block and balance and without quarantine or a recorded settlement.

The focused test passed on **13 December 2026 Pacific time**. After lease expiry the revised minter returned the explicit governance-review error, without a new provider read or mint request for the legacy hash. The stock ledger still held only block `0`, the original account still held 8,000,000 units, the deposit route was identical, and the minter reported zero mint events and zero quarantined drops. The original mint timestamp was `1800000000000000012` ns.

The unrelated deposit then settled at block `1`. Both dummy accounts held 8,000,000 units and stock supply was 16,000,000. The minter recorded exactly one mint event and 8,000,000 in event-derived supply, both from the unrelated deposit. The original balance and block were intact, and the legacy hash still returned the same hold. The 8,000,000 difference between stock and event-derived supply was the unresolved legacy mint.

The [run log](../tools/pocketic/evidence/xrp41-2026-12-13.log) shows the verified pre-binding Wasm SHA256 `92a76b1eb85ce141d0a98acaa1d95305e831f772c2e0103192442a3e0d4dd956`, revised Wasm SHA256 `33a786a51ef9dbdfa63b2a2e6408b7f124e34ef35723d63d8f14a70a49986675` and relay Wasm SHA256 `11c50ca2b4631204af3df95f00c9fc367204214f277892f104248ea1f282a48f`. The [frozen XRP-41 harness](../tools/pocketic/evidence/xrp41-2026-12-13-harness.tar.gz) records both original archive hashes and five verified overlay inputs. Its SHA256 is `a81d1ccfe4fbb754692fbaa779a6f0ce621869dd8db755f77b36a311c1f44746`. Set `CKXRP_FROZEN_SOURCE_OUT` to an unused absolute path to retain a new overlay archive.

The evidence covers one forward upgrade of a committed legacy mint with a synthetic lost reply in the paired profile. It establishes the hold and the unrelated settlement. The governance reconciliation and resolution of the held mint remain unverified.
