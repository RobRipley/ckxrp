export const idlFactory = ({ IDL }) => {
  const InitArg = IDL.Record({
    'ledger_id' : IDL.Principal,
    'min_deposit_drops' : IDL.Opt(IDL.Nat),
    'schnorr_key_name' : IDL.Opt(IDL.Text),
    'governance_principal' : IDL.Principal,
    'fee_drops' : IDL.Opt(IDL.Nat64),
  });
  const Result = IDL.Variant({ 'Ok' : IDL.Text, 'Err' : IDL.Text });
  const DepositInfo = IDL.Record({
    'custody_address' : IDL.Text,
    'destination_tag' : IDL.Nat32,
  });
  const Result_1 = IDL.Variant({ 'Ok' : DepositInfo, 'Err' : IDL.Text });
  const MinterInfo = IDL.Record({
    'decimals' : IDL.Nat8,
    'quarantined_drops' : IDL.Nat,
    'custody_address' : IDL.Opt(IDL.Text),
    'registered_tags' : IDL.Nat64,
    'event_count' : IDL.Nat64,
    'ledger_id' : IDL.Principal,
    'halt_reason' : IDL.Opt(IDL.Text),
    'min_deposit_drops' : IDL.Nat,
    'consecutive_breaches' : IDL.Nat32,
    'halted' : IDL.Bool,
    'fee_drops' : IDL.Nat64,
    'operator_hold' : IDL.Bool,
    'derived_supply' : IDL.Nat,
  });
  const ReconcileVerdict = IDL.Variant({
    'Ok' : IDL.Null,
    'SupplyMismatch' : IDL.Record({ 'derived' : IDL.Nat, 'ledger' : IDL.Nat }),
    'UnderBacked' : IDL.Record({ 'shortfall' : IDL.Nat }),
    'UnexplainedSurplus' : IDL.Record({ 'surplus' : IDL.Nat }),
  });
  const ReconcileSnapshot = IDL.Record({
    'ledger_index' : IDL.Nat32,
    'custody_balance' : IDL.Nat,
    'pending_mints' : IDL.Nat,
    'ledger_supply' : IDL.Nat,
    'operator_capital' : IDL.Nat,
    'quarantined' : IDL.Nat,
    'owed_unsent_withdrawals' : IDL.Nat,
    'derived_supply' : IDL.Nat,
  });
  const ReserveObservation = IDL.Record({
    'verdict' : ReconcileVerdict,
    'observed_at_nanos' : IDL.Nat64,
    'tolerance_drops' : IDL.Nat,
    'inputs' : ReconcileSnapshot,
    'ledger_first_observed_at_nanos' : IDL.Nat64,
  });
  const ReserveSourceMode = IDL.Variant({
    'PairedSources' : IDL.Null,
    'SingleSource' : IDL.Null,
  });
  const ReserveEvidenceStatus = IDL.Variant({
    'Disputed' : IDL.Null,
    'Stale' : IDL.Null,
    'NoObservation' : IDL.Null,
    'Unavailable' : IDL.Null,
    'Observed' : IDL.Null,
  });
  const ReserveSnapshot = IDL.Record({
    'last_completed' : IDL.Opt(ReserveObservation),
    'last_attempt_at_nanos' : IDL.Opt(IDL.Nat64),
    'source_mode' : ReserveSourceMode,
    'halted' : IDL.Bool,
    'evidence_status' : ReserveEvidenceStatus,
  });
  const WithdrawalState = IDL.Variant({
    'Burned' : IDL.Record({ 'block' : IDL.Nat64 }),
    'Failed' : IDL.Record({ 'reason' : IDL.Text }),
    'Refunded' : IDL.Record({ 'block' : IDL.Nat64 }),
    'Confirmed' : IDL.Record({
      'ledger_index' : IDL.Nat32,
      'tx_hash' : IDL.Text,
    }),
    'Requested' : IDL.Null,
    'Submitted' : IDL.Record({
      'attempts' : IDL.Nat32,
      'local_tx_hash' : IDL.Text,
      'last_ledger_sequence' : IDL.Nat32,
      'sequence' : IDL.Nat32,
    }),
  });
  const WithdrawalView = IDL.Record({
    'id' : IDL.Nat64,
    'destination' : IDL.Text,
    'destination_tag' : IDL.Opt(IDL.Nat32),
    'state' : WithdrawalState,
    'amount' : IDL.Nat,
  });
  const Result_2 = IDL.Variant({ 'Ok' : IDL.Null, 'Err' : IDL.Text });
  const QuarantineView = IDL.Record({
    'resolved' : IDL.Bool,
    'source' : IDL.Opt(IDL.Text),
    'destination_tag' : IDL.Opt(IDL.Nat32),
    'tx_hash' : IDL.Text,
    'drops' : IDL.Nat,
    'reason' : IDL.Text,
  });
  const Result_3 = IDL.Variant({
    'Ok' : IDL.Vec(QuarantineView),
    'Err' : IDL.Text,
  });
  const NotifyResult = IDL.Variant({
    'Rejected' : IDL.Record({ 'reason' : IDL.Text }),
    'Minted' : IDL.Record({ 'block' : IDL.Nat64, 'drops' : IDL.Nat }),
    'Quarantined' : IDL.Record({ 'reason' : IDL.Text }),
    'Pending' : IDL.Null,
  });
  const Result_4 = IDL.Variant({ 'Ok' : NotifyResult, 'Err' : IDL.Text });
  const RecoveryAction = IDL.Variant({
    'AttributeAndMint' : IDL.Record({
      'owner' : IDL.Principal,
      'subaccount' : IDL.Opt(IDL.Vec(IDL.Nat8)),
    }),
    'RefundToSource' : IDL.Null,
  });
  const WithdrawArg = IDL.Record({
    'destination' : IDL.Text,
    'destination_tag' : IDL.Opt(IDL.Nat32),
    'amount' : IDL.Nat,
  });
  const WithdrawResult = IDL.Record({ 'withdrawal_id' : IDL.Nat64 });
  const Result_5 = IDL.Variant({ 'Ok' : WithdrawResult, 'Err' : IDL.Text });
  const HttpHeader = IDL.Record({ 'value' : IDL.Text, 'name' : IDL.Text });
  const HttpResponse = IDL.Record({
    'status' : IDL.Nat,
    'body' : IDL.Vec(IDL.Nat8),
    'headers' : IDL.Vec(HttpHeader),
  });
  const TransformArgs = IDL.Record({
    'context' : IDL.Vec(IDL.Nat8),
    'response' : HttpResponse,
  });
  return IDL.Service({
    'drive_withdrawals' : IDL.Func([], [Result], []),
    'force_reconcile' : IDL.Func([], [Result], []),
    'get_deposit_info' : IDL.Func([IDL.Opt(IDL.Vec(IDL.Nat8))], [Result_1], []),
    'get_minter_info' : IDL.Func([], [MinterInfo], ['query']),
    'get_reserve_snapshot' : IDL.Func([], [ReserveSnapshot], ['query']),
    'get_withdrawal_status' : IDL.Func(
        [IDL.Nat64],
        [IDL.Opt(WithdrawalView)],
        ['query'],
      ),
    'halt' : IDL.Func([IDL.Text], [Result_2], []),
    'list_quarantine' : IDL.Func([IDL.Nat32], [Result_3], ['query']),
    'notify_deposit' : IDL.Func([IDL.Text], [Result_4], []),
    'recover_quarantine' : IDL.Func([IDL.Text, RecoveryAction], [Result], []),
    'reset_runtime_guards' : IDL.Func([], [Result_2], []),
    'resume' : IDL.Func([], [Result_2], []),
    'withdraw_xrp' : IDL.Func([WithdrawArg], [Result_5], []),
    'xrp_transform_account' : IDL.Func(
        [TransformArgs],
        [HttpResponse],
        ['query'],
      ),
    'xrp_transform_server' : IDL.Func(
        [TransformArgs],
        [HttpResponse],
        ['query'],
      ),
    'xrp_transform_submit' : IDL.Func(
        [TransformArgs],
        [HttpResponse],
        ['query'],
      ),
    'xrp_transform_tx' : IDL.Func([TransformArgs], [HttpResponse], ['query']),
  });
};
export const init = ({ IDL }) => {
  const InitArg = IDL.Record({
    'ledger_id' : IDL.Principal,
    'min_deposit_drops' : IDL.Opt(IDL.Nat),
    'schnorr_key_name' : IDL.Opt(IDL.Text),
    'governance_principal' : IDL.Principal,
    'fee_drops' : IDL.Opt(IDL.Nat64),
  });
  return [InitArg];
};
