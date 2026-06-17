// One-off: fund a wallet from the XRPL altnet faucet, seed the ckXRP custody
// account with operator reserve (no tag → not a deposit), then send a tagged
// deposit. Prints JSON with the deposit tx hash for `notify_deposit`.
//   node altnet-deposit.mjs <custody_address> <destination_tag> [deposit_drops]
import { Client } from 'xrpl';

const CUSTODY = process.argv[2];
const TAG = parseInt(process.argv[3] || '1', 10);
const DEPOSIT_DROPS = process.argv[4] || '10000000'; // 10 XRP
const SEED_DROPS = '10000000'; // 10 XRP operator reserve (not notified)

const client = new Client('wss://s.altnet.rippletest.net:51233');
await client.connect();
try {
  const { wallet } = await client.fundWallet();
  console.error('funded wallet:', wallet.address);

  const seed = await client.submitAndWait(
    { TransactionType: 'Payment', Account: wallet.address, Destination: CUSTODY, Amount: SEED_DROPS },
    { wallet }
  );
  console.error('seed (activation):', seed.result.hash, seed.result.meta.TransactionResult);

  const dep = await client.submitAndWait(
    {
      TransactionType: 'Payment',
      Account: wallet.address,
      Destination: CUSTODY,
      Amount: DEPOSIT_DROPS,
      DestinationTag: TAG,
    },
    { wallet }
  );
  console.error('deposit:', dep.result.hash, dep.result.meta.TransactionResult);

  console.log(
    JSON.stringify({
      funded: wallet.address,
      seedHash: seed.result.hash,
      depositHash: dep.result.hash,
      depositResult: dep.result.meta.TransactionResult,
      deliveredDrops: dep.result.meta.delivered_amount,
    })
  );
} finally {
  await client.disconnect();
}
