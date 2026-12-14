use candid::{decode_one, encode_one, CandidType, Deserialize, Nat, Principal};
use icrc_ledger_types::icrc::generic_metadata_value::MetadataValue;
use icrc_ledger_types::icrc1::account::Account;
use pocket_ic::common::rest::{
    CanisterHttpMethod, CanisterHttpReply, CanisterHttpResponse, MockCanisterHttpResponse,
};
use pocket_ic::{PocketIc, PocketIcBuilder, Time};
use serde_json::Value;
use std::{collections::VecDeque, env, fs, path::PathBuf, time::Duration};

pub const APPROVAL_FEE: u64 = 1_000;
pub const NETWORK_FEE: u64 = 20;
pub const OPERATOR_CAPITAL: u64 = 1_000_000;
pub const LEDGER_INDEX: u32 = 9_000_000;
pub const SEQUENCE: u32 = 42;
pub const PRIMARY_URL: &str = "https://s.altnet.rippletest.net:51234/";
const ROUND_LIMIT: usize = 100;

#[derive(CandidType)]
struct MinterInit {
    governance_principal: Principal,
    ledger_id: Principal,
    schnorr_key_name: Option<String>,
    fee_drops: Option<u64>,
    min_deposit_drops: Option<Nat>,
}

// Optional ledger fields with default values are omitted from the local init payload.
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
pub struct DepositInfo {
    pub custody_address: String,
    pub destination_tag: u32,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub struct MinterInfo {
    pub custody_address: Option<String>,
    pub halted: bool,
    pub halt_reason: Option<String>,
    pub operator_hold: bool,
    pub ledger_id: Principal,
    pub fee_drops: u64,
    pub min_deposit_drops: Nat,
    pub decimals: u8,
    pub registered_tags: u64,
    pub derived_supply: Nat,
    pub quarantined_drops: Nat,
    pub consecutive_breaches: u32,
    pub event_count: u64,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub enum NotifyResult {
    Rejected { reason: String },
    Minted { block: u64, drops: Nat },
    Quarantined { reason: String },
    Pending,
}

pub(crate) fn read_artifact(var: &str) -> Vec<u8> {
    let path =
        env::var_os(var).unwrap_or_else(|| panic!("set {var} via tools/run-pocketic-e2e.sh"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {path:?}: {err}"))
}

pub fn pocket_ic_builder() -> PocketIcBuilder {
    let server = env::var_os("POCKET_IC_BIN").expect("set POCKET_IC_BIN to the local 9.0.3 binary");
    PocketIcBuilder::new().with_server_binary(PathBuf::from(server))
}

pub fn install_stock_ledger(
    pic: &PocketIc,
    ledger: Principal,
    minting_account: Account,
    archive_controller: Principal,
) {
    pic.add_cycles(ledger, 10_000_000_000_000);
    pic.install_canister(
        ledger,
        read_artifact("CKXRP_LEDGER_WASM"),
        encode_one(LedgerArg::Init(LedgerInit {
            minting_account,
            transfer_fee: Nat::from(APPROVAL_FEE),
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
                controller_id: archive_controller,
            },
        }))
        .unwrap(),
        None,
    );
}

pub struct Fixture {
    pub pic: PocketIc,
    pub minter: Principal,
    pub ledger: Principal,
    pub governance: Principal,
    pub user: Principal,
    minter_wasm: Vec<u8>,
}

impl Fixture {
    pub fn install() -> Self {
        Self::install_with_optional_relay(None)
    }

    #[cfg(feature = "mint-reply-acceptance")]
    pub fn install_with_mint_reply_relay() -> Self {
        Self::install_with_optional_relay(Some(read_artifact("CKXRP_MINT_REPLY_RELAY_WASM")))
    }

    fn install_with_optional_relay(relay_wasm: Option<Vec<u8>>) -> Self {
        let minter_wasm = read_artifact("CKXRP_MINTER_WASM");
        let pic = pocket_ic_builder()
            .with_fiduciary_subnet()
            .with_application_subnet()
            .build();
        // Keep replica time fixed so the periodic timers cannot overtake the
        // manually driven steps. Fiduciary provides PocketIC's local Schnorr key.
        pic.set_time(Time::from_nanos_since_unix_epoch(1_800_000_000_000_000_000));
        let minter = pic.create_canister();
        let ledger = pic.create_canister();
        pic.add_cycles(minter, 10_000_000_000_000);

        let governance = Principal::self_authenticating(b"local PocketIC governance");
        let user = Principal::self_authenticating(b"local PocketIC wallet");
        let relay = relay_wasm.map(|wasm| {
            let relay = pic.create_canister();
            pic.add_cycles(relay, 10_000_000_000_000);
            pic.install_canister(
                relay,
                wasm,
                candid::encode_args((ledger, minter)).unwrap(),
                None,
            );
            relay
        });
        install_stock_ledger(
            &pic,
            ledger,
            Account::from(relay.unwrap_or(minter)),
            governance,
        );
        pic.install_canister(
            minter,
            minter_wasm.clone(),
            encode_one(MinterInit {
                governance_principal: governance,
                ledger_id: relay.unwrap_or(ledger),
                schnorr_key_name: Some("test_key_1".into()),
                fee_drops: Some(NETWORK_FEE),
                min_deposit_drops: None,
            })
            .unwrap(),
            None,
        );

        Self {
            pic,
            minter,
            ledger,
            governance,
            user,
            minter_wasm,
        }
    }

    pub fn upgrade_minter(&self) {
        self.upgrade_minter_with_wasm(self.minter_wasm.clone());
    }

    pub fn upgrade_minter_with_wasm(&self, wasm: Vec<u8>) {
        self.pic
            .upgrade_canister(self.minter, wasm, no_args(), None)
            .expect("upgrade the existing minter in place");
        println!(
            "upgraded minter {} in place, ledger {}",
            self.minter, self.ledger
        );
    }

    pub fn query<T>(&self, canister: Principal, caller: Principal, method: &str, args: Vec<u8>) -> T
    where
        T: CandidType + for<'de> Deserialize<'de>,
    {
        let reply = self
            .pic
            .query_call(canister, caller, method, args)
            .unwrap_or_else(|err| panic!("{method}: {err:?}"));
        decode_one(&reply).unwrap_or_else(|err| panic!("{method}: {err}"))
    }

    // Route every outcall through an ordered script. Calls with no expected
    // outcalls use an empty script and fail as soon as any request appears.
    pub fn update<T>(
        &self,
        canister: Principal,
        caller: Principal,
        method: &str,
        args: Vec<u8>,
        expectations: &[ExpectedRpc<'_>],
    ) -> T
    where
        T: CandidType + for<'de> Deserialize<'de>,
    {
        self.update_with_outcalls(
            canister,
            caller,
            method,
            args,
            Outcalls::ordered(expectations),
        )
    }

    #[cfg(feature = "independent-acceptance")]
    pub fn update_with_independent_sources<T>(
        &self,
        canister: Principal,
        caller: Principal,
        method: &str,
        args: Vec<u8>,
        expectations: &[ExpectedRpc<'_>],
    ) -> T
    where
        T: CandidType + for<'de> Deserialize<'de>,
    {
        let mut outcalls = Outcalls::ordered(expectations);
        // The two deposit reads have no dependency on one another and may run in
        // either order. Each specific URL and method must still appear once.
        outcalls.allow_reordering = true;
        self.update_with_outcalls(canister, caller, method, args, outcalls)
    }

    fn update_with_outcalls<T>(
        &self,
        canister: Principal,
        caller: Principal,
        method: &str,
        args: Vec<u8>,
        mut outcalls: Outcalls<'_, '_>,
    ) -> T
    where
        T: CandidType + for<'de> Deserialize<'de>,
    {
        let id = self
            .pic
            .submit_call(canister, caller, method, args)
            .unwrap_or_else(|err| panic!("submit {method}: {err:?}"));
        for _ in 0..ROUND_LIMIT {
            self.pic.tick();
            self.mock_outcalls(method, &mut outcalls);
            if let Some(reply) = self.pic.ingress_status(id.clone()) {
                let bytes = reply.unwrap_or_else(|err| panic!("{method}: {err:?}"));
                assert!(
                    outcalls.pending.is_empty(),
                    "{method}: missing planned XRPL outcalls"
                );
                return decode_one(&bytes).unwrap_or_else(|err| panic!("{method}: {err}"));
            }
        }
        panic!("{method} did not complete within {ROUND_LIMIT} PocketIC rounds");
    }

    pub fn timer_until(
        &self,
        label: &str,
        interval: Duration,
        expectations: &[ExpectedRpc<'_>],
        complete: impl Fn() -> bool,
    ) {
        self.pic.advance_time(interval);
        let mut outcalls = Outcalls::ordered(expectations);
        for _ in 0..ROUND_LIMIT {
            self.pic.tick();
            self.mock_outcalls(label, &mut outcalls);
            if outcalls.pending.is_empty() && complete() {
                return;
            }
        }
        panic!("{label} did not reach expected state within {ROUND_LIMIT} rounds ({} outcalls still expected)", outcalls.pending.len());
    }

    pub fn assert_quiet_timer_turn(&self, interval: Duration) {
        self.pic.advance_time(interval);
        self.assert_quiet_rounds("settled withdrawal timer");
    }

    pub fn assert_quiet_rounds(&self, label: &str) {
        // Drain scheduled callbacks while time is still fixed.
        let mut outcalls = Outcalls::ordered(&[]);
        for _ in 0..20 {
            self.pic.tick();
            self.mock_outcalls(label, &mut outcalls);
        }
    }

    fn mock_outcalls(&self, label: &str, outcalls: &mut Outcalls<'_, '_>) {
        for request in self.pic.get_canister_http() {
            let body: Value = serde_json::from_slice(&request.body).expect("outcall JSON");
            let rpc = body["method"].as_str().expect("outcall JSON-RPC method");
            let next = outcalls.take(&request.url, rpc).unwrap_or_else(|| {
                panic!("{label}: unexpected XRPL outcall {rpc} to {}", request.url)
            });
            assert_eq!(request.http_method, CanisterHttpMethod::POST);
            assert_eq!(request.url, next.url, "{label}: XRPL source");
            assert_eq!(rpc, next.method, "{label}: outcall order");
            let params = body["params"].as_array().expect("JSON-RPC params array");
            assert_eq!(params.len(), 1, "{label}: one JSON-RPC parameter object");
            let reply = (next.respond)(&params[0]);
            println!(
                "{label}: mocked XRPL {rpc} at {} with HTTP {}",
                next.url, next.status
            );
            self.pic
                .mock_canister_http_response(MockCanisterHttpResponse {
                    subnet_id: request.subnet_id,
                    request_id: request.request_id,
                    response: CanisterHttpResponse::CanisterHttpReply(CanisterHttpReply {
                        status: next.status,
                        headers: vec![],
                        body: serde_json::to_vec(&reply).unwrap(),
                    }),
                    additional_responses: vec![],
                });
        }
    }

    pub fn minter_info(&self) -> MinterInfo {
        self.query(self.minter, self.user, "get_minter_info", no_args())
    }

    pub fn deposit_info(&self) -> DepositInfo {
        self.deposit_info_for(self.user)
    }

    pub fn deposit_info_for(&self, caller: Principal) -> DepositInfo {
        self.update::<Result<_, String>>(
            self.minter,
            caller,
            "get_deposit_info",
            encode_one(Option::<Vec<u8>>::None).unwrap(),
            &[],
        )
        .expect("get_deposit_info")
    }

    pub fn balance(&self, owner: Principal) -> Nat {
        self.query(
            self.ledger,
            self.user,
            "icrc1_balance_of",
            encode_one(Account::from(owner)).unwrap(),
        )
    }

    pub fn supply(&self) -> Nat {
        self.query(self.ledger, self.user, "icrc1_total_supply", no_args())
    }
}

pub struct ExpectedRpc<'a> {
    pub url: &'static str,
    pub method: &'static str,
    pub status: u16,
    pub respond: &'a dyn Fn(&Value) -> Value,
}

impl<'a> ExpectedRpc<'a> {
    pub fn primary(method: &'static str, respond: &'a dyn Fn(&Value) -> Value) -> Self {
        Self {
            url: PRIMARY_URL,
            method,
            status: 200,
            respond,
        }
    }
}

struct Outcalls<'expected, 'reply> {
    pending: VecDeque<&'expected ExpectedRpc<'reply>>,
    allow_reordering: bool,
}

impl<'expected, 'reply> Outcalls<'expected, 'reply> {
    fn ordered(expectations: &'expected [ExpectedRpc<'reply>]) -> Self {
        Self {
            pending: expectations.iter().collect(),
            allow_reordering: false,
        }
    }

    fn take(&mut self, url: &str, method: &str) -> Option<&'expected ExpectedRpc<'reply>> {
        if self.allow_reordering {
            let position = self
                .pending
                .iter()
                .position(|rpc| rpc.url == url && rpc.method == method)?;
            self.pending.remove(position)
        } else {
            self.pending.pop_front()
        }
    }
}

pub fn no_args() -> Vec<u8> {
    candid::encode_args(()).unwrap()
}
