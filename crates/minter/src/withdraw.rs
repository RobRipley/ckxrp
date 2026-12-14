//! Withdraw path.
//!
//! P1 scope: the PURE custody-Payment builder + reserve math (no async, no
//! signing) so the financial logic is unit-tested directly. P3 layers the FSM on
//! top: validate → durable intent → burn → durable Sequence allocation → sign →
//! submit-once → confirm / refund-on-expiry (re-mint + reuse the unconsumed
//! sequence) / terminal refund-on-tec.

use candid::Principal;

use crate::clients::{LedgerClient, LedgerError, RippledClient, ThresholdSigner};
use crate::state::events::Event;
use crate::state::{self, Config, WithdrawalKind, WithdrawalRecord, WithdrawalState};
use crate::types::{Drops, StorableAccount, TxHash};
use crate::xrpl::rpc::XrpTxStatus;
use xrpl_core::{
    account_id_from_classic_address, ed25519_signing_pubkey, serialize_signed, serialize_unsigned,
    signing_message, tx_hash, Payment,
};

/// Ledgers past LastLedgerSequence before a not-found tx is declared expired.
pub const LLS_MARGIN: u32 = 5;

/// Polls of the "sequence advanced but our tx not yet indexed" case before it is
/// escalated to an operator anomaly. The node's `tx` index lags `account_info` by
/// seconds; this bounds the wait without false-alarming a fast confirm.
pub const MAX_CONFIRM_POLLS: u32 = 10;

/// Burn attempts before a withdrawal whose burn keeps failing is terminalized
/// (so it can't pin the engine head). Nothing is burned, so the user keeps ckXRP.
pub const MAX_BURN_ATTEMPTS: u32 = 5;

/// Max valid drops (1e17 = 100 billion XRP, total supply). Guards the `Amount`
/// encoding so a buggy/lying RPC balance can never feed an out-of-range value in.
pub const MAX_DROPS: u128 = 100_000_000_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// The send amount is zero.
    ZeroAmount,
    /// The send amount exceeds the maximum possible XRP supply.
    AmountExceedsMax,
    /// The custody account is not activated/funded.
    Unfunded,
    /// `balance < send + fee + reserve`.
    InsufficientFunds { balance: Drops, needed: Drops },
}

/// Required reserve for an account: `base + owner_count * owner_reserve_inc`. A
/// pure wrapper should own NO ledger objects (`owner_count == 0`), so this usually
/// equals `base`; we still compute the full value and read `owner_count` live so a
/// network reserve change or an unexpectedly-owned object can never silently
/// understate the locked amount.
pub fn required_reserve(base_reserve: Drops, owner_reserve_inc: Drops, owner_count: u32) -> Drops {
    base_reserve.saturating_add(owner_reserve_inc.saturating_mul(u128::from(owner_count)))
}

/// Build a native-XRP custody `Payment` after a reserve + fee check. Pure: all the
/// financial gating is here and unit-tested; the async signing/broadcast wraps it.
///
/// `send_drops` is what the recipient receives (the caller computes
/// `send = burn_amount − fee` and has already range-checked it to `u64`).
#[allow(clippy::too_many_arguments)]
pub fn build_custody_payment(
    account: [u8; 20],
    destination: [u8; 20],
    pubkey: &[u8; 32],
    balance_drops: Drops,
    account_exists: bool,
    sequence: u32,
    current_ledger: u32,
    required_reserve_drops: Drops,
    send_drops: u64,
    fee_drops: u64,
    destination_tag: Option<u32>,
    last_ledger_buffer: u32,
) -> Result<Payment, BuildError> {
    if send_drops == 0 {
        return Err(BuildError::ZeroAmount);
    }
    if u128::from(send_drops) > MAX_DROPS {
        return Err(BuildError::AmountExceedsMax);
    }
    if !account_exists {
        return Err(BuildError::Unfunded);
    }
    let needed = u128::from(send_drops)
        .saturating_add(u128::from(fee_drops))
        .saturating_add(required_reserve_drops);
    if balance_drops < needed {
        return Err(BuildError::InsufficientFunds {
            balance: balance_drops,
            needed,
        });
    }
    Ok(Payment {
        account,
        destination,
        amount_drops: send_drops,
        fee_drops,
        sequence,
        last_ledger_sequence: current_ledger.saturating_add(last_ledger_buffer),
        destination_tag,
        signing_pub_key: ed25519_signing_pubkey(pubkey),
    })
}

// ─── Withdrawal request validation (pure, pre-burn) ──────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WithdrawError {
    InvalidDestination(String),
    /// `amount ≤ fee` — the withdrawal cannot cover the XRPL network fee.
    DustBelowFee {
        amount: Drops,
        fee: u64,
    },
    /// The send amount overflows the u64 drops the wire format allows.
    AmountTooLarge,
}

/// Validate a withdrawal BEFORE any burn: decode + reject a bad destination, and
/// confirm the burned `amount` covers the fee. Returns `(send_drops, dest_id)`
/// where `send = amount − fee` (the user bears the fee → 1:1 preserved).
pub fn validate_withdraw(
    amount: Drops,
    fee_drops: u64,
    destination: &str,
) -> Result<(u64, [u8; 20]), WithdrawError> {
    let dest_id =
        account_id_from_classic_address(destination).map_err(WithdrawError::InvalidDestination)?;
    if amount <= u128::from(fee_drops) {
        return Err(WithdrawError::DustBelowFee {
            amount,
            fee: fee_drops,
        });
    }
    let send = amount - u128::from(fee_drops);
    if send > MAX_DROPS {
        return Err(WithdrawError::AmountTooLarge);
    }
    let send_u64 = u64::try_from(send).map_err(|_| WithdrawError::AmountTooLarge)?;
    Ok((send_u64, dest_id))
}

// ─── Confirm / retry / refund decision (pure) ────────────────────────────────

/// What to do with a submitted withdrawal after looking up its fate.
///
/// Phase-1 policy is **submit-once, refund-on-expiry**: we never re-sign with a
/// bumped LastLedgerSequence (that changes the tx hash and makes confirm-by-hash
/// ambiguous — the *original* hash could still land). Once `current_ledger` is
/// safely past LLS, XRPL can NEVER apply the signed tx, so refunding and reusing
/// the (unconsumed) sequence is collision-free. The user simply withdraws again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmDecision {
    /// Landed tesSUCCESS — done. The sequence was consumed (advance the counter).
    Confirmed { ledger_index: u32 },
    /// Landed with a tec — terminal: nothing delivered, sequence consumed, fee
    /// burned. Refund (re-mint) and ADVANCE the sequence.
    FailedRefund,
    /// Expired (past LLS, sequence NOT consumed) — the tx can never apply. Refund
    /// (re-mint) and REUSE the sequence for the next withdrawal.
    RefundReuseSequence,
    /// Not enough evidence yet (within the LLS window) — wait and re-check.
    StillPending,
    /// Our sequence was consumed (so our own tx almost certainly landed — we are the
    /// only signer) but the node's `tx` index hasn't surfaced our hash yet. Keep
    /// polling (the index lags `account_info`); do NOT treat this as an anomaly.
    AwaitConfirmation,
    /// Anomaly: the sequence advanced past ours and our hash STILL isn't found after
    /// repeated polls (key compromise or a hash bug) — route to a human; never act
    /// blindly on an irreversible payout.
    NeedsOperator { reason: String },
}

/// Decide a submitted withdrawal's fate from positive on-chain evidence. The
/// single-cluster trust assumption makes a bare `txnNotFound` INSUFFICIENT to
/// refund: we additionally require the LLS to be safely past AND the account
/// sequence to confirm the original was not consumed.
///
/// - `status` — `tx`-by-local-hash result (Validated=tes / Failed=landed tec / NotFound=not validated).
/// - `our_sequence`  — the sequence we signed with.
/// - `account_sequence` — the account's current next sequence (account_info).
/// - `current_ledger`, `last_ledger_sequence`, `lls_margin` — expiry evidence.
/// - `confirm_polls`, `max_confirm_polls` — how many times we've polled the
///   sequence-advanced-but-not-found case (bounds the index-lag wait).
#[allow(clippy::too_many_arguments)]
pub fn decide_withdraw_confirm(
    status: XrpTxStatus,
    our_sequence: u32,
    account_sequence: u32,
    current_ledger: u32,
    last_ledger_sequence: u32,
    lls_margin: u32,
    confirm_polls: u32,
    max_confirm_polls: u32,
) -> ConfirmDecision {
    match status {
        XrpTxStatus::Validated { ledger_index } => ConfirmDecision::Confirmed { ledger_index },
        XrpTxStatus::Failed => ConfirmDecision::FailedRefund, // landed tec, terminal
        XrpTxStatus::NotFound => {
            if account_sequence > our_sequence {
                // Our sequence was consumed. We are the ONLY signer for custody, so
                // it is almost certainly OUR tx and the node's `tx` index simply
                // lags `account_info` — keep polling our hash rather than declaring
                // a false anomaly (which would mislabel every fast-confirmed
                // withdrawal). Escalate only if it never surfaces.
                if confirm_polls >= max_confirm_polls {
                    ConfirmDecision::NeedsOperator {
                        reason: format!(
                            "account sequence {account_sequence} advanced past ours {our_sequence} but tx still not found after {confirm_polls} polls"
                        ),
                    }
                } else {
                    ConfirmDecision::AwaitConfirmation
                }
            } else if current_ledger > last_ledger_sequence.saturating_add(lls_margin) {
                // LLS safely past AND the sequence was not consumed → the signed tx
                // can never apply. Refund and reuse the (unconsumed) sequence.
                ConfirmDecision::RefundReuseSequence
            } else {
                ConfirmDecision::StillPending
            }
        }
    }
}

// ─── Async drivers ───────────────────────────────────────────────────────────

/// What `drive_once` did this tick (for the timer/tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriveAction {
    Idle,
    Burned(u64),
    Submitted(u64),
    Confirmed(u64),
    Refunded(u64),
    Failed(u64),
    Pending(u64),
}

/// 32-byte idempotency memo from a role prefix + withdrawal id (stable across
/// retries, so the ledger dedups a re-burn / re-mint).
fn withdrawal_memo(prefix: &[u8], id: u64) -> Vec<u8> {
    let mut m = prefix.to_vec();
    m.extend_from_slice(&id.to_be_bytes());
    m.resize(32, 0);
    m
}

/// User-facing request: validate and durably commit the intent BEFORE any burn.
/// Fully synchronous (no await), so there is no trap window — the burn is driven
/// (idempotently) by `drive_once`. Returns the withdrawal id.
pub fn request_withdraw(
    owner: Principal,
    subaccount: Option<[u8; 32]>,
    amount: Drops,
    destination: String,
    destination_tag: Option<u32>,
    now: u64,
    cfg: &Config,
) -> Result<u64, WithdrawError> {
    let (send_drops, _dest_id) = validate_withdraw(amount, cfg.fee_drops, &destination)?;
    let id = state::next_withdrawal_id();
    state::put_withdrawal(WithdrawalRecord {
        id,
        kind: WithdrawalKind::User,
        owner,
        subaccount,
        amount,
        destination,
        destination_tag,
        send_drops,
        created_at_time: now,
        burn_attempts: 0,
        state: WithdrawalState::Requested,
    });
    state::append_event(Event::WithdrawalRequested { id, amount });
    Ok(id)
}

/// RAII guard releasing the withdrawal-engine single-flight slot on every exit.
struct DriveGuard;
impl Drop for DriveGuard {
    fn drop(&mut self) {
        state::end_drive();
    }
}

/// Drive the withdrawal engine one unit of work (intended to run on a timer). One
/// action per tick keeps the multi-await machinery serialized and simple:
///   1. complete a `Requested` burn (idempotent), or
///   2. sign + submit the oldest `Burned` (only if nothing is in flight), or
///   3. confirm / refund the single in-flight withdrawal.
pub async fn drive_once(
    rippled: &impl RippledClient,
    ledger: &impl LedgerClient,
    signer: &impl ThresholdSigner,
    cfg: &Config,
    custody_address: &str,
    now: u64,
) -> Result<DriveAction, String> {
    // Single-flight: the timer and a manual drive (or overlapping ticks) must not
    // execute the FSM steps concurrently — that races the in-flight slot/confirm.
    if !state::try_begin_drive() {
        return Ok(DriveAction::Idle);
    }
    let _drive_guard = DriveGuard;

    // Block new commit points while halted (the halt matrix) OR while an operator
    // hold is set (a withdrawal anomaly under investigation). The confirm/refund
    // machinery (step 3) keeps running so in-flight withdrawals still terminalize.
    let blocked = state::is_halted() || state::operator_hold();

    // 1. Complete a committed-but-unburned withdrawal (the post-intent burn).
    if !blocked {
        if let Some(rec) = state::first_requested_withdrawal() {
            let from = StorableAccount::new(rec.owner, rec.subaccount);
            match ledger
                .burn_from(
                    from,
                    rec.amount,
                    withdrawal_memo(b"burn", rec.id),
                    rec.created_at_time,
                )
                .await
            {
                Ok(block) => {
                    // CAS: record the owed obligation + BurnAccepted exactly once,
                    // even if a concurrent tick ran a duplicate (deduped) burn.
                    if state::burn_withdrawal_cas(rec.id, block) {
                        state::add_owed(rec.amount);
                        state::append_event(Event::BurnAccepted {
                            id: rec.id,
                            amount: rec.amount,
                            block,
                        });
                    }
                    return Ok(DriveAction::Burned(rec.id));
                }
                Err(LedgerError::TimestampOutOfWindow) => {
                    // The burn's created_at_time aged out of the ledger window — the
                    // burn definitively did NOT apply (the user still holds their
                    // ckXRP). Terminate this withdrawal so it can't pin the engine
                    // head; the user can withdraw again.
                    let reason = "burn timestamp aged out of ledger window".to_string();
                    finalize(
                        rec.id,
                        WithdrawalState::Failed {
                            reason: reason.clone(),
                        },
                    );
                    state::append_event(Event::WithdrawalFailed { id: rec.id, reason });
                    return Ok(DriveAction::Failed(rec.id));
                }
                Err(e) => {
                    // A persistently-failing burn (e.g. the user revoked their
                    // ICRC-2 approval) must not pin the engine head. Bound attempts;
                    // on exhaustion terminate it (nothing was burned — the user keeps
                    // their ckXRP). Before the bound, surface the error to retry.
                    let n = state::bump_burn_attempts(rec.id);
                    if n >= MAX_BURN_ATTEMPTS {
                        let reason = format!("burn failed {n}x: {e:?}");
                        finalize(
                            rec.id,
                            WithdrawalState::Failed {
                                reason: reason.clone(),
                            },
                        );
                        state::append_event(Event::WithdrawalFailed { id: rec.id, reason });
                        return Ok(DriveAction::Failed(rec.id));
                    }
                    return Err(format!("burn failed (attempt {n}): {e:?}"));
                }
            }
        }
    }

    // Recover a durable submission before considering another sequence-bearing
    // transaction. The runtime slot is normally preserved across pending polls and
    // upgrades, but a missing slot must not let a queued withdrawal overtake it.
    if state::in_flight_withdrawal().is_none() {
        if let Some(rec) = state::first_submitted_withdrawal() {
            state::try_set_in_flight(rec.id);
        }
    }

    // 2. Sign + submit the oldest Burned withdrawal, if nothing is in flight.
    if !blocked && state::in_flight_withdrawal().is_none() {
        if let Some(rec) = state::first_burned_withdrawal() {
            if !state::try_set_in_flight(rec.id) {
                return Ok(DriveAction::Idle); // lost the race; another tick has it
            }
            match sign_and_submit(rippled, signer, cfg, custody_address, &rec).await {
                Ok(()) => return Ok(DriveAction::Submitted(rec.id)),
                Err(e) => {
                    state::clear_in_flight(); // release so it can be retried
                    return Err(e);
                }
            }
        }
    }

    // 3. Confirm the in-flight withdrawal. This also covers a submitted-but-
    //    unconfirmed record recovered above.
    let in_flight = state::in_flight_withdrawal().or_else(|| {
        state::first_submitted_withdrawal().map(|rec| {
            state::try_set_in_flight(rec.id);
            rec.id
        })
    });
    if let Some(id) = in_flight {
        return confirm_in_flight(rippled, ledger, cfg, custody_address, id, now).await;
    }

    Ok(DriveAction::Idle)
}

/// Build, sign, durably record (BEFORE submit), and submit-once a Burned
/// withdrawal. On any error before the durable Signed write, the caller releases
/// the in-flight slot.
async fn sign_and_submit(
    rippled: &impl RippledClient,
    signer: &impl ThresholdSigner,
    cfg: &Config,
    custody_address: &str,
    rec: &WithdrawalRecord,
) -> Result<(), String> {
    let (pubkey, _addr) = signer.custody().await?;
    let account_id = account_id_from_classic_address(custody_address)?;
    let dest_id = account_id_from_classic_address(&rec.destination)?;
    let acct = rippled.account_info(custody_address).await?;
    let reserve = rippled.reserve_base().await?;
    let sequence = state::current_sequence(acct.sequence);

    // Phase 1: a pure wrapper owns no ledger objects, so required reserve == base.
    let payment = build_custody_payment(
        account_id,
        dest_id,
        &pubkey,
        acct.balance_drops,
        acct.exists,
        sequence,
        acct.ledger_index,
        required_reserve(reserve, 0, 0),
        rec.send_drops,
        cfg.fee_drops,
        rec.destination_tag,
        cfg.last_ledger_buffer,
    )
    .map_err(|e| format!("build payment: {e:?}"))?;

    let unsigned = serialize_unsigned(&payment);
    let signature = signer.sign(signing_message(&unsigned)).await?;
    let signed = serialize_signed(&payment, &signature);
    let local_tx_hash = hex::encode_upper(tx_hash(&signed));

    // Durable Signed record BEFORE the submit outcall, so a recovery can confirm by
    // the local hash even if the submit's outcome is unknown.
    let lls = payment.last_ledger_sequence;
    if let Some(mut r) = state::get_withdrawal(rec.id) {
        r.state = WithdrawalState::Submitted {
            sequence,
            last_ledger_sequence: lls,
            local_tx_hash: local_tx_hash.clone(),
            attempts: 1,
        };
        state::put_withdrawal(r);
    }
    state::append_event(Event::WithdrawalSigned {
        id: rec.id,
        sequence,
        last_ledger_sequence: lls,
        local_tx_hash: local_tx_hash.clone(),
    });

    // Submit ONCE. The outcome is authoritative only via later confirm-by-hash, so
    // a submit error is not fatal (the tx may have broadcast); never blind-resubmit.
    let _ = rippled.submit(&hex::encode_upper(&signed)).await;
    state::append_event(Event::WithdrawalSubmitted {
        id: rec.id,
        tx_hash: local_tx_hash,
    });
    Ok(())
}

/// Re-mint the FULL burned amount (not amount−fee, since nothing landed) back to
/// the owner, idempotently. Returns the ledger block.
async fn refund(ledger: &impl LedgerClient, rec: &WithdrawalRecord) -> Result<u64, String> {
    let to = StorableAccount::new(rec.owner, rec.subaccount);
    ledger
        .mint(
            to,
            rec.amount,
            withdrawal_memo(b"refund", rec.id),
            rec.created_at_time,
        )
        .await
        .map_err(|e| format!("refund mint failed: {e:?}"))
}

/// Mark a quarantine resolved (consumable once) after its refund-to-source landed.
fn resolve_quarantine_refund(tx_hash: &str, drops: Drops) {
    state::mark_quarantine_resolved(&TxHash(tx_hash.to_string()));
    state::append_event(Event::QuarantineResolved {
        tx_hash: tx_hash.to_string(),
        action: "refund-to-source".to_string(),
        drops,
        minted: 0,
    });
}

/// Settle an undeliverable (tec / expired) withdrawal: a user withdrawal re-mints
/// the burned amount; a quarantine-refund has no ckXRP to re-mint, so it is marked
/// Failed and its quarantine stays unresolved for governance retry/attribution.
async fn settle_undeliverable(
    ledger: &impl LedgerClient,
    rec: &WithdrawalRecord,
) -> Result<DriveAction, String> {
    match &rec.kind {
        WithdrawalKind::User => {
            let block = refund(ledger, rec).await?;
            finalize(rec.id, WithdrawalState::Refunded { block });
            state::append_event(Event::WithdrawalRefunded {
                id: rec.id,
                amount: rec.amount,
                block,
            });
            state::sub_owed(rec.amount);
            Ok(DriveAction::Refunded(rec.id))
        }
        WithdrawalKind::QuarantineRefund { tx_hash } => {
            let reason = "refund-to-source did not deliver".to_string();
            finalize(
                rec.id,
                WithdrawalState::Failed {
                    reason: reason.clone(),
                },
            );
            state::append_event(Event::WithdrawalFailed { id: rec.id, reason });
            // Re-open the quarantine so governance can retry or attribute instead.
            state::reopen_quarantine(&TxHash(tx_hash.clone()));
            Ok(DriveAction::Failed(rec.id))
        }
    }
}

async fn confirm_in_flight(
    rippled: &impl RippledClient,
    ledger: &impl LedgerClient,
    cfg: &Config,
    custody_address: &str,
    id: u64,
    _now: u64,
) -> Result<DriveAction, String> {
    let rec = state::get_withdrawal(id).ok_or("in-flight withdrawal missing")?;
    let (sequence, lls, local_hash, polls) = match &rec.state {
        WithdrawalState::Submitted {
            sequence,
            last_ledger_sequence,
            local_tx_hash,
            attempts,
        } => (
            *sequence,
            *last_ledger_sequence,
            local_tx_hash.clone(),
            *attempts,
        ),
        _ => {
            // Not actually submitted (shouldn't happen) — release the slot.
            state::clear_in_flight();
            return Ok(DriveAction::Idle);
        }
    };

    let status = rippled.tx_status(&local_hash).await?;
    let acct = rippled.account_info(custody_address).await?;
    let decision = decide_withdraw_confirm(
        status,
        sequence,
        acct.sequence,
        acct.ledger_index,
        lls,
        LLS_MARGIN,
        polls,
        MAX_CONFIRM_POLLS,
    );

    match decision {
        ConfirmDecision::AwaitConfirmation => {
            // Our tx almost certainly landed (we are the only signer) but the node's
            // index lags. Bump the poll counter and keep waiting; do NOT advance the
            // sequence or clear the in-flight slot.
            finalize(
                id,
                WithdrawalState::Submitted {
                    sequence,
                    last_ledger_sequence: lls,
                    local_tx_hash: local_hash,
                    attempts: polls.saturating_add(1),
                },
            );
            Ok(DriveAction::Pending(id))
        }
        ConfirmDecision::Confirmed { ledger_index } => {
            finalize(
                id,
                WithdrawalState::Confirmed {
                    ledger_index,
                    tx_hash: local_hash.clone(),
                },
            );
            state::append_event(Event::WithdrawalConfirmed { id, ledger_index });
            match &rec.kind {
                WithdrawalKind::User => state::sub_owed(rec.amount),
                WithdrawalKind::QuarantineRefund { tx_hash } => {
                    resolve_quarantine_refund(tx_hash, rec.amount)
                }
            }
            state::advance_sequence(); // tesSUCCESS consumed the sequence
            state::clear_in_flight();
            Ok(DriveAction::Confirmed(id))
        }
        ConfirmDecision::FailedRefund => {
            // Landed tec: the fee was burned, the sequence consumed. Settle FIRST
            // (the refund mint can fail and `?` out), then record the destroyed fee
            // exactly once on the terminal transition.
            let action = settle_undeliverable(ledger, &rec).await?;
            state::append_event(Event::FeeDestroyed {
                drops: cfg.fee_drops,
                context: format!("landed tec on withdrawal {id}"),
            });
            state::advance_sequence();
            state::clear_in_flight();
            Ok(action)
        }
        ConfirmDecision::RefundReuseSequence => {
            // Never landed (LLS expired): make the user whole and REUSE the
            // unconsumed sequence for the next withdrawal.
            let action = settle_undeliverable(ledger, &rec).await?;
            // deliberately NOT advancing the sequence — it was never consumed.
            state::clear_in_flight();
            Ok(action)
        }
        ConfirmDecision::StillPending => Ok(DriveAction::Pending(id)),
        ConfirmDecision::NeedsOperator { reason } => {
            // Anomaly: the chain's sequence advanced past ours but our tx hash is
            // not in a validated ledger (our tx may have landed and the single
            // cluster lied/lagged, or something else signed). Do NOT auto-refund
            // (that could double-pay). Re-sync the local Sequence to the chain (it
            // WAS consumed, so future withdrawals must not reuse it), set an
            // operator hold (blocks new burns/signs — survives the Failed state,
            // unlike the cleared in-flight slot), and surface for investigation.
            state::set_sequence(acct.sequence);
            state::set_operator_hold(true);
            state::clear_in_flight();
            finalize(
                id,
                WithdrawalState::Failed {
                    reason: reason.clone(),
                },
            );
            state::append_event(Event::WithdrawalFailed { id, reason });
            Ok(DriveAction::Failed(id))
        }
    }
}

fn finalize(id: u64, new_state: WithdrawalState) {
    if let Some(mut r) = state::get_withdrawal(id) {
        r.state = new_state;
        state::put_withdrawal(r);
    }
}

#[cfg(test)]
mod confirm_tests {
    use super::*;

    const MARGIN: u32 = 5;
    const MAX_POLLS: u32 = 10;

    // Helper for the common (non-escalation) cases: 0 polls so far.
    fn decide(
        status: XrpTxStatus,
        our_seq: u32,
        acct_seq: u32,
        ledger: u32,
        lls: u32,
    ) -> ConfirmDecision {
        decide_withdraw_confirm(status, our_seq, acct_seq, ledger, lls, MARGIN, 0, MAX_POLLS)
    }

    #[test]
    fn validated_tes_is_confirmed() {
        assert_eq!(
            decide(
                XrpTxStatus::Validated {
                    ledger_index: 9_000_100
                },
                50,
                51,
                9_000_100,
                9_000_075
            ),
            ConfirmDecision::Confirmed {
                ledger_index: 9_000_100
            }
        );
    }

    #[test]
    fn landed_tec_refunds_and_advances() {
        assert_eq!(
            decide(XrpTxStatus::Failed, 50, 51, 9_000_100, 9_000_075),
            ConfirmDecision::FailedRefund
        );
    }

    #[test]
    fn within_lls_window_waits() {
        // Not found, sequence not consumed, current ledger still within LLS+margin.
        assert_eq!(
            decide(XrpTxStatus::NotFound, 50, 50, 9_000_070, 9_000_075),
            ConfirmDecision::StillPending
        );
        // Exactly at LLS + margin (not strictly past) -> still pending.
        assert_eq!(
            decide(XrpTxStatus::NotFound, 50, 50, 9_000_080, 9_000_075),
            ConfirmDecision::StillPending
        );
    }

    #[test]
    fn expired_unconsumed_refunds_reusing_sequence() {
        assert_eq!(
            decide(XrpTxStatus::NotFound, 50, 50, 9_000_081, 9_000_075),
            ConfirmDecision::RefundReuseSequence
        );
    }

    #[test]
    fn bare_txnnotfound_within_window_is_insufficient_to_act() {
        // Single-cluster txnNotFound with the LLS window still open: never refund
        // (the tx could still land) -> wait.
        assert_eq!(
            decide(XrpTxStatus::NotFound, 50, 50, 9_000_076, 9_000_075),
            ConfirmDecision::StillPending
        );
    }

    #[test]
    fn sequence_advanced_polls_before_escalating() {
        // Sequence advanced + our hash not found yet: this is almost certainly our
        // OWN tx with a lagging index, so we keep polling rather than false-alarming.
        assert_eq!(
            decide(XrpTxStatus::NotFound, 50, 99, 9_000_081, 9_000_075),
            ConfirmDecision::AwaitConfirmation
        );
        // Only after the hash never surfaces across MAX polls is it a real anomaly.
        assert!(matches!(
            decide_withdraw_confirm(
                XrpTxStatus::NotFound,
                50,
                99,
                9_000_081,
                9_000_075,
                MARGIN,
                MAX_POLLS,
                MAX_POLLS
            ),
            ConfirmDecision::NeedsOperator { .. }
        ));
    }
}

#[cfg(test)]
mod validate_tests {
    use super::*;

    // A valid classic address from the golden-vector KAT.
    const DEST: &str = "rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo";

    #[test]
    fn rejects_bad_destination() {
        assert!(matches!(
            validate_withdraw(1_000_000, 100, "not-an-address"),
            Err(WithdrawError::InvalidDestination(_))
        ));
        // X-addresses are rejected (would silently drop a tag).
        assert!(matches!(
            validate_withdraw(
                1_000_000,
                100,
                "X7AcgcsBL6XDcUb289X4mJ8ZEEgnXc1FLfDV3oNpL2nNT7sJ"
            ),
            Err(WithdrawError::InvalidDestination(_))
        ));
    }

    #[test]
    fn rejects_dust_at_or_below_fee() {
        assert!(matches!(
            validate_withdraw(100, 100, DEST),
            Err(WithdrawError::DustBelowFee { .. })
        ));
        assert!(matches!(
            validate_withdraw(50, 100, DEST),
            Err(WithdrawError::DustBelowFee { .. })
        ));
    }

    #[test]
    fn computes_send_net_of_fee() {
        let (send, _dest) = validate_withdraw(1_000_000, 100, DEST).unwrap();
        assert_eq!(send, 999_900, "user receives amount - fee");
    }
}

#[cfg(test)]
mod driver_tests {
    use super::*;
    use crate::clients::fakes::{FakeLedger, FakeRippled, FakeSigner};
    use crate::xrpl::rpc::XrpAccountInfo;
    use std::cell::RefCell;
    use std::rc::Rc;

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

    const DEST: &str = "rUn84CUYbNjRoTQ6mSW7BVJPSVJNLb1QLo";

    fn cfg() -> Config {
        Config {
            fee_drops: 100,
            ..Config::default()
        }
    }
    fn owner() -> Principal {
        Principal::from_slice(&[3; 12])
    }
    fn acct(seq: u32, balance: u128, ledger: u32) -> XrpAccountInfo {
        XrpAccountInfo {
            exists: true,
            sequence: seq,
            balance_drops: balance,
            ledger_index: ledger,
        }
    }
    fn funded(seq: u32, ledger: u32) -> FakeRippled {
        let r = FakeRippled::new();
        r.set_account(acct(seq, 1_000_000_000, ledger));
        r
    }
    fn submitted_local_hash(id: u64) -> String {
        match state::get_withdrawal(id).unwrap().state {
            WithdrawalState::Submitted { local_tx_hash, .. } => local_tx_hash,
            other => panic!("expected Submitted, got {other:?}"),
        }
    }

    struct TracedRippled {
        inner: FakeRippled,
        trace: Rc<RefCell<Vec<String>>>,
    }

    impl RippledClient for TracedRippled {
        async fn deposit_tx(&self, hash: &str) -> Result<crate::xrpl::rpc::XrpTxOutcome, String> {
            self.inner.deposit_tx(hash).await
        }
        async fn tx_status(&self, hash: &str) -> Result<XrpTxStatus, String> {
            self.trace.borrow_mut().push(format!("lookup:{hash}"));
            self.inner.tx_status(hash).await
        }
        async fn account_info(&self, account: &str) -> Result<XrpAccountInfo, String> {
            self.inner.account_info(account).await
        }
        async fn reserve_base(&self) -> Result<Drops, String> {
            self.inner.reserve_base().await
        }
        async fn submit(&self, blob: &str) -> Result<String, String> {
            self.trace.borrow_mut().push("submit".to_string());
            self.inner.submit(blob).await
        }
    }

    struct TracedSigner {
        inner: FakeSigner,
        trace: Rc<RefCell<Vec<String>>>,
    }

    impl ThresholdSigner for TracedSigner {
        async fn custody(&self) -> Result<([u8; 32], String), String> {
            self.inner.custody().await
        }
        async fn sign(&self, message: Vec<u8>) -> Result<Vec<u8>, String> {
            self.trace.borrow_mut().push("sign".to_string());
            self.inner.sign(message).await
        }
    }

    fn queued_submitted_and_burned(
        c: &Config,
    ) -> (u64, u64, FakeLedger, FakeSigner, FakeRippled, String) {
        state::reset_for_test();
        let id_a = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 1, c).unwrap();
        let id_b = request_withdraw(owner(), None, 2_000_000, DEST.into(), None, 2, c).unwrap();
        let ledger = FakeLedger::default();
        ledger.set_supply(10_000_000);
        let signer = FakeSigner::default();
        let custody = signer.address();
        let rippled = funded(10, 9_000_000);
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, c, &custody, 1)).unwrap(),
            DriveAction::Burned(id_a)
        );
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, c, &custody, 2)).unwrap(),
            DriveAction::Burned(id_b)
        );
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, c, &custody, 3)).unwrap(),
            DriveAction::Submitted(id_a)
        );
        rippled.set_tx_status(XrpTxStatus::NotFound);
        rippled.set_account(acct(10, 1_000_000_000, 9_000_010));
        (id_a, id_b, ledger, signer, rippled, custody)
    }

    #[test]
    fn submitted_withdrawal_is_confirmed_before_signing_queued_withdrawal_when_slot_preserved() {
        let c = cfg();
        let (id_a, id_b, _ledger, signer, inner, custody) = queued_submitted_and_burned(&c);
        let hash_a = submitted_local_hash(id_a);
        assert_eq!(state::in_flight_withdrawal(), Some(id_a));
        let trace = Rc::new(RefCell::new(Vec::new()));
        let rippled = TracedRippled {
            inner,
            trace: trace.clone(),
        };
        let signer = TracedSigner {
            inner: signer,
            trace: trace.clone(),
        };

        assert_eq!(
            block_on(drive_once(
                &rippled,
                &FakeLedger::default(),
                &signer,
                &c,
                &custody,
                4
            ))
            .unwrap(),
            DriveAction::Pending(id_a)
        );
        assert_eq!(&*trace.borrow(), &[format!("lookup:{hash_a}")]);
        assert_eq!(
            state::get_withdrawal(id_b).unwrap().state,
            WithdrawalState::Burned { block: 2 }
        );
    }

    #[test]
    fn missing_slot_must_recover_submitted_withdrawal_before_signing_queued_withdrawal() {
        let c = cfg();
        let (id_a, id_b, _ledger, signer, inner, custody) = queued_submitted_and_burned(&c);
        let hash_a = submitted_local_hash(id_a);
        state::clear_in_flight(); // Injected state; the pending path preserves the slot.
        assert_eq!(state::first_submitted_withdrawal().unwrap().id, id_a);
        let trace = Rc::new(RefCell::new(Vec::new()));
        let rippled = TracedRippled {
            inner,
            trace: trace.clone(),
        };
        let signer = TracedSigner {
            inner: signer,
            trace: trace.clone(),
        };

        assert_eq!(
            block_on(drive_once(
                &rippled,
                &FakeLedger::default(),
                &signer,
                &c,
                &custody,
                4
            ))
            .unwrap(),
            DriveAction::Pending(id_a)
        );
        assert_eq!(&*trace.borrow(), &[format!("lookup:{hash_a}")]);
        assert_eq!(state::in_flight_withdrawal(), Some(id_a));
        assert_eq!(submitted_local_hash(id_a), hash_a);
        assert_eq!(
            state::get_withdrawal(id_b).unwrap().state,
            WithdrawalState::Burned { block: 2 }
        );
    }

    #[test]
    fn request_is_synchronous_then_drive_burns() {
        state::reset_for_test();
        let c = cfg();
        let id = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 1_000, &c).unwrap();
        assert!(matches!(
            state::get_withdrawal(id).unwrap().state,
            WithdrawalState::Requested
        ));
        let ledger = FakeLedger::default();
        ledger.set_supply(5_000_000);
        let signer = FakeSigner::default();
        let custody = signer.address();
        let rippled = funded(10, 9_000_000);
        let action = block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 2_000)).unwrap();
        assert_eq!(action, DriveAction::Burned(id));
        assert!(matches!(
            state::get_withdrawal(id).unwrap().state,
            WithdrawalState::Burned { .. }
        ));
        assert_eq!(state::owed_drops(), 1_000_000);
        assert_eq!(ledger.supply(), 4_000_000, "burned 1 XRP");
    }

    #[test]
    fn happy_path_burn_submit_confirm() {
        state::reset_for_test();
        let c = cfg();
        let id = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 1, &c).unwrap();
        let ledger = FakeLedger::default();
        ledger.set_supply(5_000_000);
        let signer = FakeSigner::default();
        let custody = signer.address();
        let rippled = funded(10, 9_000_000);
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 1)).unwrap(),
            DriveAction::Burned(id)
        );
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 2)).unwrap(),
            DriveAction::Submitted(id)
        );
        assert_eq!(state::in_flight_withdrawal(), Some(id));
        let _hash = submitted_local_hash(id);
        rippled.set_tx_status(XrpTxStatus::Validated {
            ledger_index: 9_000_010,
        });
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 3)).unwrap(),
            DriveAction::Confirmed(id)
        );
        assert!(matches!(
            state::get_withdrawal(id).unwrap().state,
            WithdrawalState::Confirmed { .. }
        ));
        assert_eq!(state::owed_drops(), 0);
        assert_eq!(state::in_flight_withdrawal(), None);
        assert_eq!(
            state::runtime().custody_next_sequence,
            Some(11),
            "tes consumed the sequence"
        );
        assert_eq!(ledger.supply(), 4_000_000, "burned, not re-minted");
    }

    #[test]
    fn expired_refunds_and_reuses_sequence() {
        state::reset_for_test();
        let c = cfg();
        let id = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 1, &c).unwrap();
        let ledger = FakeLedger::default();
        ledger.set_supply(5_000_000);
        let signer = FakeSigner::default();
        let custody = signer.address();
        let rippled = funded(10, 9_000_000);
        block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 1)).unwrap(); // burn
        block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 2)).unwrap(); // submit (seq 10, lls 9_000_075)
        rippled.set_tx_status(XrpTxStatus::NotFound);
        rippled.set_account(acct(10, 1_000_000_000, 9_001_000)); // current ledger >> LLS+margin
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 3)).unwrap(),
            DriveAction::Refunded(id)
        );
        assert_eq!(state::owed_drops(), 0);
        assert_eq!(
            ledger.supply(),
            5_000_000,
            "refund re-minted the full amount"
        );
        assert_eq!(
            state::runtime().custody_next_sequence,
            Some(10),
            "never-landed: sequence reused, not advanced"
        );
        assert_eq!(state::in_flight_withdrawal(), None);
    }

    #[test]
    fn landed_tec_refunds_advances_and_records_fee() {
        state::reset_for_test();
        let c = cfg();
        let id = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 1, &c).unwrap();
        let ledger = FakeLedger::default();
        ledger.set_supply(5_000_000);
        let signer = FakeSigner::default();
        let custody = signer.address();
        let rippled = funded(10, 9_000_000);
        block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 1)).unwrap();
        block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 2)).unwrap();
        rippled.set_tx_status(XrpTxStatus::Failed); // landed tec
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 3)).unwrap(),
            DriveAction::Refunded(id)
        );
        assert_eq!(state::owed_drops(), 0);
        assert_eq!(ledger.supply(), 5_000_000, "refunded");
        assert_eq!(
            state::runtime().custody_next_sequence,
            Some(11),
            "tec consumed the sequence -> advanced"
        );
        assert_eq!(state::tallies().destroyed_fees, 100, "burned fee recorded");
    }

    #[test]
    fn only_one_withdrawal_in_flight_at_a_time() {
        state::reset_for_test();
        let c = cfg();
        let id1 = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 1, &c).unwrap();
        let id2 = request_withdraw(owner(), None, 2_000_000, DEST.into(), None, 2, &c).unwrap();
        let ledger = FakeLedger::default();
        ledger.set_supply(10_000_000);
        let signer = FakeSigner::default();
        let custody = signer.address();
        let rippled = funded(10, 9_000_000);
        // Two burns, one per tick (lowest id first).
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 1)).unwrap(),
            DriveAction::Burned(id1)
        );
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 2)).unwrap(),
            DriveAction::Burned(id2)
        );
        // Submit id1 -> in flight.
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 3)).unwrap(),
            DriveAction::Submitted(id1)
        );
        assert_eq!(state::in_flight_withdrawal(), Some(id1));
        // Next tick keeps working id1 (still pending), does NOT submit id2.
        rippled.set_tx_status(XrpTxStatus::NotFound);
        rippled.set_account(acct(10, 1_000_000_000, 9_000_010)); // within the LLS window
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 4)).unwrap(),
            DriveAction::Pending(id1)
        );
        assert!(
            matches!(
                state::get_withdrawal(id2).unwrap().state,
                WithdrawalState::Burned { .. }
            ),
            "id2 must wait while id1 is in flight"
        );
    }

    #[test]
    fn needs_operator_anomaly_holds_resyncs_sequence_and_blocks_queue() {
        // Review fix (high): a sequence-advanced-but-tx-missing anomaly must NOT
        // strand the engine. It re-syncs the local Sequence to the chain, sets an
        // operator hold (which survives the Failed state, unlike the in-flight
        // slot), clears in-flight, and blocks new burns/signs until governance acts.
        state::reset_for_test();
        let c = cfg();
        let id = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 1, &c).unwrap();
        let ledger = FakeLedger::default();
        ledger.set_supply(5_000_000);
        let signer = FakeSigner::default();
        let custody = signer.address();
        let rippled = funded(10, 9_000_000);
        block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 1)).unwrap(); // burn (seq -> 10)
        block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 2)).unwrap(); // submit (our seq 10)
                                                                                    // Anomaly: the account sequence advanced to 15 but our tx is not found.
                                                                                    // The confirm POLLS first (our own tx, lagging index); only after the hash
                                                                                    // never surfaces across MAX_CONFIRM_POLLS does it escalate to a hold.
        rippled.set_tx_status(XrpTxStatus::NotFound);
        rippled.set_account(acct(15, 1_000_000_000, 9_000_010));
        let mut failed = None;
        for tick in 3..30 {
            if let DriveAction::Failed(x) =
                block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, tick)).unwrap()
            {
                failed = Some(x);
                break;
            }
        }
        assert_eq!(failed, Some(id), "escalates to Failed after polling");
        assert!(state::operator_hold(), "anomaly sets the operator hold");
        assert_eq!(
            state::runtime().custody_next_sequence,
            Some(15),
            "local Sequence re-synced to the chain"
        );
        assert_eq!(state::in_flight_withdrawal(), None, "in-flight cleared");
        // A new withdrawal is NOT signed while the hold is set.
        let _id2 = request_withdraw(owner(), None, 1_000_000, DEST.into(), None, 4, &c).unwrap();
        assert_eq!(
            block_on(drive_once(&rippled, &ledger, &signer, &c, &custody, 5)).unwrap(),
            DriveAction::Idle,
            "operator hold blocks new burns/signs"
        );
        state::set_operator_hold(false); // cleanup for other tests on this thread
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENDER: [u8; 20] = [0x11; 20];
    const DEST: [u8; 20] = [0x22; 20];
    const PK: [u8; 32] = [0xea; 32];

    #[test]
    fn required_reserve_includes_owned_objects() {
        assert_eq!(required_reserve(1_000_000, 200_000, 0), 1_000_000);
        assert_eq!(required_reserve(1_000_000, 200_000, 3), 1_600_000);
    }

    #[test]
    fn happy_path_sets_fields() {
        let p = build_custody_payment(
            SENDER,
            DEST,
            &PK,
            50_000_000,
            true,
            42,
            9_000_000,
            1_000_000,
            1_000_000,
            100,
            Some(99),
            75,
        )
        .unwrap();
        assert_eq!(p.amount_drops, 1_000_000);
        assert_eq!(p.fee_drops, 100);
        assert_eq!(p.sequence, 42);
        assert_eq!(p.last_ledger_sequence, 9_000_075);
        assert_eq!(p.destination_tag, Some(99));
        assert_eq!(p.signing_pub_key[0], 0xED, "Ed25519 flag set");
    }

    #[test]
    fn rejects_zero_and_over_max() {
        assert_eq!(
            build_custody_payment(
                SENDER,
                DEST,
                &PK,
                u128::MAX,
                true,
                1,
                1,
                0,
                0,
                100,
                None,
                75
            ),
            Err(BuildError::ZeroAmount)
        );
        let over = (MAX_DROPS + 1) as u64;
        assert_eq!(
            build_custody_payment(
                SENDER,
                DEST,
                &PK,
                u128::MAX,
                true,
                1,
                1,
                0,
                over,
                100,
                None,
                75
            ),
            Err(BuildError::AmountExceedsMax)
        );
    }

    #[test]
    fn rejects_unfunded() {
        assert_eq!(
            build_custody_payment(SENDER, DEST, &PK, 0, false, 0, 1, 0, 1_000_000, 100, None, 75),
            Err(BuildError::Unfunded)
        );
    }

    #[test]
    fn respects_reserve_and_fee() {
        // balance 1_500_000; reserve 1_000_000; fee 100; send 600_000 -> needs
        // 1_600_100 > balance -> insufficient.
        assert!(matches!(
            build_custody_payment(
                SENDER, DEST, &PK, 1_500_000, true, 1, 1, 1_000_000, 600_000, 100, None, 75
            ),
            Err(BuildError::InsufficientFunds { .. })
        ));
        // Exactly affordable: balance == send + fee + reserve.
        let needed = 600_000u128 + 100 + 1_000_000;
        assert!(build_custody_payment(
            SENDER, DEST, &PK, needed, true, 1, 1, 1_000_000, 600_000, 100, None, 75
        )
        .is_ok());
    }
}
