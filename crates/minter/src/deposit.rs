//! Deposit FSM: notify-then-verify → mint | quarantine.
//!
//! Split into a PURE decision core ([`decide_deposit`], the trap matrix, fully
//! unit-tested) and an async driver ([`process_notify`]) that performs the
//! exactly-once claim, the rippled verify outcall, the idempotent mint, and the
//! durable terminal write. Policy (destination match, tag lookup, success/type
//! checks) lives in the pure core; the parser only reports facts.

use crate::clients::{LedgerClient, LedgerError, RippledClient};
use crate::state::events::Event;
use crate::state::{self, ClaimResult, Config, QuarantineRecord, SeenState};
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
    let hash = TxHash::normalized(tx_hash_raw);
    if !is_plausible_tx_hash(hash.as_str()) {
        return Err("tx hash must be 64 hex characters".to_string());
    }

    // Exactly-once: synchronous claim, no await within.
    let created_at_time = match state::claim_deposit(&hash, now_nanos, CLAIM_STALE_NANOS) {
        ClaimResult::AlreadyDone(s) => return Ok(outcome_from_state(s)),
        ClaimResult::InProgress => return Ok(ProcessOutcome::Pending),
        ClaimResult::Claimed { created_at_time } => created_at_time,
    };

    // Cycle-drain guard: bound concurrent verify outcalls. If we are at capacity,
    // release the claim and tell the caller to retry later.
    if !state::try_begin_verification(MAX_CONCURRENT_VERIFICATIONS) {
        state::release_deposit(&hash);
        return Ok(ProcessOutcome::Pending);
    }
    let _verify_guard = VerifyGuard; // decrements the in-flight count on any return

    // Verify (await). On RPC error, leave the claim Pending so a retry reuses
    // created_at_time, and surface the error.
    let outcome = match rippled.deposit_tx(hash.as_str()).await {
        Ok(o) => o,
        Err(e) => return Err(format!("deposit verification failed: {e}")),
    };

    let decision = decide_deposit(
        custody_address,
        |t| state::with_registry(|r| r.lookup(t)),
        cfg.min_deposit_drops,
        outcome,
    );

    match decision {
        DepositDecision::Pending => {
            state::release_deposit(&hash); // not validated yet — allow a clean retry
            Ok(ProcessOutcome::Pending)
        }
        DepositDecision::Reject { reason } => {
            state::finish_deposit(&hash, SeenState::Rejected);
            Ok(ProcessOutcome::Rejected { reason })
        }
        DepositDecision::Quarantine {
            drops,
            tag,
            source,
            reason,
        } => Ok(quarantine(&hash, drops, tag, source, reason)),
        DepositDecision::Credit {
            account,
            drops,
            tag,
        } => {
            // Phase-1 mint caps: an over-cap deposit is held for governance review,
            // never auto-minted (single-cluster-trust risk control).
            if drops > cfg.max_mint_per_tx_drops {
                return Ok(quarantine(
                    &hash,
                    drops,
                    Some(tag),
                    None, // recovery here is attribute-and-mint to the known account
                    format!(
                        "exceeds per-tx mint cap ({drops} > {})",
                        cfg.max_mint_per_tx_drops
                    ),
                ));
            }
            // Re-check halt right before the commit (it may have flipped during the
            // verify await). Leave the claim Pending for a clean post-resume retry.
            if state::is_halted() {
                state::release_deposit(&hash);
                return Ok(ProcessOutcome::Pending);
            }
            // Reserve the rolling-window budget SYNCHRONOUSLY before the mint so
            // concurrent in-flight mints cannot collectively exceed the cap.
            if !state::try_reserve_window(
                now_nanos,
                drops,
                cfg.mint_window_secs,
                cfg.max_mint_per_window_drops,
            ) {
                return Ok(quarantine(
                    &hash,
                    drops,
                    Some(tag),
                    None,
                    "exceeds per-window mint cap".to_string(),
                ));
            }
            // Idempotent mint.
            match ledger
                .mint(account, drops, deposit_memo(&hash), created_at_time)
                .await
            {
                Ok(block) => {
                    // CAS terminal write: finalize + emit the event + keep the window
                    // reservation ONLY if we still own the Pending claim. A
                    // stale-reclaim duplicate (deduped by the ledger) finds Minted
                    // and releases its duplicate reservation instead of double-
                    // counting the tally (which would spuriously trip a halt).
                    if state::finish_deposit_if_pending(
                        &hash,
                        SeenState::Minted { drops, block, tag },
                    ) {
                        state::append_event(Event::DepositMinted {
                            tx_hash: hash.0.clone(),
                            tag,
                            drops,
                            block,
                        });
                        Ok(ProcessOutcome::Minted { block, drops })
                    } else {
                        state::release_window(drops);
                        match state::get_deposit(&hash) {
                            Some(SeenState::Minted { drops, block, .. }) => {
                                Ok(ProcessOutcome::Minted { block, drops })
                            }
                            _ => Ok(ProcessOutcome::Minted { block, drops }),
                        }
                    }
                }
                Err(LedgerError::TimestampOutOfWindow) => {
                    // created_at_time aged out of the ledger dedup window — the mint
                    // is definitively not applied and can never succeed under this
                    // stale timestamp. Do NOT loop; route to quarantine (still
                    // backed) for governance attribute-and-mint with a fresh time.
                    state::release_window(drops);
                    Ok(quarantine(
                        &hash,
                        drops,
                        Some(tag),
                        None,
                        "mint timestamp aged out of ledger window; recover via governance"
                            .to_string(),
                    ))
                }
                Err(e) => {
                    // Transient: release the reservation, leave the claim Pending
                    // (created_at_time preserved) so a retry dedups. Do NOT finish.
                    state::release_window(drops);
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
        std::iter::repeat(c).take(64).collect()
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

    #[test]
    fn driver_idempotent_mint_backstops_a_lost_finish() {
        // Simulate the narrow trap window: a successful ledger mint whose durable
        // finish was lost (claim still Pending). A reclaim re-mints, but the ledger
        // dedups by memo, so supply rises only once.
        let (acct, tag) = register(43);
        let h = hash64(4);
        let txh = TxHash::normalized(&h);
        let cfg = test_cfg();
        let ledger = FakeLedger::default();
        // First mint "succeeds" but finish is lost: claim manually, mint directly.
        let cat = match state::claim_deposit(&txh, 1_000, CLAIM_STALE_NANOS) {
            crate::state::ClaimResult::Claimed { created_at_time } => created_at_time,
            _ => panic!("expected fresh claim"),
        };
        let _ = block_on(ledger.mint(acct, 2_000_000, deposit_memo(&txh), cat)).unwrap();
        assert_eq!(ledger.supply(), 2_000_000);
        // Now a stale-reclaim retry runs the full driver: re-mint dedups.
        let rippled = FakeRippled::with_deposit_tx(vtx(
            DeliveredAmount::Drops(2_000_000),
            Some(tag),
            Some(CUSTODY),
            "Payment",
            true,
        ));
        let later = 1_000 + CLAIM_STALE_NANOS + 1;
        let out = block_on(process_notify(&rippled, &ledger, &h, later, CUSTODY, &cfg)).unwrap();
        assert!(matches!(out, ProcessOutcome::Minted { .. }));
        assert_eq!(
            ledger.supply(),
            2_000_000,
            "idempotent: supply rose only once"
        );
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
        // Review fix: a mint whose created_at_time aged out of the ledger's 24h
        // dedup window must NOT loop forever on the stale timestamp — it routes to
        // quarantine (still backed) for governance attribute-and-mint.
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
