//! rippled JSON-RPC over RAW HTTPS outcalls (there is no XRP RPC canister on the
//! IC the way there is for Bitcoin / EVM). Every replica issues the same request
//! and must agree on the response byte-for-byte, so:
//!
//!  (a) Each `transform_*` reduces the body to ONLY the stable fields consumed,
//!      collapsing volatile rippled fields (server time, load factors, per-edge
//!      error tokens) so replicas converge. A raw rippled body would void
//!      consensus.
//!  (b) Reads are wrapped in a consensus-retry (`outcall_read`): a "validated"
//!      ledger advances every ~3-4s, so replicas can disagree when a ledger
//!      validates mid-fetch ("No consensus could be reached"). Re-issuing lands
//!      them on the same ledger. `submit` uses a NARROWER path (`outcall_submit`,
//!      single attempt) — a submit that reached a node may already have broadcast,
//!      so it must never be blindly re-issued on a consensus miss.
//!
//! ## delivered_amount (the partial-payment trap)
//! `tfPartialPayment` lets a Payment's `Amount` differ from what actually arrived.
//! The minter MUST credit `meta.delivered_amount`, NEVER `Amount`. `transform_tx`
//! passes `delivered_amount` (and `Destination`/`DestinationTag`/`TransactionType`)
//! through, and `parse_deposit_tx` returns it as [`DeliveredAmount`], which only
//! yields drops for a NATIVE-XRP string — issued-currency objects, the legacy
//! `"unavailable"` sentinel, and absent fields are never credited.
//!
//! ## Wiring note
//! For the outcalls to run, the four `transform_*` functions must be exposed as
//! `#[query]` shims on the canister (the IC resolves
//! `TransformContext::from_name("xrp_transform_account", …)` against the canister's
//! query methods). That registration lives in `lib.rs`; the transforms/parsers
//! here are pure and unit-tested directly.

use ic_cdk::api::call::RejectionCode;
use ic_cdk::api::management_canister::http_request::{
    http_request, CanisterHttpRequestArgument, HttpHeader, HttpMethod, HttpResponse, TransformArgs,
    TransformContext,
};
use serde_json::{json, Value};

use super::config::xrp_schnorr_key_name;

#[cfg(feature = "independent-verification")]
pub(crate) mod independent_deposit;

const MAINNET_URL: &str = "https://xrplcluster.com/";
const TESTNET_URL: &str = "https://s.altnet.rippletest.net:51234/";

pub const MAX_READ_BYTES: u64 = 8_192;
pub const MAX_SUBMIT_BYTES: u64 = 8_192;
/// `tx` responses carry full transaction metadata (`AffectedNodes`), which is far
/// larger than the small `account_info`/`server_state` bodies and lives in the
/// same object as `delivered_amount`. If the raw body were truncated, the JSON
/// would not parse and the deposit could never be verified — so the `tx` read gets
/// a generous cap. A (pathological) tx whose metadata exceeds this still parses to
/// a `parse_error` and falls through to manual recovery; native-XRP Payments are
/// well within it.
pub const MAX_TX_BYTES: u64 = 65_536;

pub(crate) const READ_CYCLES: u128 = 2_000_000_000;
pub const TX_CYCLES: u128 = 6_000_000_000;
pub const SUBMIT_CYCLES: u128 = 4_000_000_000;

/// How many times a consensus-relative READ is re-issued on the transient
/// consensus-miss class before giving up. Reads are idempotent, so retrying is
/// safe; a validated ledger usually stabilises within a couple of rounds.
pub(crate) const READ_RETRIES: u8 = 3;

/// Parsed `account_info` result. `exists=false` for `actNotFound` (an unfunded
/// account); `ledger_index` is still returned so a withdrawal can set
/// `LastLedgerSequence`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XrpAccountInfo {
    pub exists: bool,
    pub sequence: u32,
    pub balance_drops: u128,
    pub ledger_index: u32,
}

/// Validation status of a transaction, used to confirm a SUBMITTED withdrawal
/// landed. (Deposit verification uses the richer [`parse_deposit_tx`].)
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XrpTxStatus {
    /// Validated into a closed ledger with a `tes*` engine result.
    Validated { ledger_index: u32 },
    /// Not (yet) validated, or `txnNotFound`.
    NotFound,
    /// Validated but the transaction failed (non-`tes*` result).
    Failed,
}

/// What a Payment actually delivered — the partial-payment-safe amount. Only
/// [`DeliveredAmount::Drops`] may ever be credited to a depositor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveredAmount {
    /// Native XRP, in drops — the ONLY case a deposit may be credited from.
    Drops(u128),
    /// An issued-currency (token / IOU) object — NOT native XRP; never credited.
    IssuedCurrency,
    /// The legacy `"unavailable"` sentinel (pre-2014 partial payments) or an
    /// otherwise unparsable amount — cannot determine delivery; never credited.
    Unavailable,
    /// The field is absent (e.g. a non-Payment transaction); never credited.
    Absent,
}

/// Outcome of looking up a transaction for DEPOSIT verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XrpTxOutcome {
    /// Not yet in a validated ledger, or `txnNotFound`. The caller retries later.
    Pending,
    /// In a validated ledger. Every field below is immutable and consensus-safe.
    Validated(ValidatedTx),
}

/// The consensus-safe facts about a validated transaction the deposit FSM needs.
/// The FSM (not the parser) compares `destination` against the custody account and
/// looks `destination_tag` up in the registry — keeping policy out of the parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedTx {
    pub ledger_index: u32,
    /// `true` iff the engine result is in the `tes` (success) class.
    pub succeeded: bool,
    pub engine_result: String,
    /// e.g. `"Payment"`. Empty string if absent.
    pub transaction_type: String,
    /// Source (sending) classic address — for refund-to-source recovery.
    pub source: Option<String>,
    /// Destination classic address, if present.
    pub destination: Option<String>,
    /// `Some(0)` (a real zero tag) is distinct from `None` (no tag).
    pub destination_tag: Option<u32>,
    /// What was actually delivered (NEVER the `Amount` field).
    pub delivered: DeliveredAmount,
}

/// Select the rippled cluster by key name: mainnet for the production key,
/// the public altnet testnet otherwise (matches the `test_key_1` default).
pub fn rpc_url(chain_key_name: &str) -> &'static str {
    if chain_key_name == "key_1" {
        MAINNET_URL
    } else {
        TESTNET_URL
    }
}

fn rpc_body(method: &str, params: Value) -> Vec<u8> {
    json!({ "method": method, "params": [params] })
        .to_string()
        .into_bytes()
}

fn build_request(
    chain_key_name: &str,
    method: &str,
    params: Value,
    max_response_bytes: u64,
    transform_name: &str,
) -> CanisterHttpRequestArgument {
    CanisterHttpRequestArgument {
        url: rpc_url(chain_key_name).to_string(),
        method: HttpMethod::POST,
        body: Some(rpc_body(method, params)),
        max_response_bytes: Some(max_response_bytes),
        headers: vec![HttpHeader {
            name: "content-type".to_string(),
            value: "application/json".to_string(),
        }],
        transform: Some(TransformContext::from_name(
            transform_name.to_string(),
            vec![],
        )),
    }
}

pub fn account_info_request(chain_key_name: &str, account: &str) -> CanisterHttpRequestArgument {
    build_request(
        chain_key_name,
        "account_info",
        json!({ "account": account, "ledger_index": "validated", "strict": true }),
        MAX_READ_BYTES,
        "xrp_transform_account",
    )
}

pub fn server_state_request(chain_key_name: &str) -> CanisterHttpRequestArgument {
    build_request(
        chain_key_name,
        "server_state",
        json!({}),
        MAX_READ_BYTES,
        "xrp_transform_server",
    )
}

pub fn submit_request(chain_key_name: &str, tx_blob_hex: &str) -> CanisterHttpRequestArgument {
    build_request(
        chain_key_name,
        "submit",
        json!({ "tx_blob": tx_blob_hex }),
        MAX_SUBMIT_BYTES,
        "xrp_transform_submit",
    )
}

pub fn tx_request(chain_key_name: &str, tx_hash: &str) -> CanisterHttpRequestArgument {
    build_request(
        chain_key_name,
        "tx",
        json!({ "transaction": tx_hash, "binary": false }),
        MAX_TX_BYTES,
        "xrp_transform_tx",
    )
}

// ---- transforms (pure; must be exported as #[query] to activate outcalls) ----

/// Build the canonical reduced response. IC HTTPS-outcall consensus runs over the
/// FULL transformed response (status + body; headers are excluded), so the status
/// MUST be a fixed constant: a round-robin rippled cluster can return 200 on one
/// replica and 429/503 on another for the same logical body, which would void
/// consensus even when the reduced bodies are identical. All error/edge signal is
/// carried in the body (`parse_error`/`error`), and the parsers key entirely off
/// the body, so pinning the status to 200 is loss-free.
fn reduced_response(body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status: candid::Nat::from(200u16),
        headers: vec![],
        body,
    }
}

/// Read a transaction field from either the flat `result` (rippled API v1) or the
/// nested `result.tx_json` (API v2), so the parser is robust to either shape.
fn tx_field<'a>(result: &'a Value, field: &str) -> Option<&'a Value> {
    result
        .get(field)
        .or_else(|| result.get("tx_json").and_then(|t| t.get(field)))
}

/// The transaction metadata object, under `meta` (usual) or `metaData` (some
/// response shapes).
fn tx_meta(result: &Value) -> Option<&Value> {
    result.get("meta").or_else(|| result.get("metaData"))
}

pub fn transform_account(args: TransformArgs) -> HttpResponse {
    let reduced = match serde_json::from_slice::<Value>(&args.response.body) {
        Ok(v) => {
            let r = v.get("result");
            json!({
                "sequence": r.and_then(|r| r.pointer("/account_data/Sequence")),
                "balance": r.and_then(|r| r.pointer("/account_data/Balance")),
                "ledger_index": r.and_then(|r| r.get("ledger_index")),
                "ledger_current_index": r.and_then(|r| r.get("ledger_current_index")),
                "error": r.and_then(|r| r.get("error")),
            })
        }
        Err(_) => json!({ "parse_error": true }),
    };
    reduced_response(reduced.to_string().into_bytes())
}

pub fn transform_server(args: TransformArgs) -> HttpResponse {
    let reduced = match serde_json::from_slice::<Value>(&args.response.body) {
        Ok(v) => json!({
            "reserve_base": v.pointer("/result/state/validated_ledger/reserve_base"),
            "error": v.pointer("/result/error"),
        }),
        Err(_) => json!({ "parse_error": true }),
    };
    reduced_response(reduced.to_string().into_bytes())
}

pub fn transform_submit(args: TransformArgs) -> HttpResponse {
    let reduced = match serde_json::from_slice::<Value>(&args.response.body) {
        Ok(v) => json!({
            "engine_result": v.pointer("/result/engine_result"),
            "hash": v.pointer("/result/tx_json/hash"),
            "error": v.pointer("/result/error"),
        }),
        Err(_) => json!({ "parse_error": true }),
    };
    reduced_response(reduced.to_string().into_bytes())
}

pub fn transform_tx(args: TransformArgs) -> HttpResponse {
    #[cfg(feature = "independent-verification")]
    if args.context == independent_deposit::TRANSFORM_CONTEXT {
        return independent_deposit::transform(args);
    }

    let reduced = match serde_json::from_slice::<Value>(&args.response.body) {
        Ok(v) => {
            let r = v.get("result");
            let meta = r.and_then(tx_meta);
            json!({
                "validated": r.and_then(|r| r.get("validated")),
                "engine_result": meta.and_then(|m| m.get("TransactionResult")),
                "ledger_index": r.and_then(|r| r.get("ledger_index")),
                "transaction_type": r.and_then(|r| tx_field(r, "TransactionType")),
                "account": r.and_then(|r| tx_field(r, "Account")),
                "destination": r.and_then(|r| tx_field(r, "Destination")),
                "destination_tag": r.and_then(|r| tx_field(r, "DestinationTag")),
                // Partial-payment-safe: the actually-delivered amount, NOT Amount.
                "delivered_amount": meta.and_then(|m| {
                    m.get("delivered_amount").or_else(|| m.get("DeliveredAmount"))
                }),
                "error": r.and_then(|r| r.get("error")),
            })
        }
        Err(_) => json!({ "parse_error": true }),
    };
    reduced_response(reduced.to_string().into_bytes())
}

// ---- parsers (operate on the reduced transform output) ----

fn as_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}
fn as_u128(v: &Value) -> Option<u128> {
    v.as_u64()
        .map(u128::from)
        .or_else(|| v.as_str().and_then(|s| s.parse::<u128>().ok()))
}

/// Classify a `delivered_amount` value. Native XRP is a drops STRING; an
/// issued-currency object, the `"unavailable"` sentinel, an unparsable string, or
/// absence are all NON-creditable.
fn classify_delivered(v: Option<&Value>) -> DeliveredAmount {
    match v {
        None | Some(Value::Null) => DeliveredAmount::Absent,
        Some(Value::String(s)) if s == "unavailable" => DeliveredAmount::Unavailable,
        Some(Value::String(s)) => match s.parse::<u128>() {
            Ok(d) => DeliveredAmount::Drops(d),
            Err(_) => DeliveredAmount::Unavailable,
        },
        // rippled always serialises native XRP as a string, but accept a JSON
        // number defensively (still treated as drops).
        Some(Value::Number(n)) => match n.as_u64() {
            Some(d) => DeliveredAmount::Drops(u128::from(d)),
            None => DeliveredAmount::Unavailable,
        },
        // An object is an issued-currency amount: {currency, issuer, value}.
        Some(Value::Object(_)) => DeliveredAmount::IssuedCurrency,
        Some(_) => DeliveredAmount::Unavailable,
    }
}

pub fn parse_account_info(body: &[u8]) -> Result<XrpAccountInfo, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("json: {e}"))?;
    if v.get("parse_error").and_then(Value::as_bool) == Some(true) {
        return Err("account_info: unparseable rippled response".to_string());
    }
    let err = v.get("error").and_then(Value::as_str);
    if err == Some("actNotFound") {
        let ledger_index = as_u64(v.get("ledger_current_index").unwrap_or(&Value::Null))
            .or_else(|| as_u64(v.get("ledger_index").unwrap_or(&Value::Null)))
            .ok_or_else(|| "actNotFound without a ledger index".to_string())?
            as u32;
        return Ok(XrpAccountInfo {
            exists: false,
            sequence: 0,
            balance_drops: 0,
            ledger_index,
        });
    }
    if let Some(e) = err {
        return Err(format!("account_info error: {e}"));
    }
    let sequence = as_u64(v.get("sequence").unwrap_or(&Value::Null))
        .ok_or_else(|| "missing Sequence".to_string())? as u32;
    let balance_drops = as_u128(v.get("balance").unwrap_or(&Value::Null))
        .ok_or_else(|| "missing Balance".to_string())?;
    let ledger_index = as_u64(v.get("ledger_index").unwrap_or(&Value::Null))
        .ok_or_else(|| "missing ledger_index".to_string())? as u32;
    Ok(XrpAccountInfo {
        exists: true,
        sequence,
        balance_drops,
        ledger_index,
    })
}

pub fn parse_reserve_base(body: &[u8]) -> Result<u128, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("json: {e}"))?;
    if v.get("parse_error").and_then(Value::as_bool) == Some(true) {
        return Err("server_state: unparseable rippled response".to_string());
    }
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        return Err(format!("server_state error: {e}"));
    }
    as_u128(v.get("reserve_base").unwrap_or(&Value::Null))
        .ok_or_else(|| "missing reserve_base".to_string())
}

/// Returns the tx hash for an accepted submission. `tes*`/`ter*` engine results
/// are accepted (applied / queued); anything else is surfaced as an error.
pub fn parse_submit(body: &[u8]) -> Result<String, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("json: {e}"))?;
    if v.get("parse_error").and_then(Value::as_bool) == Some(true) {
        return Err("submit: unparseable rippled response".to_string());
    }
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        return Err(format!("submit rpc error: {e}"));
    }
    let engine = v.get("engine_result").and_then(Value::as_str).unwrap_or("");
    let hash = v.get("hash").and_then(Value::as_str).map(String::from);
    if engine.starts_with("tes") || engine.starts_with("ter") {
        hash.ok_or_else(|| format!("submit accepted ({engine}) but no hash"))
    } else {
        Err(format!("submit rejected: {engine}"))
    }
}

/// Validation status for a SUBMITTED withdrawal (does not read delivered_amount).
pub fn parse_tx_status(body: &[u8]) -> Result<XrpTxStatus, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("json: {e}"))?;
    if v.get("parse_error").and_then(Value::as_bool) == Some(true) {
        return Err("tx: unparseable rippled response".to_string());
    }
    if v.get("error").and_then(Value::as_str) == Some("txnNotFound") {
        return Ok(XrpTxStatus::NotFound);
    }
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        return Err(format!("tx rpc error: {e}"));
    }
    // Not yet in a validated ledger => treat as not-found (caller retries later).
    if v.get("validated").and_then(Value::as_bool) != Some(true) {
        return Ok(XrpTxStatus::NotFound);
    }
    let engine = v.get("engine_result").and_then(Value::as_str).unwrap_or("");
    if engine.starts_with("tes") {
        let ledger_index = as_u64(v.get("ledger_index").unwrap_or(&Value::Null))
            .ok_or_else(|| "validated tx without ledger_index".to_string())?
            as u32;
        Ok(XrpTxStatus::Validated { ledger_index })
    } else {
        Ok(XrpTxStatus::Failed)
    }
}

/// Parse a `tx` lookup for DEPOSIT verification: returns the validated, immutable
/// facts (including the partial-payment-safe `delivered`), or `Pending` if the tx
/// is not yet in a validated ledger. The caller applies policy (destination match,
/// tag lookup, success/type checks).
pub fn parse_deposit_tx(body: &[u8]) -> Result<XrpTxOutcome, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("json: {e}"))?;
    if v.get("parse_error").and_then(Value::as_bool) == Some(true) {
        return Err("tx: unparseable rippled response".to_string());
    }
    if v.get("error").and_then(Value::as_str) == Some("txnNotFound") {
        return Ok(XrpTxOutcome::Pending);
    }
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        return Err(format!("tx rpc error: {e}"));
    }
    if v.get("validated").and_then(Value::as_bool) != Some(true) {
        return Ok(XrpTxOutcome::Pending);
    }
    let engine_result = v
        .get("engine_result")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ledger_index = as_u64(v.get("ledger_index").unwrap_or(&Value::Null))
        .ok_or_else(|| "validated tx without ledger_index".to_string())?
        as u32;
    let transaction_type = v
        .get("transaction_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let source = v.get("account").and_then(Value::as_str).map(String::from);
    let destination = v
        .get("destination")
        .and_then(Value::as_str)
        .map(String::from);
    // Range-check rather than silently truncating: an out-of-u32 value (an honest
    // rippled never emits one for an STUInt32 tag) maps to None -> quarantine,
    // never wraps onto a different registered tag.
    let destination_tag = as_u64(v.get("destination_tag").unwrap_or(&Value::Null))
        .and_then(|t| u32::try_from(t).ok());
    let delivered = classify_delivered(v.get("delivered_amount"));
    Ok(XrpTxOutcome::Validated(ValidatedTx {
        ledger_index,
        succeeded: engine_result.starts_with("tes"),
        engine_result,
        transaction_type,
        source,
        destination,
        destination_tag,
        delivered,
    }))
}

// ---- async outcalls (consensus-retry wrapped) ----

/// True for the transient consensus-miss class that is safe to re-issue on a READ.
fn is_transient(code: RejectionCode, msg: &str) -> bool {
    matches!(code, RejectionCode::SysTransient)
        || msg.contains("No consensus could be reached")
        || msg.contains("Timeout expired")
}

/// Issue a consensus-relative READ, re-issuing on the transient consensus-miss
/// class up to `READ_RETRIES` times. Returns the (already-transformed) body.
pub(crate) async fn outcall_read(
    req: CanisterHttpRequestArgument,
    cycles: u128,
) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for attempt in 0..READ_RETRIES {
        match http_request(req.clone(), cycles).await {
            Ok((resp,)) => return Ok(resp.body),
            Err((code, msg)) if is_transient(code, &msg) => {
                last = format!("attempt {}: {code:?}: {msg}", attempt + 1);
            }
            Err((code, msg)) => return Err(format!("{code:?}: {msg}")),
        }
    }
    Err(format!(
        "read failed after {READ_RETRIES} attempts ({last})"
    ))
}

/// Issue `submit` exactly ONCE. A submit that reached a node may already have
/// broadcast, so a consensus miss is NOT re-issued (that would risk a double
/// send). On a consensus miss the caller records the expected hash and
/// confirms-before-resubmit instead.
async fn outcall_submit(req: CanisterHttpRequestArgument) -> Result<Vec<u8>, String> {
    match http_request(req, SUBMIT_CYCLES).await {
        Ok((resp,)) => Ok(resp.body),
        Err((code, msg)) => Err(format!("{code:?}: {msg}")),
    }
}

/// Read `account_info` (validated): sequence, balance, ledger index.
pub async fn fetch_account_info(account: &str) -> Result<XrpAccountInfo, String> {
    let body = outcall_read(
        account_info_request(&xrp_schnorr_key_name(), account),
        READ_CYCLES,
    )
    .await?;
    parse_account_info(&body)
}

/// Read the base reserve (drops) from `server_state`.
pub async fn fetch_reserve_base() -> Result<u128, String> {
    let body = outcall_read(server_state_request(&xrp_schnorr_key_name()), READ_CYCLES).await?;
    parse_reserve_base(&body)
}

/// Submit a hex-encoded signed tx blob; returns the rippled-reported hash on a
/// `tes*`/`ter*` engine result (the caller should prefer the LOCALLY computed
/// hash from `xrpl_core::sign::tx_hash`).
pub async fn submit_blob(tx_blob_hex: &str) -> Result<String, String> {
    let body = outcall_submit(submit_request(&xrp_schnorr_key_name(), tx_blob_hex)).await?;
    parse_submit(&body)
}

/// Look up a SUBMITTED withdrawal's validation status.
pub async fn fetch_tx_status(tx_hash: &str) -> Result<XrpTxStatus, String> {
    let body = outcall_read(tx_request(&xrp_schnorr_key_name(), tx_hash), TX_CYCLES).await?;
    parse_tx_status(&body)
}

/// Look up a DEPOSIT transaction for verification (reads delivered_amount).
#[cfg(not(feature = "independent-verification"))]
pub async fn fetch_deposit_tx(tx_hash: &str) -> Result<XrpTxOutcome, String> {
    let body = outcall_read(tx_request(&xrp_schnorr_key_name(), tx_hash), TX_CYCLES).await?;
    parse_deposit_tx(&body)
}

/// Require two independent, validated observations of the same deposit.
#[cfg(feature = "independent-verification")]
pub async fn fetch_deposit_tx(tx_hash: &str) -> Result<XrpTxOutcome, String> {
    Ok(independent_deposit::fetch(tx_hash, |url| {
        let mut request = tx_request(&xrp_schnorr_key_name(), tx_hash);
        request.url = url.into();
        if let Some(transform) = request.transform.as_mut() {
            transform.context = independent_deposit::TRANSFORM_CONTEXT.to_vec();
        }
        outcall_read(request, TX_CYCLES)
    })
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_account_info_reads_funded() {
        let body = br#"{"sequence":42,"balance":"25000000","ledger_index":9000000,"ledger_current_index":null,"error":null}"#;
        let a = parse_account_info(body).unwrap();
        assert_eq!(
            a,
            XrpAccountInfo {
                exists: true,
                sequence: 42,
                balance_drops: 25_000_000,
                ledger_index: 9_000_000
            }
        );
    }

    #[test]
    fn parse_account_info_handles_unfunded() {
        let body = br#"{"sequence":null,"balance":null,"ledger_index":null,"ledger_current_index":9000001,"error":"actNotFound"}"#;
        let a = parse_account_info(body).unwrap();
        assert!(!a.exists);
        assert_eq!(a.balance_drops, 0);
        assert_eq!(a.ledger_index, 9_000_001);
    }

    #[test]
    fn parse_reserve_base_reads_drops() {
        let body = br#"{"reserve_base":1000000,"error":null}"#;
        assert_eq!(parse_reserve_base(body).unwrap(), 1_000_000);
    }

    #[test]
    fn parse_submit_accepts_tes_and_ter() {
        assert_eq!(
            parse_submit(br#"{"engine_result":"tesSUCCESS","hash":"ABC","error":null}"#).unwrap(),
            "ABC"
        );
        assert_eq!(
            parse_submit(br#"{"engine_result":"terQUEUED","hash":"DEF","error":null}"#).unwrap(),
            "DEF"
        );
    }

    #[test]
    fn parse_submit_rejects_tec_and_tef() {
        assert!(parse_submit(
            br#"{"engine_result":"tecUNFUNDED_PAYMENT","hash":"X","error":null}"#
        )
        .is_err());
        assert!(
            parse_submit(br#"{"engine_result":"tefMAX_LEDGER","hash":null,"error":null}"#).is_err()
        );
    }

    #[test]
    fn parse_tx_status_validated_success() {
        let body =
            br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":9000000,"error":null}"#;
        assert_eq!(
            parse_tx_status(body).unwrap(),
            XrpTxStatus::Validated {
                ledger_index: 9_000_000
            }
        );
    }

    #[test]
    fn parse_tx_status_not_found_and_unvalidated() {
        assert_eq!(
            parse_tx_status(br#"{"error":"txnNotFound"}"#).unwrap(),
            XrpTxStatus::NotFound
        );
        assert_eq!(
            parse_tx_status(br#"{"validated":false,"engine_result":"tesSUCCESS"}"#).unwrap(),
            XrpTxStatus::NotFound
        );
    }

    #[test]
    fn parse_tx_status_failed_when_validated_non_tes() {
        let body =
            br#"{"validated":true,"engine_result":"tecPATH_DRY","ledger_index":9000000,"error":null}"#;
        assert_eq!(parse_tx_status(body).unwrap(), XrpTxStatus::Failed);
    }

    // ── delivered_amount / deposit-tx parsing (the partial-payment trap) ──────

    fn validated(body: &[u8]) -> ValidatedTx {
        match parse_deposit_tx(body).unwrap() {
            XrpTxOutcome::Validated(tx) => tx,
            XrpTxOutcome::Pending => panic!("expected Validated, got Pending"),
        }
    }

    #[test]
    fn deposit_tx_credits_delivered_amount_not_amount() {
        // tfPartialPayment: Amount says 1 XRP, but only 1 drop was DELIVERED.
        // The minter must credit 1 drop. (Amount isn't even in the reduced body —
        // this asserts the design never has access to it on the credit path.)
        let body = br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":9000000,
            "transaction_type":"Payment","destination":"rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo",
            "destination_tag":12345,"delivered_amount":"1","error":null}"#;
        let tx = validated(body);
        assert_eq!(tx.delivered, DeliveredAmount::Drops(1));
        assert!(tx.succeeded);
        assert_eq!(tx.transaction_type, "Payment");
        assert_eq!(
            tx.destination.as_deref(),
            Some("rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo")
        );
        assert_eq!(tx.destination_tag, Some(12345));
    }

    #[test]
    fn deposit_tx_full_payment_drops() {
        let body = br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":9000000,
            "transaction_type":"Payment","destination":"rDest","destination_tag":7,
            "delivered_amount":"25000000","error":null}"#;
        assert_eq!(
            validated(body).delivered,
            DeliveredAmount::Drops(25_000_000)
        );
    }

    #[test]
    fn deposit_tx_issued_currency_is_not_credited() {
        // An IOU/token delivered_amount is an OBJECT, never native XRP.
        let body = br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":9000000,
            "transaction_type":"Payment","destination":"rDest","destination_tag":7,
            "delivered_amount":{"currency":"USD","issuer":"rIssuer","value":"100"},"error":null}"#;
        assert_eq!(validated(body).delivered, DeliveredAmount::IssuedCurrency);
    }

    #[test]
    fn deposit_tx_unavailable_sentinel_is_not_credited() {
        let body = br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":9000000,
            "transaction_type":"Payment","destination":"rDest","delivered_amount":"unavailable","error":null}"#;
        assert_eq!(validated(body).delivered, DeliveredAmount::Unavailable);
    }

    #[test]
    fn deposit_tx_absent_delivered_is_not_credited() {
        // A non-Payment (or a tx with no delivered_amount) must NOT be credited and
        // must NOT fall back to any Amount field.
        let body = br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":9000000,
            "transaction_type":"AccountSet","destination":null,"error":null}"#;
        let tx = validated(body);
        assert_eq!(tx.delivered, DeliveredAmount::Absent);
        assert_eq!(tx.transaction_type, "AccountSet");
        assert_eq!(tx.destination, None);
    }

    #[test]
    fn deposit_tx_tag_zero_distinct_from_absent() {
        let with_zero = br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":1,
            "transaction_type":"Payment","destination":"rD","destination_tag":0,"delivered_amount":"5","error":null}"#;
        let absent = br#"{"validated":true,"engine_result":"tesSUCCESS","ledger_index":1,
            "transaction_type":"Payment","destination":"rD","delivered_amount":"5","error":null}"#;
        assert_eq!(validated(with_zero).destination_tag, Some(0));
        assert_eq!(validated(absent).destination_tag, None);
    }

    #[test]
    fn deposit_tx_pending_when_unvalidated_or_notfound() {
        assert_eq!(
            parse_deposit_tx(br#"{"validated":false}"#).unwrap(),
            XrpTxOutcome::Pending
        );
        assert_eq!(
            parse_deposit_tx(br#"{"error":"txnNotFound"}"#).unwrap(),
            XrpTxOutcome::Pending
        );
    }

    #[test]
    fn deposit_tx_failed_engine_result_is_not_success() {
        let body = br#"{"validated":true,"engine_result":"tecPATH_PARTIAL","ledger_index":9000000,
            "transaction_type":"Payment","destination":"rD","delivered_amount":"1","error":null}"#;
        let tx = validated(body);
        assert!(!tx.succeeded, "tec* is not a success");
    }

    #[test]
    fn parse_deposit_tx_rejects_parse_error_and_rpc_error() {
        assert!(parse_deposit_tx(br#"{"parse_error":true}"#).is_err());
        assert!(parse_deposit_tx(br#"{"error":"amendmentBlocked"}"#).is_err());
    }

    // ── transforms (consensus convergence) ───────────────────────────────────

    #[test]
    fn transform_server_strips_volatile_fields() {
        let mk = |t: &str| {
            TransformArgs {
            response: HttpResponse {
                status: candid::Nat::from(200u32),
                headers: vec![HttpHeader {
                    name: "date".into(),
                    value: "now".into(),
                }],
                body: format!(
                    r#"{{"result":{{"state":{{"server_state":"full","time":"{t}","load_factor":256,"validated_ledger":{{"reserve_base":1000000,"seq":9000000}}}}}}}}"#
                )
                .into_bytes(),
            },
            context: vec![],
        }
        };
        let a = transform_server(mk("A"));
        let b = transform_server(mk("B"));
        assert_eq!(a.body, b.body, "replicas converge");
        assert_eq!(parse_reserve_base(&a.body).unwrap(), 1_000_000);
    }

    #[test]
    fn transform_account_collapses_non_json_edge_error() {
        let mk = |html: &[u8]| TransformArgs {
            response: HttpResponse {
                status: candid::Nat::from(429u32),
                headers: vec![],
                body: html.to_vec(),
            },
            context: vec![],
        };
        let a = transform_account(mk(b"<html>ray=A</html>"));
        let b = transform_account(mk(b"<html>ray=B</html>"));
        assert_eq!(a.body, b.body);
        assert!(parse_account_info(&a.body)
            .unwrap_err()
            .contains("unparseable"));
    }

    #[test]
    fn transform_normalizes_status_across_replicas() {
        let mk = |status: u32| {
            TransformArgs {
            response: HttpResponse {
                status: candid::Nat::from(status),
                headers: vec![HttpHeader {
                    name: "x-edge".into(),
                    value: format!("node-{status}"),
                }],
                body: br#"{"result":{"account_data":{"Sequence":42,"Balance":"25000000"},"ledger_index":9000000}}"#
                    .to_vec(),
            },
            context: vec![],
        }
        };
        let ok = transform_account(mk(200));
        let throttled = transform_account(mk(503));
        assert_eq!(ok.status, throttled.status, "status pinned for consensus");
        assert_eq!(ok.body, throttled.body, "bodies converge");
        assert_eq!(
            ok.status,
            candid::Nat::from(200u32),
            "canonical status is 200"
        );
        assert_eq!(parse_account_info(&ok.body).unwrap().sequence, 42);
    }

    #[test]
    fn transform_tx_reduces_passes_delivered_and_converges() {
        // A realistic validated Payment with partial delivery + bulky AffectedNodes.
        // Volatile fields (close_time_human, an edge header) must be stripped; the
        // consensus-critical fields (incl. delivered_amount) must survive.
        let mk = |edge: &str| {
            TransformArgs {
            response: HttpResponse {
                status: candid::Nat::from(200u32),
                headers: vec![HttpHeader {
                    name: "x-ripple-edge".into(),
                    value: edge.into(),
                }],
                body: format!(
                    r#"{{"result":{{"validated":true,"ledger_index":9000000,"close_time_human":"{edge}",
                       "TransactionType":"Payment","Account":"rSender","Destination":"rCustody","DestinationTag":42,
                       "Amount":"1000000",
                       "meta":{{"TransactionResult":"tesSUCCESS","delivered_amount":"250",
                         "AffectedNodes":[{{"ModifiedNode":{{"LedgerEntryType":"AccountRoot","FinalFields":{{"Balance":"1"}}}}}}]}}}}}}"#
                )
                .into_bytes(),
            },
            context: vec![],
        }
        };
        let a = transform_tx(mk("2024-Jan-01"));
        let b = transform_tx(mk("2024-Dec-31"));
        assert_eq!(
            a.body, b.body,
            "volatile close_time/edge stripped -> converge"
        );
        let tx = match parse_deposit_tx(&a.body).unwrap() {
            XrpTxOutcome::Validated(t) => t,
            XrpTxOutcome::Pending => panic!("expected validated"),
        };
        // Credits the DELIVERED 250 drops, never the Amount of 1_000_000.
        assert_eq!(tx.delivered, DeliveredAmount::Drops(250));
        assert_eq!(tx.destination.as_deref(), Some("rCustody"));
        assert_eq!(tx.destination_tag, Some(42));
        assert_eq!(tx.transaction_type, "Payment");
        // parse_tx_status (withdraw-confirm path) reads the same reduced body.
        assert_eq!(
            parse_tx_status(&a.body).unwrap(),
            XrpTxStatus::Validated {
                ledger_index: 9_000_000
            }
        );
    }

    #[test]
    fn transform_tx_handles_api_v2_tx_json_shape() {
        // rippled API v2 nests the transaction under result.tx_json.
        let args = TransformArgs {
            response: HttpResponse {
                status: candid::Nat::from(200u32),
                headers: vec![],
                body: br#"{"result":{"validated":true,"ledger_index":50,
                    "tx_json":{"TransactionType":"Payment","Destination":"rNested","DestinationTag":9},
                    "meta":{"TransactionResult":"tesSUCCESS","delivered_amount":"77"}}}"#
                    .to_vec(),
            },
            context: vec![],
        };
        let reduced = transform_tx(args);
        let tx = match parse_deposit_tx(&reduced.body).unwrap() {
            XrpTxOutcome::Validated(t) => t,
            XrpTxOutcome::Pending => panic!("expected validated"),
        };
        assert_eq!(tx.destination.as_deref(), Some("rNested"));
        assert_eq!(tx.destination_tag, Some(9));
        assert_eq!(tx.delivered, DeliveredAmount::Drops(77));
    }

    #[test]
    fn rpc_url_selects_network_by_key() {
        assert_eq!(rpc_url("key_1"), MAINNET_URL);
        assert_eq!(rpc_url("test_key_1"), TESTNET_URL);
    }
}
