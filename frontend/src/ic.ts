import { AuthClient } from "@dfinity/auth-client";
import { Actor, HttpAgent, type Identity } from "@dfinity/agent";
import { idlFactory as minterIdl } from "declarations/ckxrp_minter/ckxrp_minter.did.js";
import { idlFactory as ledgerIdl } from "declarations/ckxrp_ledger/ckxrp_ledger.did.js";
import { HOST, II_URL, IS_LOCAL, LEDGER_ID, MINTER_ID } from "./config";

export async function makeAuthClient(): Promise<AuthClient> {
  return AuthClient.create({ idleOptions: { disableIdle: true } });
}

/** Open the Internet Identity window and resolve once authenticated. */
export function login(auth: AuthClient): Promise<void> {
  return new Promise((resolve, reject) => {
    auth.login({
      identityProvider: II_URL,
      // 7 days (nanoseconds).
      maxTimeToLive: 7n * 24n * 60n * 60n * 1_000_000_000n,
      onSuccess: () => resolve(),
      onError: (e) => reject(e ?? new Error("login failed")),
    });
  });
}

async function agentFor(identity: Identity): Promise<HttpAgent> {
  const agent = await HttpAgent.create({ identity, host: HOST });
  if (IS_LOCAL) {
    // Local replica root key is not embedded; fetch it to validate certificates.
    await agent.fetchRootKey();
  }
  return agent;
}

export type Actors = {
  minter: any;
  ledger: any;
};

export async function actorsFor(identity: Identity): Promise<Actors> {
  const agent = await agentFor(identity);
  const minter = Actor.createActor(minterIdl, { agent, canisterId: MINTER_ID });
  const ledger = Actor.createActor(ledgerIdl, { agent, canisterId: LEDGER_ID });
  return { minter, ledger };
}
