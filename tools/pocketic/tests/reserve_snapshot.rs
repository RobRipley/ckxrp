use crate::common::{no_args, Fixture};
use candid::{CandidType, Deserialize, Nat, Principal};

// Keep these wire types aligned with the public minter DID. The fixture reads
// the reply as an anonymous client, without linking the canister's Rust types.
#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub enum EvidenceStatus {
    NoObservation,
    Unavailable,
    Disputed,
    Stale,
    Observed,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub enum SourceMode {
    SingleSource,
    PairedSources,
}

#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ReserveInputs {
    pub custody_balance: Nat,
    pub operator_capital: Nat,
    pub ledger_supply: Nat,
    pub derived_supply: Nat,
    pub pending_mints: Nat,
    pub quarantined: Nat,
    pub owed_unsent_withdrawals: Nat,
    pub ledger_index: u32,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    UnderBacked { shortfall: Nat },
    SupplyMismatch { ledger: Nat, derived: Nat },
    UnexplainedSurplus { surplus: Nat },
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub struct Observation {
    pub observed_at_nanos: u64,
    pub ledger_first_observed_at_nanos: u64,
    pub inputs: ReserveInputs,
    pub tolerance_drops: Nat,
    pub verdict: Verdict,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub struct ReserveSnapshot {
    pub evidence_status: EvidenceStatus,
    pub source_mode: SourceMode,
    pub last_attempt_at_nanos: Option<u64>,
    pub last_completed: Option<Observation>,
    pub halted: bool,
}

pub fn snapshot(f: &Fixture) -> ReserveSnapshot {
    f.query(
        f.minter,
        Principal::anonymous(),
        "get_reserve_snapshot",
        no_args(),
    )
}

pub fn assert_no_observation(actual: &ReserveSnapshot, source_mode: SourceMode, halted: bool) {
    assert_eq!(
        actual,
        &ReserveSnapshot {
            evidence_status: EvidenceStatus::NoObservation,
            source_mode,
            last_attempt_at_nanos: None,
            last_completed: None,
            halted,
        }
    );
}

#[cfg(not(feature = "independent-acceptance"))]
#[test]
fn xrp23_default_reserve_query_reports_the_single_source_observation() {
    use crate::common::{ExpectedRpc, LEDGER_INDEX, OPERATOR_CAPITAL, SEQUENCE};
    use serde_json::json;

    let f = Fixture::install();
    assert_no_observation(&snapshot(&f), SourceMode::SingleSource, false);

    let deposit = f.deposit_info();
    let start = f.pic.get_time().as_nanos_since_unix_epoch();
    let reconciled = f.update::<Result<String, String>>(
        f.minter, f.governance, "force_reconcile", no_args(),
        &[ExpectedRpc::primary("account_info", &|params| {
            assert_eq!(params, &json!({"account":deposit.custody_address,"ledger_index":"validated","strict":true}));
            json!({"result":{"ledger_index":LEDGER_INDEX,"account_data":{"Sequence":SEQUENCE,"Balance":OPERATOR_CAPITAL.to_string()}}})
        })],
    );
    assert_eq!(reconciled, Ok("Ok".into()));

    let actual = snapshot(&f);
    assert_eq!(actual.evidence_status, EvidenceStatus::Observed);
    assert_eq!(actual.source_mode, SourceMode::SingleSource);
    assert!(!actual.halted);
    let observation = actual
        .last_completed
        .as_ref()
        .expect("completed reserve observation");
    let zero = Nat::from(0u8);
    assert_eq!(
        observation.inputs,
        ReserveInputs {
            custody_balance: Nat::from(OPERATOR_CAPITAL),
            operator_capital: Nat::from(OPERATOR_CAPITAL),
            ledger_supply: f.supply(),
            derived_supply: zero.clone(),
            pending_mints: zero.clone(),
            quarantined: zero.clone(),
            owed_unsent_withdrawals: zero.clone(),
            ledger_index: LEDGER_INDEX,
        }
    );
    assert_eq!(observation.inputs.ledger_supply, zero);
    assert_eq!(observation.tolerance_drops, zero);
    assert_eq!(observation.verdict, Verdict::Ok);
    assert_eq!(
        observation.ledger_first_observed_at_nanos,
        observation.observed_at_nanos
    );
    let completed = actual.last_attempt_at_nanos.expect("attempt timestamp");
    assert!(start <= observation.observed_at_nanos && observation.observed_at_nanos <= completed);
    assert!(completed <= f.pic.get_time().as_nanos_since_unix_epoch());
    assert_eq!(
        snapshot(&f),
        actual,
        "query is read-only at fixed replica time"
    );
    println!("XRP-23 default: NoObservation -> {actual:?}");
}
