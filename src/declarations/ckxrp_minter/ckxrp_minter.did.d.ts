import type { Principal } from '@dfinity/principal';
import type { ActorMethod } from '@dfinity/agent';
import type { IDL } from '@dfinity/candid';

export interface DepositInfo {
  /**
   * The custody classic address to send XRP to.
   */
  'custody_address' : string,
  /**
   * The destination tag that routes the deposit to the caller's account.
   */
  'destination_tag' : number,
}
/**
 * HTTP header.
 */
export interface HttpHeader {
  /**
   * Value
   */
  'value' : string,
  /**
   * Name
   */
  'name' : string,
}
/**
 * The returned HTTP response.
 */
export interface HttpResponse {
  /**
   * The response status (e.g., 200, 404).
   */
  'status' : bigint,
  /**
   * The response’s body.
   */
  'body' : Uint8Array | number[],
  /**
   * List of HTTP response headers and their corresponding values.
   */
  'headers' : Array<HttpHeader>,
}
/**
 * Initialization argument. Numeric config falls back to conservative defaults.
 */
export interface InitArg {
  /**
   * The ckXRP ICRC ledger canister.
   */
  'ledger_id' : Principal,
  'min_deposit_drops' : [] | [bigint],
  /**
   * `test_key_1` (testnet/altnet) or `key_1` (mainnet). Defaults to test.
   */
  'schnorr_key_name' : [] | [string],
  /**
   * Principal allowed to halt/resume/recover (NOT the canister controllers).
   */
  'governance_principal' : Principal,
  'fee_drops' : [] | [bigint],
}
export interface MinterInfo {
  'decimals' : number,
  /**
   * Currently-quarantined drops awaiting governance recovery.
   */
  'quarantined_drops' : bigint,
  'custody_address' : [] | [string],
  /**
   * Number of registered deposit tags (a count only — the mapping is private).
   */
  'registered_tags' : bigint,
  /**
   * Total audit events appended.
   */
  'event_count' : bigint,
  'ledger_id' : Principal,
  'halt_reason' : [] | [string],
  'min_deposit_drops' : bigint,
  /**
   * Consecutive breached reconcile cycles (0 = healthy).
   */
  'consecutive_breaches' : number,
  'halted' : boolean,
  'fee_drops' : bigint,
  /**
   * A withdrawal anomaly is under investigation; new burns/signs are paused.
   */
  'operator_hold' : boolean,
  /**
   * Event-log-derived ckXRP supply (minted − burned).
   */
  'derived_supply' : bigint,
}
export type NotifyResult = {
    /**
     * Structurally not a creditable deposit (failed, non-Payment, wrong dest).
     */
    'Rejected' : { 'reason' : string }
  } |
  {
    /**
     * Verified and credited: `drops` ckXRP minted at ledger `block`.
     */
    'Minted' : { 'block' : bigint, 'drops' : bigint }
  } |
  {
    /**
     * Held for governance recovery (uncreditable: bad/zero/unknown tag, dust,
     * over-cap, or undeterminable delivered amount).
     */
    'Quarantined' : { 'reason' : string }
  } |
  {
    /**
     * Verification is incomplete or temporarily limited. Retry later.
     */
    'Pending' : null
  };
/**
 * A quarantined deposit awaiting governance recovery.
 */
export interface QuarantineView {
  'resolved' : boolean,
  'source' : [] | [string],
  'destination_tag' : [] | [number],
  'tx_hash' : string,
  'drops' : bigint,
  'reason' : string,
}
export interface ReconcileSnapshot {
  'ledger_index' : number,
  'custody_balance' : bigint,
  'pending_mints' : bigint,
  'ledger_supply' : bigint,
  'operator_capital' : bigint,
  'quarantined' : bigint,
  'owed_unsent_withdrawals' : bigint,
  'derived_supply' : bigint,
}
export type ReconcileVerdict = { 'Ok' : null } |
  { 'SupplyMismatch' : { 'derived' : bigint, 'ledger' : bigint } } |
  { 'UnderBacked' : { 'shortfall' : bigint } } |
  { 'UnexplainedSurplus' : { 'surplus' : bigint } };
export type RecoveryAction = {
    /**
     * Attribute the quarantined deposit to an IC account and mint it.
     */
    'AttributeAndMint' : {
      'owner' : Principal,
      'subaccount' : [] | [Uint8Array | number[]],
    }
  } |
  {
    /**
     * Send the quarantined drops back to the original sending XRPL address.
     */
    'RefundToSource' : null
  };
export type ReserveEvidenceStatus = { 'Disputed' : null } |
  { 'Stale' : null } |
  { 'NoObservation' : null } |
  { 'Unavailable' : null } |
  { 'Observed' : null };
export interface ReserveObservation {
  'verdict' : ReconcileVerdict,
  /** IC time when the custody read returned, in Unix nanoseconds. */
  'observed_at_nanos' : bigint,
  'tolerance_drops' : bigint,
  'inputs' : ReconcileSnapshot,
  'ledger_first_observed_at_nanos' : bigint,
}
export interface ReserveSnapshot {
  /** Historical when the latest attempt failed or the evidence is stale. */
  'last_completed' : [] | [ReserveObservation],
  'last_attempt_at_nanos' : [] | [bigint],
  'source_mode' : ReserveSourceMode,
  /** Current minter halt flag, separate from the recorded verdict. */
  'halted' : boolean,
  'evidence_status' : ReserveEvidenceStatus,
}
export type ReserveSourceMode = { 'PairedSources' : null } |
  { 'SingleSource' : null };
export type Result = { 'Ok' : string } |
  { 'Err' : string };
export type Result_1 = { 'Ok' : DepositInfo } |
  { 'Err' : string };
export type Result_2 = { 'Ok' : null } |
  { 'Err' : string };
export type Result_3 = { 'Ok' : Array<QuarantineView> } |
  { 'Err' : string };
export type Result_4 = { 'Ok' : NotifyResult } |
  { 'Err' : string };
export type Result_5 = { 'Ok' : WithdrawResult } |
  { 'Err' : string };
/**
 * Type used for encoding/decoding:
 * `record {
 * response : http_response;
 * context : blob;
 * }`
 */
export interface TransformArgs {
  /**
   * Context for response transformation
   */
  'context' : Uint8Array | number[],
  /**
   * Raw response from remote service, to be transformed
   */
  'response' : HttpResponse,
}
export interface WithdrawArg {
  /**
   * Destination XRPL classic address (`r…`).
   */
  'destination' : string,
  /**
   * Optional destination tag for the outbound Payment.
   */
  'destination_tag' : [] | [number],
  /**
   * ckXRP base units (drops) to burn and withdraw.
   */
  'amount' : bigint,
}
export interface WithdrawResult { 'withdrawal_id' : bigint }
/**
 * Lifecycle state of a withdrawal. The burn is the commit point; thereafter the
 * owed XRP is delivered (Confirmed), re-minted (Refunded), or stuck (Failed).
 */
export type WithdrawalState = {
    /**
     * Burn committed on the ledger — the owed obligation now exists.
     */
    'Burned' : { 'block' : bigint }
  } |
  {
    /**
     * Stuck, needs operator attention (still owed until refunded).
     */
    'Failed' : { 'reason' : string }
  } |
  {
    /**
     * Undeliverable — the burned amount was re-minted to the user.
     */
    'Refunded' : { 'block' : bigint }
  } |
  {
    /**
     * Delivered (tesSUCCESS) — obligation discharged.
     */
    'Confirmed' : { 'ledger_index' : number, 'tx_hash' : string }
  } |
  {
    /**
     * Intent committed, burn not yet done (no obligation yet).
     */
    'Requested' : null
  } |
  {
    /**
     * Signed + submitted to rippled. `attempts` counts (re)submissions.
     */
    'Submitted' : {
      'attempts' : number,
      'local_tx_hash' : string,
      'last_ledger_sequence' : number,
      'sequence' : number,
    }
  };
/**
 * A withdrawal's status — visible only to its owner or governance (don't leak
 * other users' withdrawals or even their existence).
 */
export interface WithdrawalView {
  'id' : bigint,
  'destination' : string,
  'destination_tag' : [] | [number],
  'state' : WithdrawalState,
  'amount' : bigint,
}
export interface _SERVICE {
  /**
   * Advance the withdrawal engine one unit of work (governance — also the manual
   * nudge for deterministic e2e tests; in production a timer drives this).
   */
  'drive_withdrawals' : ActorMethod<[], Result>,
  /**
   * Run a reconcile cycle on demand (governance). Returns the verdict string.
   */
  'force_reconcile' : ActorMethod<[], Result>,
  /**
   * Return (allocating on first call) the caller's deposit address + tag. Idempotent
   * per `(caller, subaccount)`. Allowed while halted (deposits may still arrive; it
   * is minting that halts).
   */
  'get_deposit_info' : ActorMethod<[[] | [Uint8Array | number[]]], Result_1>,
  /**
   * Public minter status (no registry contents — that mapping is private).
   */
  'get_minter_info' : ActorMethod<[], MinterInfo>,
  /** Latest reconciliation evidence and the current halt flag. Query only. */
  'get_reserve_snapshot' : ActorMethod<[], ReserveSnapshot>,
  'get_withdrawal_status' : ActorMethod<[bigint], [] | [WithdrawalView]>,
  'halt' : ActorMethod<[string], Result_2>,
  /**
   * List quarantined deposits (governance only).
   */
  'list_quarantine' : ActorMethod<[number], Result_3>,
  /**
   * Notify the minter of a deposit transaction hash to verify and credit.
   */
  'notify_deposit' : ActorMethod<[string], Result_4>,
  /**
   * Resolve a quarantined deposit (governance): refund-to-source or attribute-and-
   * mint. Capped at the verified delivered amount; consumable exactly once.
   */
  'recover_quarantine' : ActorMethod<[string, RecoveryAction], Result>,
  /**
   * Reset the transient single-flight/concurrency guards (governance) — mid-session
   * recovery if a trap leaked `reconcile_running` / the verification counter (Drop
   * does not run on an IC trap). Does NOT touch the in-flight withdrawal slot.
   */
  'reset_runtime_guards' : ActorMethod<[], Result_2>,
  'resume' : ActorMethod<[], Result_2>,
  /**
   * Burn ckXRP and withdraw native XRP. Requires a prior `icrc2_approve` of the
   * minter for `amount`. Returns a withdrawal id to poll; the burn + XRPL Payment
   * are driven asynchronously (idempotently) by the withdrawal engine.
   */
  'withdraw_xrp' : ActorMethod<[WithdrawArg], Result_5>,
  'xrp_transform_account' : ActorMethod<[TransformArgs], HttpResponse>,
  'xrp_transform_server' : ActorMethod<[TransformArgs], HttpResponse>,
  'xrp_transform_submit' : ActorMethod<[TransformArgs], HttpResponse>,
  'xrp_transform_tx' : ActorMethod<[TransformArgs], HttpResponse>,
}
export declare const idlFactory: IDL.InterfaceFactory;
export declare const init: (args: { IDL: typeof IDL }) => IDL.Type[];
