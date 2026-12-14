import { Actor, HttpAgent } from "@dfinity/agent";
import { AuthClient } from "@dfinity/auth-client";
import { IDL } from "@dfinity/candid";
import { Principal } from "@dfinity/principal";
import { idlFactory } from "declarations/ckxrp_minter/ckxrp_minter.did.js";

const fixtureHash = "A".repeat(64);
const custody = "Fixture custody (no XRPL address)";
const depositResponse = document.querySelector("#deposit-response");
const reserveResponse = document.querySelector("#reserve-response");
const fixture = { hash: fixtureHash, depositCalls: [], reserveCalls: [] };
window.ckxrpFixture = fixture;

let balance = 0n;
let recoveryAttempt = 0;
depositResponse.addEventListener("change", () => { recoveryAttempt = 0; });
document.querySelector("#fixture-hash").addEventListener("click", () => {
  const input = document.querySelector("#deposit-hash");
  if (!input || input.readOnly) return;
  const { set } = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
  set.call(input, fixtureHash);
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.focus();
});

const observation = {
  observed_at_nanos: 1_797_216_300_000_000_000n,
  ledger_first_observed_at_nanos: 1_797_216_270_000_000_000n,
  tolerance_drops: 0n,
  inputs: {
    ledger_index: 470_474,
    custody_balance: 12_750_000n,
    ledger_supply: 10_125_000n,
    derived_supply: 12_000_000n,
    pending_mints: 350_000n,
    operator_capital: 1_250_000n,
    quarantined: 500_000n,
    owed_unsent_withdrawals: 875_000n,
  },
  verdict: { Ok: null },
};
const shortfall = {
  ...observation,
  inputs: { ...observation.inputs, custody_balance: 12_250_000n },
  verdict: { UnderBacked: { shortfall: 500_000n } },
};

function snapshot(status, mode, lastCompleted, halted, lastAttempt = 1_797_216_301_000_000_000n) {
  return {
    evidence_status: { [status]: null },
    source_mode: { [mode]: null },
    last_attempt_at_nanos: lastAttempt === null ? [] : [lastAttempt],
    last_completed: lastCompleted ? [lastCompleted] : [],
    halted,
  };
}

const reserveFixtures = {
  observed: snapshot("Observed", "PairedSources", observation, false),
  short: snapshot("Observed", "SingleSource", shortfall, true),
  disputed: snapshot("Disputed", "PairedSources", shortfall, false, 1_797_216_361_000_000_000n),
  stale: snapshot("Stale", "PairedSources", observation, false),
  unavailable: snapshot("Unavailable", "PairedSources", observation, false, 1_797_216_361_000_000_000n),
  empty: snapshot("NoObservation", "SingleSource", null, true, null),
};

const [, reserveQuery] = idlFactory({ IDL })._fields.find(([name]) => name === "get_reserve_snapshot");
const offlineAgent = {
  fetchRootKey: async () => {},
  async query(_canister, { methodName, arg }) {
    if (methodName !== "get_reserve_snapshot" || new Uint8Array(arg).join(",") !== "68,73,68,76,0,0") {
      throw new Error(`Unexpected fixture query: ${methodName}`);
    }
    const scenario = reserveResponse.value;
    fixture.reserveCalls.push({ methodName, scenario });
    if (scenario === "transport") throw new Error("Simulated replica connection unavailable");
    if (scenario === "older") {
      return {
        status: "rejected",
        reject_code: 5,
        error_code: "IC0536",
        reject_message: "Canister has no query method 'get_reserve_snapshot'",
      };
    }
    return { status: "replied", reply: { arg: IDL.encode(reserveQuery.retTypes, [reserveFixtures[scenario]]) } };
  },
  async call() {
    throw new Error("The offline fixture does not send canister updates.");
  },
};

// Keep the real snapshot actor and Candid decoder. Supply only fixture replies.
HttpAgent.create = async () => offlineAgent;
AuthClient.create = async () => ({
  isAuthenticated: async () => true,
  getIdentity: () => ({ getPrincipal: () => Principal.fromUint8Array(Uint8Array.of(27, 27, 27)) }),
  login: () => {},
  logout: async () => {},
});

const createActor = Actor.createActor.bind(Actor);
Actor.createActor = (...args) => {
  const actor = createActor(...args);
  if ("get_reserve_snapshot" in actor) {
    actor.get_minter_info = async () => ({
      custody_address: [custody],
      fee_drops: 10n,
      min_deposit_drops: 1n,
      halted: false,
      halt_reason: [],
      operator_hold: false,
    });
    actor.get_deposit_info = async () => ({ Ok: { custody_address: custody, destination_tag: 17 } });
    actor.notify_deposit = async (hash) => {
      fixture.depositCalls.push({ hash, at: Date.now() });
      if (hash !== fixtureHash) return { Err: "Use the simulated transaction hash" };
      if (depositResponse.value === "rejected") return { Err: "Simulated minter unavailability" };
      if (depositResponse.value === "recover") {
        recoveryAttempt++;
        if (recoveryAttempt === 2) throw new Error("Simulated lost reply");
        if (recoveryAttempt >= 3) {
          balance = 8_000_000n;
          return { Ok: { Minted: { block: 37n, drops: balance } } };
        }
      }
      return { Ok: { Pending: null } };
    };
  }
  if ("icrc1_balance_of" in actor) {
    actor.icrc1_balance_of = async () => balance;
    actor.icrc1_fee = async () => 10n;
  }
  return actor;
};

void import("../src/main");
