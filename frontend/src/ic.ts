import { AuthClient } from "@dfinity/auth-client";
import { Actor, AnonymousIdentity, HttpAgent, type Identity, type QueryCallRejectedError } from "@dfinity/agent";
import { idlFactory as minterIdl } from "declarations/ckxrp_minter/ckxrp_minter.did.js";
import { idlFactory as ledgerIdl } from "declarations/ckxrp_ledger/ckxrp_ledger.did.js";
import type { _SERVICE as MinterService } from "declarations/ckxrp_minter/ckxrp_minter.did";
import type { _SERVICE as LedgerService } from "declarations/ckxrp_ledger/ckxrp_ledger.did";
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

function minterFor(agent: HttpAgent) {
  return Actor.createActor<MinterService>(minterIdl, { agent, canisterId: MINTER_ID });
}

function ledgerFor(agent: HttpAgent) {
  return Actor.createActor<LedgerService>(ledgerIdl, { agent, canisterId: LEDGER_ID });
}

export async function actorsFor(identity: Identity): Promise<Actors> {
  const agent = await agentFor(identity);
  return { minter: minterFor(agent), ledger: ledgerFor(agent) };
}

export async function readReserveSnapshot() {
  const agent = await agentFor(new AnonymousIdentity());
  try {
    return { kind: "snapshot" as const, snapshot: await minterFor(agent).get_reserve_snapshot() };
  } catch (error) {
    // Agent 2.x can discard the rejection subclass prototype while preserving its fields.
    const rejection = error instanceof Error ? error as Partial<QueryCallRejectedError> : null;
    if (rejection?.type === "query" && rejection.methodName === "get_reserve_snapshot" &&
      rejection.result?.error_code === "IC0536") {
      return { kind: "unsupported" as const };
    }
    throw error;
  }
}
