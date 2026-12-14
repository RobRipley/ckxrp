//! Compiled as a standalone host test from the disposable staging workspace.

use candid::{decode_one, encode_args, encode_one, CandidType, Deserialize, Nat, Principal};
use icrc_ledger_types::{
    icrc::generic_metadata_value::MetadataValue,
    icrc1::account::Account,
    icrc3::transactions::{GetTransactionsRequest, GetTransactionsResponse},
};
use pocket_ic::{PocketIc, PocketIcBuilder, Time};
use std::{
    collections::BTreeSet,
    env, fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const METHODS: [&str; 2] = ["live_deposit", "live_reserve"];
const TEST_KEY: &str = "test_key_1";
const OUTCALL_WINDOW: Duration = Duration::from_secs(12);
const WITHDRAWAL_INTERVAL: Duration = Duration::from_secs(15);
const GENESIS: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
const TX_HASH: &str = "306A6A8623516A9099F82FA83BBC7C82E85EEE121E98D61D751DE06086002F02";

#[derive(CandidType)]
struct MinterInit {
    governance_principal: Principal,
    ledger_id: Principal,
    schnorr_key_name: Option<String>,
}

#[derive(CandidType)]
enum LedgerArg {
    Init(LedgerInit),
}

#[derive(CandidType)]
struct LedgerInit {
    minting_account: Account,
    transfer_fee: Nat,
    decimals: Option<u8>,
    token_symbol: String,
    token_name: String,
    metadata: Vec<(String, MetadataValue)>,
    initial_balances: Vec<(Account, Nat)>,
    feature_flags: Option<FeatureFlags>,
    archive_options: ArchiveOptions,
}

#[derive(CandidType)]
struct FeatureFlags {
    icrc2: bool,
    icrc152: bool,
}

#[derive(CandidType)]
struct ArchiveOptions {
    num_blocks_to_archive: u64,
    trigger_threshold: u64,
    controller_id: Principal,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
struct MinterInfo {
    custody_address: Option<String>,
    halted: bool,
    halt_reason: Option<String>,
    operator_hold: bool,
    ledger_id: Principal,
    fee_drops: u64,
    min_deposit_drops: Nat,
    decimals: u8,
    registered_tags: u64,
    derived_supply: Nat,
    quarantined_drops: Nat,
    consecutive_breaches: u32,
    event_count: u64,
}

fn utc_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn artifact(variable: &str) -> Vec<u8> {
    fs::read(env::var_os(variable).unwrap_or_else(|| panic!("missing {variable}"))).unwrap()
}

fn query<T: CandidType + for<'de> Deserialize<'de>>(
    pic: &PocketIc,
    canister: Principal,
    method: &str,
    args: Vec<u8>,
) -> T {
    let bytes = pic
        .query_call(canister, Principal::anonymous(), method, args)
        .unwrap();
    decode_one(&bytes).unwrap_or_else(|error| panic!("{method}: {error}"))
}

fn assert_empty_ledger(
    pic: &PocketIc,
    ledger: Principal,
    minter: Principal,
    governance: Principal,
) {
    let zero = Nat::from(0u8);
    assert_eq!(
        query::<Nat>(pic, ledger, "icrc1_total_supply", encode_args(()).unwrap()),
        zero
    );
    let block_log: GetTransactionsResponse = query(
        pic,
        ledger,
        "get_transactions",
        encode_one(GetTransactionsRequest {
            start: zero.clone(),
            length: Nat::from(1u8),
        })
        .unwrap(),
    );
    assert_eq!(block_log.log_length, zero);
    assert!(block_log.transactions.is_empty());
    for owner in [minter, governance] {
        assert_eq!(
            query::<Nat>(
                pic,
                ledger,
                "icrc1_balance_of",
                encode_one(Account::from(owner)).unwrap()
            ),
            zero
        );
    }
}

#[test]
#[ignore = "Requires the explicit disposable --live-testnet runner"]
fn xrp15_direct_testnet_outcalls() {
    assert_eq!(env::var("CKXRP_XRP15_LIVE_TESTNET").as_deref(), Ok("1"));
    let server = PathBuf::from(env::var_os("CKXRP_XRP15_SERVER").expect("verified local PocketIC"));
    // A fresh one-subnet instance keeps the run disposable and has no chain-key
    // subnet. The only local callers are synthetic controller/test principals.
    let pic = PocketIcBuilder::new()
        .with_server_binary(server)
        .with_application_subnet()
        .with_max_request_time_ms(Some(4_000))
        .build();
    let governance = Principal::self_authenticating(b"XRP-15 disposable governance");
    let outsider = Principal::self_authenticating(b"XRP-15 outsider");
    let minter = pic.create_canister();
    let ledger = pic.create_canister();
    pic.add_cycles(minter, 10_000_000_000_000);
    pic.add_cycles(ledger, 10_000_000_000_000);

    pic.install_canister(
        ledger,
        artifact("CKXRP_XRP15_LEDGER"),
        encode_one(LedgerArg::Init(LedgerInit {
            minting_account: Account::from(minter),
            transfer_fee: Nat::from(1_000u64),
            decimals: Some(6),
            token_symbol: "ckXRP".into(),
            token_name: "Chain-Key XRP".into(),
            metadata: vec![],
            initial_balances: vec![],
            feature_flags: Some(FeatureFlags {
                icrc2: true,
                icrc152: false,
            }),
            archive_options: ArchiveOptions {
                num_blocks_to_archive: 1_000,
                trigger_threshold: 2_000,
                controller_id: governance,
            },
        }))
        .unwrap(),
        None,
    );
    assert_empty_ledger(&pic, ledger, minter, governance);

    let wasm = artifact("CKXRP_XRP15_MINTER");
    let install_epoch = Time::from(SystemTime::now());
    let deadline = Instant::now() + OUTCALL_WINDOW;
    pic.set_time(install_epoch);
    pic.install_canister(
        minter,
        wasm,
        encode_one(MinterInit {
            governance_principal: governance,
            ledger_id: ledger,
            schnorr_key_name: Some(TEST_KEY.into()),
        })
        .unwrap(),
        None,
    );
    let no_args = encode_args(()).unwrap();
    let before: MinterInfo = query(&pic, minter, "get_minter_info", no_args.clone());
    assert_eq!(before.ledger_id, ledger);
    assert!(before.custody_address.is_none());
    assert_eq!(before.event_count, 0);
    assert_eq!(before.derived_supply, Nat::from(0u8));

    // Exercise the authorization checks while automatic networking is off.
    for method in METHODS {
        let response = pic
            .update_call(minter, outsider, method, no_args.clone())
            .unwrap();
        assert!(decode_one::<Result<String, String>>(&response)
            .unwrap()
            .is_err());
    }
    assert!(pic.get_canister_http().is_empty());
    assert!(!pic.auto_progress_enabled());
    assert!(deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(5));

    println!("XRP-15 minter={minter} ledger={ledger} key_name={TEST_KEY} outsider_rejected=both");
    println!("XRP-15 live_window_started_utc_unix={}", utc_seconds());
    // auto_progress performs the requests in PocketIC's HTTPS adapter.
    // No HTTP gateway, agent relay or mocked-response API is used.
    pic.auto_progress();
    let mut calls = METHODS.map(|method| {
        let submission = pic.submit_call(minter, governance, method, no_args.clone());
        (method, submission, None)
    });
    let mut observed = BTreeSet::new();
    while Instant::now() < deadline {
        for request in pic.get_canister_http() {
            if observed.insert((request.subnet_id, request.request_id)) {
                let url = &request.url;
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                println!(
                    "XRP-15 pending replica outcall utc_unix={} url={url} request={body}",
                    utc_seconds()
                );
            }
        }
        for (method, submission, result) in &mut calls {
            if let (Ok(id), None) = (submission, result.as_ref()) {
                if let Some(reply) = pic.ingress_status(id.clone()) {
                    println!(
                        "XRP-15 ingress_completed_utc_unix={} method={method}",
                        utc_seconds()
                    );
                    *result = Some(reply);
                }
            }
        }
        if calls
            .iter()
            .all(|(_, submitted, result)| submitted.is_err() || result.is_some())
        {
            break;
        }
        thread::sleep(Duration::from_millis(75));
    }
    pic.stop_progress();
    assert!(!pic.auto_progress_enabled());
    let before_withdrawal_timer = pic.get_time() < install_epoch + WITHDRAWAL_INTERVAL;

    let mut failures = Vec::new();
    for (method, submission, result) in calls {
        let verdict = match (submission, result) {
            (Err(error), _) => Err(format!("ingress submission failed: {error}")),
            (Ok(_), Some(Err(error))) => Err(format!("ingress rejected: {error}")),
            (Ok(_), Some(Ok(reply))) => decode_one::<Result<String, String>>(&reply)
                .unwrap_or_else(|error| Err(format!("Candid decode failed: {error}"))),
            (Ok(_), None) => Err("ingress still pending at the bounded cutoff".into()),
        };
        println!("XRP-15 {method} {verdict:?}");
        match verdict {
            Ok(details) if method == "live_deposit" => {
                let expected_hash = format!("tx_hash={TX_HASH}");
                assert!(
                    details.contains(&expected_hash)
                        && details.contains("ledger_index=466193")
                        && details.contains("delivered_drops=9897")
                        && details.contains("engine_result=tesSUCCESS")
                );
            }
            Ok(details) => {
                let expected_account = format!("account={GENESIS}");
                assert!(details.contains(&expected_account) && details.contains("validated=true"));
                for key in ["ledger_index=", "balance_drops="] {
                    assert!(
                        details.split_whitespace().any(|field| {
                            field
                                .strip_prefix(key)
                                .and_then(|value| value.parse::<u64>().ok())
                                .is_some()
                        }),
                        "missing numeric {key} in {details}"
                    );
                }
            }
            Err(error) => failures.push((method, error)),
        }
    }

    let after: MinterInfo = query(&pic, minter, "get_minter_info", no_args);
    assert_eq!(after, before);
    assert_empty_ledger(&pic, ledger, minter, governance);
    println!(
        "XRP-15 local state unchanged: minter events={} tags={} supply=0 ledger_log_length=0 minting_and_governance_balances=0 before_withdrawal_timer={before_withdrawal_timer}",
        after.event_count, after.registered_tags
    );
    println!(
        "XRP-15 live_window_ended_utc_unix={} observed_pending_requests={}",
        utc_seconds(),
        observed.len()
    );
    assert!(
        before_withdrawal_timer,
        "live replica reached its normal timer interval"
    );
    assert!(failures.is_empty(), "live paths incomplete: {failures:?}");
}
