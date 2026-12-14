//! Deposit FSM: notify-then-verify → mint | quarantine.
//!
//! Split into a PURE decision core ([`decide_deposit`], the trap matrix, fully
//! unit-tested) and an async driver ([`process_notify`]) that performs the
//! exactly-once claim, the rippled verify outcall, the idempotent mint, and the
//! durable terminal write. Policy (destination match, tag lookup, success/type
//! checks) lives in the pure core; the parser only reports facts.

use crate::clients::{LedgerClient, LedgerError, RippledClient};
use crate::state::events::Event;
use crate::state::{
    self, ClaimResult, Config, DepositMintIntent, DepositMintPhase, QuarantineRecord, SeenState,
};
use crate::types::{Drops, StorableAccount, TxHash};
use crate::xrpl::rpc::{DeliveredAmount, ValidatedTx, XrpTxOutcome};

/// Max concurrent deposit verifications (bounds verify-outcall cycle spend).
pub const MAX_CONCURRENT_VERIFICATIONS: u32 = 20;

/// RAII guard: decrements the in-flight verification counter on every exit path.
struct VerifyGuard;
impl Drop for VerifyGuard {
    fn drop(&mut self) {
        state::end_verification();
    }
}

/// A claim older than this is treated as abandoned and may be reclaimed. Verify +
/// mint complete in seconds; minutes of `Pending` means a trapped attempt.
pub const CLAIM_STALE_NANOS: u64 = 5 * 60 * 1_000_000_000; // 5 minutes

/// What to do with a notified deposit, decided purely from the verified tx facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DepositDecision {
    /// Not yet in a validated ledger — release the claim and let the user retry.
    Pending,
    /// Credit `drops` ckXRP to `account` (registered under `tag`).
    Credit {
        account: StorableAccount,
        drops: Drops,
        tag: u32,
    },
    /// Native XRP is (or may be) in custody but cannot be auto-credited; hold for
    /// governance recovery. `drops` is the known delivered amount (0 if unknown);
    /// `tag` is the destination tag the deposit carried (for recovery context).
    Quarantine {
        drops: Drops,
        tag: Option<u32>,
        /// The sending XRPL address (for refund-to-source recovery), if known.
        source: Option<String>,
        reason: String,
    },
    /// The tx is structurally unusable as a deposit (failed, non-Payment, wrong
    /// destination, or no native value) — nothing to credit or hold.
    Reject { reason: String },
}

/// Decide a deposit's fate from the verified tx. `lookup_tag` resolves a
/// destination tag to its registered account; `custody_address` is OUR account.
///
/// The crediting rules, in order — every one a documented XRPL trap:
///  - not validated → `Pending`
///  - not `tes` success → `Reject` (the deposit didn't happen)
///  - not a `Payment` → `Reject`
///  - `Destination` ≠ our custody account → `Reject`
///  - `delivered_amount`: native drops credit; issued-currency → `Reject` (no
///    native value); `"unavailable"` → `Quarantine` (native XRP arrived, amount
///    undeterminable); absent → `Reject`. **`Amount` is never consulted.**
///  - tag absent / `Some(0)` / unknown → `Quarantine`
///  - below the minimum deposit → `Quarantine` (backed but not auto-credited)
///  - otherwise → `Credit`
pub fn decide_deposit(
    custody_address: &str,
    lookup_tag: impl Fn(u32) -> Option<StorableAccount>,
    min_deposit_drops: Drops,
    outcome: XrpTxOutcome,
) -> DepositDecision {
    let tx: ValidatedTx = match outcome {
        XrpTxOutcome::Pending => return DepositDecision::Pending,
        XrpTxOutcome::Validated(tx) => tx,
    };
    let tag_field = tx.destination_tag; // Copy; captured before any partial move
    let source_field = tx.source.clone();

    if !tx.succeeded {
        return DepositDecision::Reject {
            reason: format!("deposit tx did not succeed: {}", tx.engine_result),
        };
    }
    if tx.transaction_type != "Payment" {
        return DepositDecision::Reject {
            reason: format!("not a Payment: {}", tx.transaction_type),
        };
    }
    match tx.destination.as_deref() {
        Some(d) if d == custody_address => {}
        other => {
            return DepositDecision::Reject {
                reason: format!("destination {other:?} is not the custody account"),
            };
        }
    }

    // The partial-payment trap: credit ONLY a native-XRP delivered amount.
    let drops = match tx.delivered {
        DeliveredAmount::Drops(d) => d,
        DeliveredAmount::IssuedCurrency => {
            return DepositDecision::Reject {
                reason: "delivered_amount is an issued currency, not native XRP".to_string(),
            };
        }
        DeliveredAmount::Unavailable => {
            // Native XRP may have arrived but the amount is undeterminable from the
            // API — never guess; hold for governance.
            return DepositDecision::Quarantine {
                drops: 0,
                tag: tag_field,
                source: source_field.clone(),
                reason: "delivered_amount unavailable".to_string(),
            };
        }
        DeliveredAmount::Absent => {
            return DepositDecision::Reject {
                reason: "no delivered_amount on the transaction".to_string(),
            };
        }
    };

    // Tag routing: absent / Some(0) / unknown → quarantine (still backed).
    let account = match tx.destination_tag {
        Some(tag) if tag != 0 => match lookup_tag(tag) {
            Some(account) => account,
            None => {
                return DepositDecision::Quarantine {
                    drops,
                    tag: tag_field,
                    source: source_field.clone(),
                    reason: format!("unknown destination tag {tag}"),
                };
            }
        },
        _ => {
            return DepositDecision::Quarantine {
                drops,
                tag: tag_field,
                source: source_field.clone(),
                reason: "missing or zero destination tag".to_string(),
            };
        }
    };

    if drops < min_deposit_drops {
        return DepositDecision::Quarantine {
            drops,
            tag: tag_field,
            source: source_field.clone(),
            reason: format!("below minimum deposit ({drops} < {min_deposit_drops})"),
        };
    }

    DepositDecision::Credit {
        account,
        drops,
        // Safe: matched above; re-extract for the record.
        tag: tx.destination_tag.expect("matched a non-zero tag"),
    }
}

/// The outcome of driving a `notify_deposit` to completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessOutcome {
    Minted { block: u64, drops: Drops },
    Quarantined { reason: String },
    Rejected { reason: String },
    Pending,
}

fn is_plausible_tx_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Deterministic idempotency memo: the 32-byte decoded tx hash (fits the default
/// 32-byte ICRC memo limit). Stable across retries so the ledger dedups a re-mint.
fn deposit_memo(hash: &TxHash) -> Vec<u8> {
    hex::decode(hash.as_str()).unwrap_or_default()
}

fn outcome_from_state(s: SeenState) -> ProcessOutcome {
    match s {
        SeenState::Minted { drops, block, .. } => ProcessOutcome::Minted { block, drops },
        SeenState::Quarantined { .. } => ProcessOutcome::Quarantined {
            reason: "already quarantined".to_string(),
        },
        SeenState::Rejected => ProcessOutcome::Rejected {
            reason: "already rejected".to_string(),
        },
        SeenState::Pending { .. } => ProcessOutcome::Pending,
    }
}

fn owns_claim(state: &SeenState, since: u64, created_at_time: u64) -> bool {
    matches!(
        state,
        SeenState::Pending { since_nanos, created_at_time: claimed_at }
            if *since_nanos == since && *claimed_at == created_at_time
    )
}

/// Record a quarantined deposit (held, backed) and return its outcome.
fn quarantine(
    hash: &TxHash,
    drops: Drops,
    tag: Option<u32>,
    source: Option<String>,
    reason: String,
) -> ProcessOutcome {
    state::insert_quarantine(
        hash,
        QuarantineRecord {
            drops,
            destination_tag: tag,
            source,
            reason: reason.clone(),
            resolved: false,
        },
    );
    state::finish_deposit(hash, SeenState::Quarantined { drops });
    state::append_event(Event::Quarantined {
        tx_hash: hash.0.clone(),
        drops,
        reason: reason.clone(),
    });
    ProcessOutcome::Quarantined { reason }
}

/// Drive `notify_deposit`: exactly-once claim → verify → mint | quarantine. The
/// claim is a synchronous compare-and-set BEFORE any await; the mint is idempotent
/// (memo+created_at_time) and the durable terminal write is the FIRST trap-free
/// action after the mint await — so neither a concurrent call nor a lost callback
/// can double-mint.
pub async fn process_notify(
    rippled: &impl RippledClient,
    ledger: &impl LedgerClient,
    tx_hash_raw: &str,
    now_nanos: u64,
    custody_address: &str,
    cfg: &Config,
) -> Result<ProcessOutcome, String> {
    process_notify_with_admission(
        rippled,
        ledger,
        tx_hash_raw,
        now_nanos,
        custody_address,
        cfg,
        || true,
    )
    .await
}

pub(crate) async fn process_notify_with_admission(
    rippled: &impl RippledClient,
    ledger: &impl LedgerClient,
    tx_hash_raw: &str,
    now_nanos: u64,
    custody_address: &str,
    cfg: &Config,
    admit_verification: impl FnOnce() -> bool,
) -> Result<ProcessOutcome, String> {
    let hash = TxHash::normalized(tx_hash_raw);
    if !is_plausible_tx_hash(hash.as_str()) {
        return Err("tx hash must be 64 hex characters".to_string());
    }

    // Serve cached outcomes and ongoing claims without spending caller quota.
    match state::get_deposit(&hash) {
        Some(SeenState::Pending { since_nanos, .. }) => {
            if now_nanos.saturating_sub(since_nanos) < CLAIM_STALE_NANOS {
                return Ok(ProcessOutcome::Pending);
            }
            if state::get_deposit_mint_phase(&hash).is_none() {
                return Err(
                    "legacy pending deposit has unresolved mint history; governance review required"
                        .to_string(),
                );
            }
        }
        Some(done) => return Ok(outcome_from_state(done)),
        None => {}
    }

    // Check global capacity first so a busy system doesn't spend caller quota.
    if !state::try_begin_verification(MAX_CONCURRENT_VERIFICATIONS) {
        return Ok(ProcessOutcome::Pending);
    }
    let _verify_guard = VerifyGuard;
    if !admit_verification() {
        return Ok(ProcessOutcome::Pending);
    }

    // Claim only after admission. There is no await between the state read
    // above and this claim, and denied calls leave stale claims untouched.
    let created_at_time = match state::claim_deposit(&hash, now_nanos, CLAIM_STALE_NANOS) {
        ClaimResult::AlreadyDone(s) => return Ok(outcome_from_state(s)),
        ClaimResult::InProgress => return Ok(ProcessOutcome::Pending),
        ClaimResult::LegacyUnresolved => {
            return Err(
                "legacy pending deposit has unresolved mint history; governance review required"
                    .to_string(),
            )
        }
        ClaimResult::Claimed { created_at_time } => created_at_time,
    };
    let fresh_claim = created_at_time == now_nanos;
    let mint_phase = state::get_deposit_mint_phase(&hash).ok_or_else(|| {
        "deposit mint phase missing after claim; governance review required".to_string()
    })?;
    let bound_intent = match mint_phase {
        DepositMintPhase::Verifying => None,
        DepositMintPhase::Bound(intent) => Some(intent),
    };
    let mint_already_bound = bound_intent.is_some();

    let release_if_unbound = || {
        if !mint_already_bound {
            state::release_deposit(&hash);
        }
    };

    // Verify (await). On RPC error, leave the claim Pending so a retry reuses
    // created_at_time, and surface the error.
    let outcome = match rippled.deposit_tx(hash.as_str()).await {
        Ok(o) => o,
        Err(e) => return Err(format!("deposit verification failed: {e}")),
    };

    // A verification can outlive its claim. Check ownership before applying
    // the decision or releasing a claim, with no await before those writes.
    match state::get_deposit(&hash) {
        Some(ref seen) if owns_claim(seen, now_nanos, created_at_time) => {}
        Some(seen) => return Ok(outcome_from_state(seen)),
        None => return Ok(ProcessOutcome::Pending),
    }

    let decision = decide_deposit(
        custody_address,
        |t| state::with_registry(|r| r.lookup(t)),
        cfg.min_deposit_drops,
        outcome,
    );

    match decision {
        DepositDecision::Pending => {
            release_if_unbound();
            Ok(ProcessOutcome::Pending)
        }
        DepositDecision::Reject { reason } => {
            if mint_already_bound {
                return Ok(ProcessOutcome::Pending);
            }
            state::finish_deposit(&hash, SeenState::Rejected);
            Ok(ProcessOutcome::Rejected { reason })
        }
        DepositDecision::Quarantine {
            drops,
            tag,
            source,
            reason,
        } => {
            if mint_already_bound {
                return Ok(ProcessOutcome::Pending);
            }
            Ok(quarantine(&hash, drops, tag, source, reason))
        }
        DepositDecision::Credit {
            account,
            drops,
            tag,
        } => {
            let candidate = DepositMintIntent {
                ledger_id: cfg.ledger_id,
                account,
                drops,
                memo: deposit_memo(&hash),
                created_at_time,
                tag,
            };
            let intent = match bound_intent {
                Some(bound) if bound != candidate => return Ok(ProcessOutcome::Pending),
                Some(bound) => bound,
                None => candidate,
            };

            // A bound deposit may already have minted without a reply. Keep its
            // original claim pending if either mint cap denies admission.
            if intent.drops > cfg.max_mint_per_tx_drops {
                if mint_already_bound {
                    return Ok(ProcessOutcome::Pending);
                }
                return Ok(quarantine(
                    &hash,
                    intent.drops,
                    Some(intent.tag),
                    None, // recovery here is attribute-and-mint to the known account
                    format!(
                        "exceeds per-tx mint cap ({} > {})",
                        intent.drops,
                        cfg.max_mint_per_tx_drops
                    ),
                ));
            }
            // Re-check halt right before the commit (it may have flipped during the
            // verify await).
            if state::is_halted() {
                release_if_unbound();
                return Ok(ProcessOutcome::Pending);
            }
            // Reserve the rolling-window budget SYNCHRONOUSLY before the mint so
            // concurrent in-flight mints cannot collectively exceed the cap.
            let Some(reservation) = state::try_reserve_window(
                now_nanos,
                intent.drops,
                cfg.mint_window_secs,
                cfg.max_mint_per_window_drops,
            ) else {
                if mint_already_bound {
                    return Ok(ProcessOutcome::Pending);
                }
                return Ok(quarantine(
                    &hash,
                    intent.drops,
                    Some(intent.tag),
                    None,
                    "exceeds per-window mint cap".to_string(),
                ));
            };
            if !mint_already_bound && !state::bind_deposit_mint(&hash, intent.clone()) {
                state::release_window(reservation);
                return Ok(ProcessOutcome::Pending);
            }
            // Idempotent mint.
            match ledger
                .mint(
                    intent.account,
                    intent.drops,
                    intent.memo,
                    intent.created_at_time,
                )
                .await
            {
                Ok(block) => {
                    // A mint receipt can settle the still-Pending deposit even if
                    // another attempt reclaimed it using the same ledger identity.
                    // Only one callback records the event and keeps its reservation.
                    if state::finish_deposit_if_pending(
                        &hash,
                        SeenState::Minted {
                            drops: intent.drops,
                            block,
                            tag: intent.tag,
                        },
                    ) {
                        state::append_event(Event::DepositMinted {
                            tx_hash: hash.0.clone(),
                            tag: intent.tag,
                            drops: intent.drops,
                            block,
                        });
                        Ok(ProcessOutcome::Minted {
                            block,
                            drops: intent.drops,
                        })
                    } else {
                        state::release_window(reservation);
                        match state::get_deposit(&hash) {
                            Some(SeenState::Minted { drops, block, .. }) => {
                                Ok(ProcessOutcome::Minted { block, drops })
                            }
                            _ => Ok(ProcessOutcome::Minted {
                                block,
                                drops: intent.drops,
                            }),
                        }
                    }
                }
                Err(LedgerError::TimestampOutOfWindow) => {
                    state::release_window(reservation);
                    match state::get_deposit(&hash) {
                        Some(ref seen) if owns_claim(seen, now_nanos, created_at_time) => {
                            // The rejection establishes only this call's outcome.
                            // A reclaimed claim may have an earlier accepted mint.
                            if !fresh_claim {
                                return Err(
                                    "mint timestamp rejected; prior mint unresolved, governance review required"
                                        .to_string(),
                                );
                            }
                            Ok(quarantine(
                                &hash,
                                intent.drops,
                                Some(intent.tag),
                                None,
                                "initial mint timestamp rejected by ledger; held for governance review"
                                    .to_string(),
                            ))
                        }
                        Some(seen) => Ok(outcome_from_state(seen)),
                        None => Ok(ProcessOutcome::Pending),
                    }
                }
                Err(e) => {
                    // Transient: release the reservation, leave the claim Pending
                    // (created_at_time preserved) so a retry dedups. Do NOT finish.
                    state::release_window(reservation);
                    Err(format!("mint failed: {e:?}"))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use candid::Principal;

    const CUSTODY: &str = "rCustodyAddressAAAAAAAAAAAAAAAAAAAA";

    fn account(n: u8) -> StorableAccount {
        StorableAccount::new(Principal::from_slice(&[n; 10]), None)
    }

    /// A validated, successful Payment to custody with a given delivered amount,
    /// tag, type. Helper to keep each test focused on one trap.
    fn vtx(
        delivered: DeliveredAmount,
        tag: Option<u32>,
        destination: Option<&str>,
        ttype: &str,
        succeeded: bool,
    ) -> XrpTxOutcome {
        XrpTxOutcome::Validated(ValidatedTx {
            ledger_index: 9_000_000,
            succeeded,
            engine_result: if succeeded {
                "tesSUCCESS"
            } else {
                "tecPATH_DRY"
            }
            .to_string(),
            transaction_type: ttype.to_string(),
            source: Some("rSenderAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string()),
            destination: destination.map(String::from),
            destination_tag: tag,
            delivered,
        })
    }

    fn lookup(tag: u32) -> Option<StorableAccount> {
        // Tag 5 is registered to account 5; nothing else.
        if tag == 5 {
            Some(account(5))
        } else {
            None
        }
    }

    #[test]
    fn pending_when_unvalidated() {
        assert_eq!(
            decide_deposit(CUSTODY, lookup, 0, XrpTxOutcome::Pending),
            DepositDecision::Pending
        );
    }

    #[test]
    fn credits_delivered_amount_to_registered_tag() {
        let tx = vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(5),
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert_eq!(
            decide_deposit(CUSTODY, lookup, 100_000, tx),
            DepositDecision::Credit {
                account: account(5),
                drops: 2_000_000,
                tag: 5
            }
        );
    }

    #[test]
    fn partial_payment_credits_only_delivered() {
        // The trap: Amount would have been huge, but only 1 drop was delivered.
        // (Amount isn't even available to this function — delivered is all we see.)
        let tx = vtx(
            DeliveredAmount::Drops(1),
            Some(5),
            Some(CUSTODY),
            "Payment",
            true,
        );
        // 1 drop < min, so it quarantines rather than crediting — but crucially it
        // never credits a large Amount.
        assert_eq!(
            decide_deposit(CUSTODY, lookup, 100_000, tx),
            DepositDecision::Quarantine {
                drops: 1,
                tag: Some(5),
                source: Some("rSenderAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string()),
                reason: "below minimum deposit (1 < 100000)".to_string()
            }
        );
    }

    #[test]
    fn rejects_failed_tx() {
        let tx = vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(5),
            Some(CUSTODY),
            "Payment",
            false,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, tx),
            DepositDecision::Reject { .. }
        ));
    }

    #[test]
    fn rejects_non_payment() {
        let tx = vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(5),
            Some(CUSTODY),
            "AccountSet",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, tx),
            DepositDecision::Reject { .. }
        ));
    }

    #[test]
    fn rejects_wrong_destination() {
        let tx = vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(5),
            Some("rSomeoneElse"),
            "Payment",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, tx),
            DepositDecision::Reject { .. }
        ));
        // Also reject when destination is absent entirely.
        let none = vtx(DeliveredAmount::Drops(1), Some(5), None, "Payment", true);
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, none),
            DepositDecision::Reject { .. }
        ));
    }

    #[test]
    fn rejects_issued_currency_and_absent_delivered() {
        let iou = vtx(
            DeliveredAmount::IssuedCurrency,
            Some(5),
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, iou),
            DepositDecision::Reject { .. }
        ));
        let absent = vtx(
            DeliveredAmount::Absent,
            Some(5),
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, absent),
            DepositDecision::Reject { .. }
        ));
    }

    #[test]
    fn quarantines_unavailable_delivered() {
        let tx = vtx(
            DeliveredAmount::Unavailable,
            Some(5),
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert_eq!(
            decide_deposit(CUSTODY, lookup, 0, tx),
            DepositDecision::Quarantine {
                drops: 0,
                tag: Some(5),
                source: Some("rSenderAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string()),
                reason: "delivered_amount unavailable".to_string()
            }
        );
    }

    #[test]
    fn quarantines_missing_zero_and_unknown_tag() {
        let missing = vtx(
            DeliveredAmount::Drops(2_000_000),
            None,
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, missing),
            DepositDecision::Quarantine {
                drops: 2_000_000,
                ..
            }
        ));
        let zero = vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(0),
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, zero),
            DepositDecision::Quarantine { .. }
        ));
        let unknown = vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(999),
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 0, unknown),
            DepositDecision::Quarantine {
                drops: 2_000_000,
                ..
            }
        ));
    }

    #[test]
    fn quarantines_below_minimum() {
        let tx = vtx(
            DeliveredAmount::Drops(50_000),
            Some(5),
            Some(CUSTODY),
            "Payment",
            true,
        );
        assert!(matches!(
            decide_deposit(CUSTODY, lookup, 100_000, tx),
            DepositDecision::Quarantine { drops: 50_000, .. }
        ));
    }

    // ── async driver tests (exactly-once, idempotent mint, quarantine, caps) ──

    use crate::clients::fakes::{FakeLedger, FakeRippled};
    use crate::state::{self, Config};

    /// Minimal executor: the fakes resolve immediately, so this returns promptly.
    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        fn raw() -> RawWaker {
            fn no_op(_: *const ()) {}
            fn clone(_: *const ()) -> RawWaker {
                raw()
            }
            RawWaker::new(
                std::ptr::null(),
                &RawWakerVTable::new(clone, no_op, no_op, no_op),
            )
        }
        let waker = unsafe { Waker::from_raw(raw()) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(fut);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    /// A 64-hex tx hash unique per `seed` so tests don't collide in shared state.
    fn hash64(seed: u8) -> String {
        let c = char::from_digit((seed % 16) as u32, 16).unwrap();
        std::iter::repeat_n(c, 64).collect()
    }

    fn test_cfg() -> Config {
        Config::default() // min_deposit 100_000; per-tx cap 1e12; window cap 5e12
    }

    /// Register a fresh account in the global registry and return (account, tag).
    fn register(owner: u8) -> (StorableAccount, u32) {
        let acct = StorableAccount::new(Principal::from_slice(&[owner; 12]), None);
        let tag = state::with_registry_mut(|r| r.assign_tag(acct.clone(), 10_000)).unwrap();
        (acct, tag)
    }

    #[test]
    fn driver_mints_a_valid_deposit_once() {
        let (_acct, tag) = register(40);
        let h = hash64(1);
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let ledger = FakeLedger::default();
        let out = block_on(process_notify(
            &rippled,
            &ledger,
            &h,
            1_000,
            CUSTODY,
            &test_cfg(),
        ))
        .unwrap();
        assert!(matches!(
            out,
            ProcessOutcome::Minted {
                drops: 2_000_000,
                ..
            }
        ));
        assert_eq!(ledger.supply(), 2_000_000);
        assert_eq!(ledger.mint_count(), 1);
        assert!(matches!(
            state::get_deposit(&TxHash::normalized(&h)),
            Some(SeenState::Minted {
                drops: 2_000_000,
                ..
            })
        ));
    }

    #[test]
    fn driver_double_notify_mints_once() {
        let (_acct, tag) = register(41);
        let h = hash64(2);
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let ledger = FakeLedger::default();
        let cfg = test_cfg();
        let first = block_on(process_notify(&rippled, &ledger, &h, 1_000, CUSTODY, &cfg)).unwrap();
        assert!(matches!(first, ProcessOutcome::Minted { .. }));
        // Re-notify: the seen-set returns the prior outcome; no second mint.
        let second = block_on(process_notify(&rippled, &ledger, &h, 2_000, CUSTODY, &cfg)).unwrap();
        assert!(matches!(second, ProcessOutcome::Minted { .. }));
        assert_eq!(ledger.mint_count(), 1, "no second mint on re-notify");
        assert_eq!(ledger.supply(), 2_000_000);
    }

    #[test]
    fn driver_mint_failure_is_retryable_without_double_mint() {
        let (_acct, tag) = register(42);
        let h = hash64(3);
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let ledger = FakeLedger::default();
        ledger.fail_next_mint();
        let cfg = test_cfg();
        // First attempt: mint fails -> Err, claim stays Pending, nothing minted.
        let err = block_on(process_notify(&rippled, &ledger, &h, 1_000, CUSTODY, &cfg));
        assert!(err.is_err());
        assert_eq!(ledger.supply(), 0);
        assert!(matches!(
            state::get_deposit(&TxHash::normalized(&h)),
            Some(SeenState::Pending { .. })
        ));
        // Immediate retry sees a fresh Pending -> InProgress (don't double-fire).
        let busy = block_on(process_notify(&rippled, &ledger, &h, 1_001, CUSTODY, &cfg)).unwrap();
        assert_eq!(busy, ProcessOutcome::Pending);
        // After the claim goes stale, a retry reclaims and mints exactly once.
        let later = 1_000 + CLAIM_STALE_NANOS + 1;
        let ok = block_on(process_notify(&rippled, &ledger, &h, later, CUSTODY, &cfg)).unwrap();
        assert!(matches!(ok, ProcessOutcome::Minted { .. }));
        assert_eq!(
            ledger.supply(),
            2_000_000,
            "minted exactly once across the retry"
        );
    }

    #[derive(Default)]
    struct LostReplyLedger {
        inner: FakeLedger,
        timestamps: std::cell::RefCell<Vec<u64>>,
    }

    impl LedgerClient for LostReplyLedger {
        async fn mint(
            &self,
            to: StorableAccount,
            drops: Drops,
            mut memo: Vec<u8>,
            created_at_time: u64,
        ) -> Result<u64, LedgerError> {
            self.timestamps.borrow_mut().push(created_at_time);
            let first = self.inner.mint_count() == 0;
            // FakeLedger keys on memo alone. Include the timestamp in that
            // key to simulate the ICRC ledger's distinct transfer requests.
            memo.extend_from_slice(&created_at_time.to_be_bytes());
            let block = self.inner.mint(to, drops, memo, created_at_time).await?;
            if first {
                Err(LedgerError::Transfer("simulated lost mint reply".into()))
            } else {
                Ok(block)
            }
        }

        async fn burn_from(
            &self,
            _: StorableAccount,
            _: Drops,
            _: Vec<u8>,
            _: u64,
        ) -> Result<u64, LedgerError> {
            unreachable!("deposit recovery only mints")
        }

        async fn total_supply(&self) -> Result<Drops, LedgerError> {
            Ok(self.inner.supply())
        }
    }

    #[test]
    fn driver_idempotent_mint_backstops_a_lost_finish() {
        state::reset_for_test();
        let (_, tag) = register(43);
        let h = hash64(4);
        let txh = TxHash::normalized(&h);
        let cfg = test_cfg();
        let ledger = LostReplyLedger::default();
        let original = 1_000;
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let first = block_on(process_notify(&rippled, &ledger, &h, original, CUSTODY, &cfg));
        assert!(first.unwrap_err().contains("simulated lost mint reply"));
        assert_eq!(ledger.inner.supply(), 2_000_000);
        assert_eq!(state::event_count(), 0);

        let first_retry = original + CLAIM_STALE_NANOS + 1;
        let unavailable = FakeRippled::with_deposit_tx(XrpTxOutcome::Pending);
        let pending = block_on(process_notify(
            &unavailable,
            &ledger,
            &h,
            first_retry,
            CUSTODY,
            &cfg,
        ))
        .unwrap();
        assert_eq!(pending, ProcessOutcome::Pending);
        let retained = state::get_deposit(&txh);
        assert_eq!(ledger.inner.mint_count(), 1);

        let later = first_retry + CLAIM_STALE_NANOS + 1;
        let out = block_on(process_notify(&rippled, &ledger, &h, later, CUSTODY, &cfg)).unwrap();
        assert_eq!(
            ledger.timestamps.borrow().as_slice(),
            [original, original],
            "claim after pending retry: {retained:?}, final supply: {}",
            ledger.inner.supply(),
        );
        assert_eq!(
            retained,
            Some(SeenState::Pending {
                since_nanos: first_retry,
                created_at_time: original,
            })
        );
        assert!(matches!(
            out,
            ProcessOutcome::Minted {
                block: 1,
                drops: 2_000_000
            }
        ));
        assert_eq!(ledger.inner.supply(), 2_000_000);
        assert_eq!(state::event_count(), 1);
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct MintRequest {
        account: StorableAccount,
        drops: Drops,
        memo: Vec<u8>,
        created_at_time: u64,
    }

    // The first mint commits in the fake, but its receipt is lost. A repeat
    // can return that receipt only for an identical request. Changed requests
    // are recorded at the driver boundary and never applied by this fixture.
    #[derive(Default)]
    struct RetryEvidenceLedger {
        inner: FakeLedger,
        requests: std::cell::RefCell<Vec<MintRequest>>,
        first_block: std::cell::Cell<Option<u64>>,
    }

    impl LedgerClient for RetryEvidenceLedger {
        async fn mint(
            &self,
            account: StorableAccount,
            drops: Drops,
            memo: Vec<u8>,
            created_at_time: u64,
        ) -> Result<u64, LedgerError> {
            let request = MintRequest {
                account,
                drops,
                memo,
                created_at_time,
            };
            let original = self.requests.borrow().first().cloned();
            self.requests.borrow_mut().push(request.clone());
            match original {
                Some(original) if original == request => Ok(self.first_block.get().unwrap()),
                Some(_) => Err(LedgerError::Transfer(
                    "fixture rejected a changed mint request".into(),
                )),
                None => {
                    let block = self
                        .inner
                        .mint(
                            request.account,
                            request.drops,
                            request.memo,
                            request.created_at_time,
                        )
                        .await?;
                    self.first_block.set(Some(block));
                    Err(LedgerError::Call(
                        "fixture lost the first mint receipt".into(),
                    ))
                }
            }
        }

        async fn burn_from(
            &self,
            _: StorableAccount,
            _: Drops,
            _: Vec<u8>,
            _: u64,
        ) -> Result<u64, LedgerError> {
            unreachable!("the evidence fixture observes mint requests only")
        }

        async fn total_supply(&self) -> Result<Drops, LedgerError> {
            Ok(self.inner.supply())
        }
    }

    #[test]
    fn driver_xrp37_changed_mint_inputs_stay_pending_until_original_request_replays() {
        let hash = hash64(4);
        let txh = TxHash::normalized(&hash);
        let first_time = 1_000;
        let retry_time = first_time + CLAIM_STALE_NANOS;
        let original_drops = 2_000_000;
        let cfg = test_cfg();

        for (case, change_amount, change_tag, change_ledger) in [
            ("unchanged control", false, false, false),
            ("changed amount", true, false, false),
            ("changed tag", false, true, false),
            ("changed ledger", false, false, true),
        ] {
            state::reset_for_test();
            let events_before = state::event_count();
            let (account, tag) = register(53);
            let (other, other_tag) = register(54);
            let ledger = RetryEvidenceLedger::default();
            let evidence = |drops, tag| {
                FakeRippled::with_deposit_tx(vtx(
                    DeliveredAmount::Drops(drops),
                    Some(tag),
                    Some(CUSTODY),
                    "Payment",
                    true,
                ))
            };
            let original = evidence(original_drops, tag);
            let first = block_on(process_notify(
                &original, &ledger, &hash, first_time, CUSTODY, &cfg,
            ));
            assert!(first
                .unwrap_err()
                .contains("fixture lost the first mint receipt"));
            assert_eq!(ledger.inner.supply(), original_drops);
            assert_eq!(state::event_count(), events_before);
            assert_eq!(
                state::get_deposit_mint_phase(&txh),
                Some(DepositMintPhase::Bound(DepositMintIntent {
                    ledger_id: cfg.ledger_id,
                    account: account.clone(),
                    drops: original_drops,
                    memo: deposit_memo(&txh),
                    created_at_time: first_time,
                    tag,
                })),
                "{case}"
            );

            // Inject the post-verifier output. Changed facts for one finalized
            // payment are synthetic here, outside consistent XRPL evidence.
            let drops = original_drops + u128::from(change_amount);
            let retry_tag = if change_tag { other_tag } else { tag };
            let retry_evidence = evidence(drops, retry_tag);
            let mut retry_cfg = cfg.clone();
            if change_ledger {
                retry_cfg.ledger_id = Principal::from_slice(&[99; 10]);
            }
            let retry = block_on(process_notify(
                &retry_evidence,
                &ledger,
                &hash,
                retry_time,
                CUSTODY,
                &retry_cfg,
            ));

            if change_amount || change_tag || change_ledger {
                assert_eq!(retry.unwrap(), ProcessOutcome::Pending, "{case}");
                assert_eq!(state::event_count(), events_before, "{case}");
                assert_eq!(
                    state::get_deposit(&txh),
                    Some(SeenState::Pending {
                        since_nanos: retry_time,
                        created_at_time: first_time,
                    }),
                    "{case}"
                );

                let later = retry_time + CLAIM_STALE_NANOS;
                assert_eq!(
                    block_on(process_notify(
                        &original, &ledger, &hash, later, CUSTODY, &cfg,
                    ))
                    .unwrap(),
                    ProcessOutcome::Minted {
                        block: 1,
                        drops: original_drops,
                    },
                    "{case}"
                );
                assert_eq!(state::event_count(), events_before + 1, "{case}");
            } else {
                assert_eq!(
                    retry.unwrap(),
                    ProcessOutcome::Minted {
                        block: 1,
                        drops: original_drops
                    }
                );
                assert_eq!(state::event_count(), events_before + 1, "{case}");
            }

            let requests = ledger.requests.borrow();
            assert_eq!(requests.len(), 2, "{case}");
            assert_eq!(requests[0].account, account, "{case}");
            assert_eq!(requests[1].account, account, "{case}");
            assert_eq!(requests[0].drops, original_drops, "{case}");
            assert_eq!(requests[1].drops, original_drops, "{case}");
            assert_eq!(requests[1].memo, requests[0].memo, "{case}");
            assert_eq!(requests[0].created_at_time, first_time, "{case}");
            assert_eq!(requests[1].created_at_time, first_time, "{case}");
            assert_eq!(ledger.inner.mint_count(), 1, "{case}");
            assert_eq!(ledger.inner.supply(), original_drops, "{case}");
            assert_eq!(state::tallies().derived_supply(), original_drops, "{case}");
            assert!(state::get_deposit_mint_phase(&txh).is_none(), "{case}");
            let _ = other;
        }
    }

    #[test]
    fn driver_xrp37_changed_terminal_evidence_cannot_override_unresolved_mint() {
        let hash = hash64(4);
        let txh = TxHash::normalized(&hash);
        let first_time = 1_000;
        let retry_time = first_time + CLAIM_STALE_NANOS;
        let drops = 2_000_000;
        let cfg = test_cfg();

        for quarantine in [true, false] {
            state::reset_for_test();
            let events_before = state::event_count();
            let (_, tag) = register(53);
            let ledger = RetryEvidenceLedger::default();
            let original = FakeRippled::with_deposit_tx(vtx(
                DeliveredAmount::Drops(drops),
                Some(tag),
                Some(CUSTODY),
                "Payment",
                true,
            ));
            let first = block_on(process_notify(
                &original, &ledger, &hash, first_time, CUSTODY, &cfg,
            ));
            assert!(first
                .unwrap_err()
                .contains("fixture lost the first mint receipt"));
            assert_eq!(ledger.inner.supply(), drops);
            assert_eq!(state::event_count(), events_before);

            let (tag, destination) = if quarantine {
                (None, CUSTODY)
            } else {
                (Some(tag), "rDifferentSyntheticDestination")
            };
            let changed = FakeRippled::with_deposit_tx(vtx(
                DeliveredAmount::Drops(drops),
                tag,
                Some(destination),
                "Payment",
                true,
            ));
            let outcome = block_on(process_notify(
                &changed, &ledger, &hash, retry_time, CUSTODY, &cfg,
            ))
            .unwrap();

            assert_eq!(outcome, ProcessOutcome::Pending);
            assert_eq!(
                state::get_deposit(&txh),
                Some(SeenState::Pending {
                    since_nanos: retry_time,
                    created_at_time: first_time,
                })
            );
            assert!(state::get_quarantine(&txh).is_none());
            assert_eq!(state::tallies().quarantined, 0);
            assert_eq!(ledger.requests.borrow().len(), 1);
            assert_eq!(state::event_count(), events_before);

            let later = retry_time + CLAIM_STALE_NANOS;
            assert_eq!(
                block_on(process_notify(
                    &original, &ledger, &hash, later, CUSTODY, &cfg,
                ))
                .unwrap(),
                ProcessOutcome::Minted { block: 1, drops }
            );
            assert_eq!(ledger.requests.borrow().len(), 2);
            assert_eq!(ledger.inner.supply(), drops);
            assert_eq!(state::tallies().derived_supply(), drops);
            assert_eq!(state::event_count(), events_before + 1);
            assert!(state::get_deposit_mint_phase(&txh).is_none());
        }
    }

    #[test]
    fn driver_xrp37_legacy_pending_without_mint_phase_stays_held() {
        use std::cell::Cell;

        state::reset_for_test();
        let hash = hash64(15);
        let txh = TxHash::normalized(&hash);
        let original = 1_000;
        state::finish_deposit(
            &txh,
            SeenState::Pending {
                since_nanos: original,
                created_at_time: original,
            },
        );
        let rippled = FakeRippled::with_deposit_tx(XrpTxOutcome::Pending);
        let ledger = FakeLedger::default();
        let admitted = Cell::new(false);
        let result = block_on(process_notify_with_admission(
            &rippled,
            &ledger,
            &hash,
            original + CLAIM_STALE_NANOS,
            CUSTODY,
            &test_cfg(),
            || {
                admitted.set(true);
                true
            },
        ));

        assert!(matches!(
            result,
            Err(message) if message.contains("legacy pending deposit has unresolved mint history")
        ));
        assert!(!admitted.get());
        assert_eq!(ledger.mint_count(), 0);
        assert_eq!(
            state::get_deposit(&txh),
            Some(SeenState::Pending {
                since_nanos: original,
                created_at_time: original,
            })
        );
        assert!(state::get_deposit_mint_phase(&txh).is_none());
        assert!(state::get_quarantine(&txh).is_none());
    }

    #[test]
    fn driver_late_pending_verification_cannot_release_newer_claim() {
        use crate::xrpl::rpc::{XrpAccountInfo, XrpTxStatus};
        use std::cell::RefCell;
        use std::future::{poll_fn, Future};
        use std::task::{Context, Poll, Waker};

        #[derive(Default)]
        struct DeferredLookup {
            reply: RefCell<Option<XrpTxOutcome>>,
        }

        impl RippledClient for DeferredLookup {
            async fn deposit_tx(&self, _: &str) -> Result<XrpTxOutcome, String> {
                poll_fn(|_| match self.reply.borrow_mut().take() {
                    Some(outcome) => Poll::Ready(Ok(outcome)),
                    None => Poll::Pending,
                })
                .await
            }

            async fn tx_status(&self, _: &str) -> Result<XrpTxStatus, String> {
                unreachable!()
            }

            async fn account_info(&self, _: &str) -> Result<XrpAccountInfo, String> {
                unreachable!()
            }

            async fn reserve_base(&self) -> Result<Drops, String> {
                unreachable!()
            }

            async fn submit(&self, _: &str) -> Result<String, String> {
                unreachable!()
            }
        }

        state::reset_for_test();
        let (_, tag) = register(47);
        let hash = hash64(11);
        let txh = TxHash::normalized(&hash);
        let cfg = test_cfg();
        let ledger = FakeLedger::default();
        let original = 1_000;
        let reclaimed = original + CLAIM_STALE_NANOS + 1;
        let first_rpc = DeferredLookup::default();
        let retry_rpc = DeferredLookup::default();
        let mut first = std::pin::pin!(process_notify(
            &first_rpc, &ledger, &hash, original, CUSTODY, &cfg
        ));
        let mut retry = std::pin::pin!(process_notify(
            &retry_rpc, &ledger, &hash, reclaimed, CUSTODY, &cfg
        ));
        let mut cx = Context::from_waker(Waker::noop());

        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        let newer = Some(SeenState::Pending {
            since_nanos: reclaimed,
            created_at_time: original,
        });
        assert_eq!(state::get_deposit(&txh), newer);

        *first_rpc.reply.borrow_mut() = Some(XrpTxOutcome::Pending);
        assert_eq!(
            first.as_mut().poll(&mut cx),
            Poll::Ready(Ok(ProcessOutcome::Pending))
        );
        assert_eq!(
            state::get_deposit(&txh),
            newer,
            "the old reply released the newer claim"
        );
        assert_eq!(ledger.mint_count(), 0);

        *retry_rpc.reply.borrow_mut() = Some(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        assert!(matches!(
            retry.as_mut().poll(&mut cx),
            Poll::Ready(Ok(ProcessOutcome::Minted { drops: 2_000_000, .. }))
        ));
        assert_eq!(ledger.mint_count(), 1);
    }

    #[test]
    fn driver_quarantines_unknown_tag() {
        let h = hash64(5);
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(987_654),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let ledger = FakeLedger::default();
        let out = block_on(process_notify(
            &rippled,
            &ledger,
            &h,
            1_000,
            CUSTODY,
            &test_cfg(),
        ))
        .unwrap();
        assert!(matches!(out, ProcessOutcome::Quarantined { .. }));
        assert_eq!(ledger.mint_count(), 0);
        assert!(state::get_quarantine(&TxHash::normalized(&h)).is_some());
    }

    #[test]
    fn driver_rejects_wrong_destination() {
        let (_a, tag) = register(44);
        let h = hash64(6);
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some("rNotOurCustody"),
            "Payment",
            true,
        ));
        let ledger = FakeLedger::default();
        let out = block_on(process_notify(
            &rippled,
            &ledger,
            &h,
            1_000,
            CUSTODY,
            &test_cfg(),
        ))
        .unwrap();
        assert!(matches!(out, ProcessOutcome::Rejected { .. }));
        assert_eq!(ledger.mint_count(), 0);
    }

    #[test]
    fn driver_pending_releases_claim_for_retry() {
        let h = hash64(7);
        let rippled = FakeRippled::with_deposit_tx(XrpTxOutcome::Pending);
        let ledger = FakeLedger::default();
        let out = block_on(process_notify(
            &rippled,
            &ledger,
            &h,
            1_000,
            CUSTODY,
            &test_cfg(),
        ))
        .unwrap();
        assert_eq!(out, ProcessOutcome::Pending);
        // Claim released so a later notify re-verifies cleanly.
        assert!(state::get_deposit(&TxHash::normalized(&h)).is_none());
    }

    #[test]
    fn notify_rate_limit_bounds_reads_and_keeps_other_callers_and_retries_available() {
        use crate::guard::deposit_rate::{admit, READS_PER_WINDOW, WINDOW_NANOS};
        use crate::xrpl::rpc::{XrpAccountInfo, XrpTxStatus};
        use std::cell::Cell;

        #[derive(Default)]
        struct CountReads(Cell<u32>);

        impl RippledClient for CountReads {
            async fn deposit_tx(&self, _: &str) -> Result<XrpTxOutcome, String> {
                self.0.set(self.0.get() + 1);
                Ok(XrpTxOutcome::Pending)
            }
            async fn tx_status(&self, _: &str) -> Result<XrpTxStatus, String> {
                unreachable!()
            }
            async fn account_info(&self, _: &str) -> Result<XrpAccountInfo, String> {
                unreachable!()
            }
            async fn reserve_base(&self) -> Result<Drops, String> {
                unreachable!()
            }
            async fn submit(&self, _: &str) -> Result<String, String> {
                unreachable!()
            }
        }

        state::reset_for_test();
        let rippled = CountReads::default();
        let ledger = FakeLedger::default();
        let cfg = test_cfg();
        let first = Principal::from_slice(&[11]);
        let second = Principal::from_slice(&[12]);
        let hash = hash64(1);
        let stale = TxHash::normalized(&hash64(2));
        let done = TxHash::normalized(&hash64(3));
        let now = CLAIM_STALE_NANOS + 10;
        state::claim_deposit(&stale, 1, CLAIM_STALE_NANOS);
        let stale_claim = state::get_deposit(&stale);
        state::finish_deposit(
            &done,
            SeenState::Minted {
                drops: 42,
                block: 7,
                tag: 1,
            },
        );

        let notify = |caller, hash: &str, at| {
            block_on(process_notify_with_admission(
                &rippled,
                &ledger,
                hash,
                at,
                CUSTODY,
                &cfg,
                || admit(caller, at),
            ))
            .unwrap()
        };

        for _ in 0..READS_PER_WINDOW {
            assert_eq!(notify(first, &hash, now), ProcessOutcome::Pending);
        }
        assert_eq!(rippled.0.get(), u32::from(READS_PER_WINDOW));
        assert_eq!(
            notify(first, stale.as_str(), now + 1),
            ProcessOutcome::Pending
        );
        assert_eq!(state::get_deposit(&stale), stale_claim);
        assert_eq!(
            notify(first, &hash, now + WINDOW_NANOS - 1),
            ProcessOutcome::Pending
        );
        assert_eq!(state::get_deposit(&TxHash::normalized(&hash)), None);
        assert_eq!(
            notify(first, done.as_str(), now + WINDOW_NANOS - 1),
            ProcessOutcome::Minted {
                drops: 42,
                block: 7
            }
        );
        assert_eq!(rippled.0.get(), u32::from(READS_PER_WINDOW));

        assert_eq!(
            notify(second, &hash, now + WINDOW_NANOS - 1),
            ProcessOutcome::Pending
        );
        assert_eq!(rippled.0.get(), u32::from(READS_PER_WINDOW) + 1);
        assert_eq!(
            notify(first, &hash, now + WINDOW_NANOS),
            ProcessOutcome::Pending
        );
        assert_eq!(rippled.0.get(), u32::from(READS_PER_WINDOW) + 2);
        assert_eq!(state::runtime().verifications_in_flight, 0);
    }

    #[test]
    fn notify_global_verification_cap_defers_before_caller_admission() {
        state::reset_for_test();
        for _ in 0..MAX_CONCURRENT_VERIFICATIONS {
            assert!(state::try_begin_verification(MAX_CONCURRENT_VERIFICATIONS));
        }
        let hash = hash64(1);
        assert_eq!(
            block_on(process_notify_with_admission(
                &FakeRippled::default(),
                &FakeLedger::default(),
                &hash,
                1,
                CUSTODY,
                &test_cfg(),
                || panic!("global cap must defer before spending caller quota"),
            ))
            .unwrap(),
            ProcessOutcome::Pending
        );
        assert_eq!(state::get_deposit(&TxHash::normalized(&hash)), None);
        assert_eq!(
            state::runtime().verifications_in_flight,
            MAX_CONCURRENT_VERIFICATIONS
        );
        state::reset_for_test();
    }

    #[test]
    fn driver_per_tx_cap_quarantines() {
        let (_a, tag) = register(45);
        let h = hash64(8);
        let mut cfg = test_cfg();
        cfg.max_mint_per_tx_drops = 1_000; // tiny cap
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let ledger = FakeLedger::default();
        let out = block_on(process_notify(&rippled, &ledger, &h, 1_000, CUSTODY, &cfg)).unwrap();
        assert!(matches!(out, ProcessOutcome::Quarantined { .. }));
        assert_eq!(
            ledger.mint_count(),
            0,
            "over-cap deposits are not auto-minted"
        );
    }

    #[test]
    fn driver_window_cap_denies_reclaim_without_quarantining_uncertain_mint() {
        state::reset_for_test();
        let (_, tag) = register(50);
        let uncertain = hash64(4);
        let filler = hash64(5);
        let fresh = hash64(6);
        let txh = TxHash::normalized(&uncertain);
        let drops = 2_000_000;
        let mut cfg = test_cfg();
        cfg.max_mint_per_window_drops = drops;
        let ledger = LostReplyLedger::default();
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(drops),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let notify =
            |hash, now| block_on(process_notify(&rippled, &ledger, hash, now, CUSTODY, &cfg));
        let original = 1_000;
        assert!(notify(&uncertain, original)
            .unwrap_err()
            .contains("simulated lost mint reply"));
        assert_eq!(ledger.inner.supply(), drops);
        assert_eq!(state::event_count(), 0);

        let window_start = original + 1;
        assert_eq!(
            notify(&filler, window_start).unwrap(),
            ProcessOutcome::Minted { block: 2, drops }
        );
        assert_eq!(state::runtime().minted_in_window, drops);

        let reclaimed = original + CLAIM_STALE_NANOS + 1;
        let denied = notify(&uncertain, reclaimed).unwrap();
        assert!(
            state::get_quarantine(&txh).is_none(),
            "reclaimed deposit entered quarantine: {denied:?}"
        );
        assert_eq!(denied, ProcessOutcome::Pending);
        assert_eq!(
            state::get_deposit(&txh),
            Some(SeenState::Pending {
                since_nanos: reclaimed,
                created_at_time: original,
            })
        );
        assert_eq!(
            ledger.timestamps.borrow().as_slice(),
            [original, window_start]
        );
        assert_eq!(ledger.inner.supply(), 2 * drops);
        assert_eq!(state::event_count(), 1);
        assert_eq!(state::tallies().quarantined, 0);
        assert_eq!(state::runtime().mint_window_start_nanos, window_start);
        assert_eq!(state::runtime().minted_in_window, drops);

        // The same full window still quarantines a first attempt.
        assert!(matches!(
            notify(&fresh, reclaimed + 1),
            Ok(ProcessOutcome::Quarantined { .. })
        ));
        assert_eq!(
            state::get_quarantine(&TxHash::normalized(&fresh))
                .unwrap()
                .drops,
            drops
        );
        assert_eq!(ledger.inner.mint_count(), 2);
        assert_eq!(state::runtime().minted_in_window, drops);

        let later = window_start + cfg.mint_window_secs * 1_000_000_000;
        let credited = ProcessOutcome::Minted { block: 1, drops };
        assert_eq!(notify(&uncertain, later).unwrap(), credited);
        assert_eq!(notify(&uncertain, later + 1).unwrap(), credited);
        assert_eq!(
            ledger.timestamps.borrow().as_slice(),
            [original, window_start, original]
        );
        assert_eq!(ledger.inner.supply(), 2 * drops);
        assert_eq!(state::tallies().derived_supply(), 2 * drops);
        assert_eq!(
            state::tallies().quarantined,
            drops,
            "only the fresh denial is quarantined"
        );
        assert_eq!(state::event_count(), 3);
        assert_eq!(state::runtime().mint_window_start_nanos, later);
        assert_eq!(state::runtime().minted_in_window, drops);
    }

    #[test]
    fn driver_per_tx_cap_denies_reclaim_without_quarantining_uncertain_mint() {
        state::reset_for_test();
        let (_, tag) = register(51);
        let hash = hash64(4);
        let txh = TxHash::normalized(&hash);
        let drops = 2_000_000;
        let cfg = test_cfg();
        let ledger = LostReplyLedger::default();
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(drops),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let notify = |now, cfg: &Config| {
            block_on(process_notify(&rippled, &ledger, &hash, now, CUSTODY, cfg))
        };
        let original = 1_000;
        assert!(notify(original, &cfg)
            .unwrap_err()
            .contains("simulated lost mint reply"));
        assert_eq!(ledger.inner.supply(), drops);

        // Keep the payment facts fixed while exercising the adjacent cap gate.
        let mut lower_cap = cfg.clone();
        lower_cap.max_mint_per_tx_drops = drops - 1;
        let reclaimed = original + CLAIM_STALE_NANOS + 1;
        let denied = notify(reclaimed, &lower_cap).unwrap();
        assert!(
            state::get_quarantine(&txh).is_none(),
            "reclaimed deposit entered quarantine: {denied:?}"
        );
        assert_eq!(denied, ProcessOutcome::Pending);
        assert_eq!(
            state::get_deposit(&txh),
            Some(SeenState::Pending {
                since_nanos: reclaimed,
                created_at_time: original,
            })
        );
        assert_eq!(ledger.timestamps.borrow().as_slice(), [original]);
        assert_eq!(state::runtime().minted_in_window, 0);
        assert_eq!(state::event_count(), 0);

        let later = reclaimed + CLAIM_STALE_NANOS;
        assert_eq!(
            notify(later, &cfg).unwrap(),
            ProcessOutcome::Minted { block: 1, drops }
        );
        assert_eq!(ledger.timestamps.borrow().as_slice(), [original, original]);
        assert_eq!(ledger.inner.supply(), drops);
        assert_eq!(state::tallies().derived_supply(), drops);
        assert_eq!(state::tallies().quarantined, 0);
        assert_eq!(state::event_count(), 1);
        assert_eq!(state::runtime().minted_in_window, drops);
    }

    #[test]
    fn driver_rejects_malformed_hash() {
        let rippled = FakeRippled::with_deposit_tx(XrpTxOutcome::Pending);
        let ledger = FakeLedger::default();
        assert!(block_on(process_notify(
            &rippled,
            &ledger,
            "deadbeef",
            1,
            CUSTODY,
            &test_cfg()
        ))
        .is_err());
    }

    #[test]
    fn driver_quarantines_when_mint_timestamp_aged_out() {
        // A definitive rejection of the initial mint retains the governance hold.
        state::reset_for_test();
        let (_a, tag) = register(46);
        let h = hash64(9);
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let ledger = FakeLedger::default();
        ledger.reject_mints_too_old();
        let out = block_on(process_notify(
            &rippled,
            &ledger,
            &h,
            1_000,
            CUSTODY,
            &test_cfg(),
        ))
        .unwrap();
        assert!(matches!(out, ProcessOutcome::Quarantined { .. }));
        assert!(state::get_quarantine(&TxHash::normalized(&h)).is_some());
        assert_eq!(ledger.supply(), 0, "aged-out mint never credited");
    }

    struct DeferredMint {
        account: StorableAccount,
        drops: Drops,
        memo: Vec<u8>,
        timestamp: u64,
    }

    #[derive(Default)]
    struct DeferredMintLedger {
        inner: FakeLedger,
        calls: std::cell::RefCell<Vec<DeferredMint>>,
        replies: [std::cell::RefCell<Option<Result<u64, LedgerError>>>; 2],
    }

    impl DeferredMintLedger {
        fn apply(&self, call: usize) -> u64 {
            let calls = self.calls.borrow();
            let mint = &calls[call];
            let mut memo = mint.memo.clone();
            memo.extend_from_slice(&mint.timestamp.to_be_bytes());
            block_on(
                self.inner
                    .mint(mint.account.clone(), mint.drops, memo, mint.timestamp),
            )
            .unwrap()
        }

        fn reply(&self, call: usize, result: Result<u64, LedgerError>) {
            *self.replies[call].borrow_mut() = Some(result);
        }
    }

    impl LedgerClient for DeferredMintLedger {
        async fn mint(
            &self,
            account: StorableAccount,
            drops: Drops,
            memo: Vec<u8>,
            timestamp: u64,
        ) -> Result<u64, LedgerError> {
            let call = self.calls.borrow().len();
            self.calls.borrow_mut().push(DeferredMint {
                account,
                drops,
                memo,
                timestamp,
            });
            std::future::poll_fn(|_| match self.replies[call].borrow_mut().take() {
                Some(reply) => std::task::Poll::Ready(reply),
                None => std::task::Poll::Pending,
            })
            .await
        }

        async fn burn_from(
            &self,
            _: StorableAccount,
            _: Drops,
            _: Vec<u8>,
            _: u64,
        ) -> Result<u64, LedgerError> {
            unreachable!("deposit verification only mints")
        }

        async fn total_supply(&self) -> Result<Drops, LedgerError> {
            Ok(self.inner.supply())
        }
    }

    fn check_late_timestamp_expiry(retry_already_credited: bool) {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        state::reset_for_test();
        let (_, tag) = register(48);
        let hash = hash64(12);
        let txh = TxHash::normalized(&hash);
        let cfg = test_cfg();
        let ledger = DeferredMintLedger::default();
        let drops = 2_000_000;
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(drops),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let original = 1_000;
        let reclaimed = original + CLAIM_STALE_NANOS + 1;
        let mut first = std::pin::pin!(process_notify(
            &rippled, &ledger, &hash, original, CUSTODY, &cfg
        ));
        let mut retry = std::pin::pin!(process_notify(
            &rippled, &ledger, &hash, reclaimed, CUSTODY, &cfg
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        assert_eq!(ledger.calls.borrow()[0].timestamp, original);
        assert_eq!(ledger.calls.borrow()[1].timestamp, original);

        let block = ledger.apply(1);
        let minted = ProcessOutcome::Minted { block, drops };
        if retry_already_credited {
            ledger.reply(1, Ok(block));
            assert_eq!(
                retry.as_mut().poll(&mut cx),
                Poll::Ready(Ok(minted.clone()))
            );
        }

        ledger.reply(0, Err(LedgerError::TimestampOutOfWindow));
        let result = first.as_mut().poll(&mut cx);
        assert!(
            state::get_quarantine(&txh).is_none(),
            "obsolete expiry created a recoverable quarantine: {result:?}"
        );
        assert_eq!(state::runtime().minted_in_window, drops);
        if retry_already_credited {
            assert_eq!(result, Poll::Ready(Ok(minted.clone())));
        } else {
            assert_eq!(result, Poll::Ready(Ok(ProcessOutcome::Pending)));
            assert_eq!(
                state::get_deposit(&txh),
                Some(SeenState::Pending {
                    since_nanos: reclaimed,
                    created_at_time: original,
                })
            );
            assert_eq!(state::event_count(), 0);
            ledger.reply(1, Ok(block));
            assert_eq!(
                retry.as_mut().poll(&mut cx),
                Poll::Ready(Ok(minted.clone()))
            );
        }
        assert_eq!(
            state::get_deposit(&txh),
            Some(SeenState::Minted { block, drops, tag })
        );
        assert_eq!(state::tallies().quarantined, 0);
        assert_eq!(state::tallies().derived_supply(), drops);
        assert_eq!(state::event_count(), 1);
        assert_eq!(ledger.inner.supply(), drops);
    }

    #[test]
    fn driver_late_timestamp_expiry_preserves_newer_mint() {
        check_late_timestamp_expiry(true);
    }

    #[test]
    fn driver_late_timestamp_expiry_preserves_newer_pending_claim() {
        check_late_timestamp_expiry(false);
    }

    #[test]
    fn driver_reclaimed_timestamp_expiry_keeps_prior_mint_uncertain() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        state::reset_for_test();
        let (_, tag) = register(49);
        let hash = hash64(13);
        let txh = TxHash::normalized(&hash);
        let cfg = test_cfg();
        let ledger = DeferredMintLedger::default();
        let drops = 2_000_000;
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(drops),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let original = 1_000;
        let reclaimed = original + CLAIM_STALE_NANOS + 1;
        let mut first = std::pin::pin!(process_notify(
            &rippled, &ledger, &hash, original, CUSTODY, &cfg
        ));
        let mut retry = std::pin::pin!(process_notify(
            &rippled, &ledger, &hash, reclaimed, CUSTODY, &cfg
        ));
        let mut cx = Context::from_waker(Waker::noop());

        assert!(first.as_mut().poll(&mut cx).is_pending());
        ledger.apply(0);
        ledger.reply(
            0,
            Err(LedgerError::Call("simulated lost mint reply".into())),
        );
        assert!(matches!(first.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        assert_eq!(ledger.calls.borrow()[0].timestamp, original);
        assert_eq!(ledger.calls.borrow()[1].timestamp, original);

        ledger.reply(1, Err(LedgerError::TimestampOutOfWindow));
        let result = retry.as_mut().poll(&mut cx);
        assert!(
            state::get_quarantine(&txh).is_none(),
            "expiry of a retry created a recoverable quarantine: {result:?}"
        );
        assert!(
            matches!(result, Poll::Ready(Err(message)) if message.contains("prior mint unresolved"))
        );
        assert_eq!(
            state::get_deposit(&txh),
            Some(SeenState::Pending {
                since_nanos: reclaimed,
                created_at_time: original,
            })
        );
        assert_eq!(state::tallies().quarantined, 0);
        assert_eq!(state::event_count(), 0);
        assert_eq!(ledger.inner.supply(), drops);
        assert_eq!(state::runtime().minted_in_window, 0);
    }

    #[test]
    fn finalize_cas_only_transitions_from_pending() {
        // Review fix: the post-await terminal write is a CAS — a second (stale-
        // reclaim) attempt must NOT re-finalize / re-emit the DepositMinted event.
        let h = TxHash::normalized(&hash64(10));
        let _ = state::claim_deposit(&h, 1, CLAIM_STALE_NANOS);
        assert!(state::finish_deposit_if_pending(
            &h,
            SeenState::Minted {
                drops: 5,
                block: 1,
                tag: 1
            }
        ));
        // Already Minted -> a duplicate attempt's CAS returns false (no re-emit).
        assert!(!state::finish_deposit_if_pending(
            &h,
            SeenState::Minted {
                drops: 5,
                block: 2,
                tag: 1
            }
        ));
    }
}
