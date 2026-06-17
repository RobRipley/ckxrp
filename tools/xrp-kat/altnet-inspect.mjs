// Inspect altnet state for the ckXRP custody account + a destination, to diagnose
// the withdrawal. Usage: node altnet-inspect.mjs <custody> <destination>
import { Client } from 'xrpl';

const CUSTODY = process.argv[2];
const DEST = process.argv[3];
const client = new Client('wss://s.altnet.rippletest.net:51233');
await client.connect();
try {
  const ci = await client.request({ command: 'account_info', account: CUSTODY, ledger_index: 'validated' });
  console.log('CUSTODY', CUSTODY, 'balance', ci.result.account_data.Balance, 'sequence', ci.result.account_data.Sequence);
  const di = await client.request({ command: 'account_info', account: DEST, ledger_index: 'validated' });
  console.log('DEST', DEST, 'balance', di.result.account_data.Balance);

  // Recent transactions on custody (most recent first).
  const tx = await client.request({ command: 'account_tx', account: CUSTODY, ledger_index_min: -1, ledger_index_max: -1, limit: 8 });
  for (const t of tx.result.transactions) {
    const x = t.tx_json || t.tx;
    const meta = t.meta;
    console.log(
      'TX', t.hash || (x && x.hash),
      '| type', x && x.TransactionType,
      '| seq', x && x.Sequence,
      '| dest', x && x.Destination,
      '| amount', x && x.Amount,
      '| result', meta && meta.TransactionResult,
      '| delivered', meta && meta.delivered_amount,
      '| validated', t.validated
    );
  }
} finally {
  await client.disconnect();
}
