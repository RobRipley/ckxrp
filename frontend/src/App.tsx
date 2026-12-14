import { useCallback, useEffect, useRef, useState } from "react";
import { Principal } from "@dfinity/principal";
import type { Identity } from "@dfinity/agent";
import { AuthClient } from "@dfinity/auth-client";
import type { Result_4 as NotifyResponse } from "declarations/ckxrp_minter/ckxrp_minter.did";
import { actorsFor, login, makeAuthClient, type Actors } from "./ic";
import { MINTER_ID } from "./config";
import { dropsToXrp, shortPrincipal, xrpToDrops } from "./format";
import { Rail, type RailStatus } from "./Rail";
import { ReservePanel } from "./ReservePanel";

type Dir = "mint" | "withdraw";

type DepositInfo = { custody_address: string; destination_tag: number };
type MinterInfo = {
  custody_address: [] | [string];
  fee_drops: bigint;
  min_deposit_drops: bigint;
  halted: boolean;
  halt_reason: [] | [string];
  operator_hold: boolean;
};

type RailState = { stage: number; status: RailStatus; text: string; hash?: string };
const IDLE: Record<Dir, RailState> = {
  mint: { stage: 0, status: "idle", text: "Awaiting a deposit to verify." },
  withdraw: { stage: 0, status: "idle", text: "Enter an amount and destination." },
};

// Local-only design harness wiring (see the `?preview` branch below).
const PREVIEW =
  import.meta.env.VITE_DFX_NETWORK !== "ic" &&
  typeof location !== "undefined" &&
  new URLSearchParams(location.search).has("preview");
const MOCK_PRINCIPAL = "snqlb-vmhdk-wt4bt-p3ebn-2flsj-fkifp-ds444-e2jxi-snshq-ynobc-2qe";
const MOCK_IDENTITY = { getPrincipal: () => ({ toText: () => MOCK_PRINCIPAL }) };
const MOCK_INFO = {
  custody_address: ["rsPWzGL17NNof4jVifFfw8GwPzTDsQeLDi"],
  fee_drops: 10n,
  min_deposit_drops: 1_000_000n,
  halted: false,
  halt_reason: [],
  operator_hold: false,
} as MinterInfo;
const MOCK_DEPOSIT = { custody_address: "rsPWzGL17NNof4jVifFfw8GwPzTDsQeLDi", destination_tag: 1 };
const STUB_ACTORS = {
  minter: new Proxy({}, { get: () => () => new Promise(() => {}) }),
  ledger: new Proxy({}, { get: () => () => new Promise(() => {}) }),
} as unknown as Actors;

export default function App() {
  const [auth, setAuth] = useState<AuthClient | null>(null);
  const [identity, setIdentity] = useState<Identity | null>(null);
  const [actors, setActors] = useState<Actors | null>(null);
  const [principal, setPrincipal] = useState<string>("");

  const [info, setInfo] = useState<MinterInfo | null>(null);
  const [deposit, setDeposit] = useState<DepositInfo | null>(null);
  const [depositErr, setDepositErr] = useState<string | null>(null);
  const [depositHash, setDepositHash] = useState("");
  const [nextDepositCheckAt, setNextDepositCheckAt] = useState(0);
  const [balance, setBalance] = useState<bigint>(0n);
  const [fee, setFee] = useState<bigint>(10n);

  const [dir, setDir] = useState<Dir>("mint");
  const [rail, setRail] = useState<RailState>(IDLE.mint);

  // a token that invalidates stale poll loops when the user acts again / switches
  const opRef = useRef(0);

  useEffect(() => {
    // Local-only design harness: `?preview` renders the console with mock data and
    // stub actors (no II, no live calls). Never reachable on mainnet.
    if (PREVIEW) {
      setIdentity(MOCK_IDENTITY as unknown as Identity);
      setActors(STUB_ACTORS);
      setPrincipal(MOCK_PRINCIPAL);
      setInfo(MOCK_INFO);
      setDeposit(MOCK_DEPOSIT);
      setBalance(12_500_000n);
      setFee(10n);
      setRail({
        stage: 2,
        status: "flight",
        text: "Submitted to the XRP Ledger (attempt 1). Awaiting validation…",
        hash: "5A1B2C3D4E5F60718293A4B5C6D7E8F90112233445566778899AABBCCDDEEFF0",
      });
      return;
    }
    makeAuthClient().then(async (a) => {
      setAuth(a);
      if (await a.isAuthenticated()) await onAuthed(a);
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  async function onAuthed(a: AuthClient) {
    const id = a.getIdentity();
    const ac = await actorsFor(id);
    setIdentity(id);
    setActors(ac);
    setPrincipal(id.getPrincipal().toText());
    await refresh(ac, id);
  }

  const refresh = useCallback(
    async (ac: Actors, id: Identity) => {
      const op = opRef.current;
      const [mi, di, bal, f] = await Promise.all([
        ac.minter.get_minter_info() as Promise<MinterInfo>,
        ac.minter.get_deposit_info([]) as Promise<{ Ok?: DepositInfo; Err?: string }>,
        ac.ledger.icrc1_balance_of({
          owner: id.getPrincipal(),
          subaccount: [],
        }) as Promise<bigint>,
        ac.ledger.icrc1_fee() as Promise<bigint>,
      ]);
      if (opRef.current !== op) return; // logged out / switched while loading
      setInfo(mi);
      if (di.Ok) {
        setDeposit(di.Ok);
        setDepositErr(null);
      } else if (di.Err) {
        setDepositErr(di.Err);
      }
      setBalance(bal);
      setFee(f);
    },
    [],
  );

  // Post-action refresh: never let a transient query failure look like the action failed.
  const reloadBalance = useCallback(async () => {
    if (!actors || !identity) return;
    const op = opRef.current;
    try {
      const [bal, mi] = await Promise.all([
        actors.ledger.icrc1_balance_of({
          owner: identity.getPrincipal(),
          subaccount: [],
        }) as Promise<bigint>,
        actors.minter.get_minter_info() as Promise<MinterInfo>,
      ]);
      if (opRef.current !== op) return;
      setBalance(bal);
      setInfo(mi);
    } catch (e) {
      console.warn("balance refresh failed", e);
    }
  }, [actors, identity]);

  async function doLogin() {
    if (!auth) return;
    await login(auth);
    await onAuthed(auth);
  }
  async function doLogout() {
    if (!auth) return;
    opRef.current++;
    await auth.logout();
    setIdentity(null);
    setActors(null);
    setPrincipal("");
    setInfo(null);
    setDeposit(null);
    setDepositHash("");
    setNextDepositCheckAt(0);
    setBalance(0n);
  }

  function switchDir(d: Dir) {
    if (d === dir) return;
    opRef.current++; // cancel any in-flight polling from the other side
    setDir(d);
    setRail(IDLE[d]);
  }

  const custody = deposit?.custody_address ?? (info?.custody_address?.[0] || "");

  if (!identity) {
    return (
      <>
        <Gate onLogin={doLogin} busy={!auth} />
        <div className="public-reserve"><ReservePanel /></div>
      </>
    );
  }

  return (
    <div className="console">
      <div className="topbar">
        <div className="wordmark">
          <span>
            <span className="ck">ck</span>XRP
          </span>
          <span className="tag">bridge console</span>
        </div>
        <div className="who">
          <span className="dot" />
          <span title={principal}>{shortPrincipal(principal)}</span>
          <button className="copy" onClick={doLogout}>
            sign out
          </button>
        </div>
      </div>

      {info?.halted && (
        <div className="note bad" style={{ marginBottom: 18 }}>
          ⚠ Minter halted{info.halt_reason?.[0] ? ` — ${info.halt_reason[0]}` : ""}. Minting and
          withdrawals are paused.
        </div>
      )}

      <Readout balance={balance} />
      <ReservePanel preview={PREVIEW} />

      <div className="dir">
        <button className={dir === "mint" ? "active" : ""} onClick={() => switchDir("mint")}>
          Deposit → Mint
        </button>
        <button
          className={dir === "withdraw" ? "active" : ""}
          onClick={() => switchDir("withdraw")}
        >
          Burn → Withdraw
        </button>
      </div>

      <Rail
        direction={dir}
        stage={rail.stage}
        status={rail.status}
        statusText={rail.text}
        hash={rail.hash}
        custodyAddress={custody}
        counterparty={dir === "mint" ? "your wallet" : undefined}
      />

      {dir === "mint" ? (
        <MintPanel
          actors={actors!}
          custody={custody}
          tag={deposit?.destination_tag}
          depositErr={depositErr}
          hash={depositHash}
          setHash={setDepositHash}
          nextCheckAt={nextDepositCheckAt}
          setNextCheckAt={setNextDepositCheckAt}
          opRef={opRef}
          setRail={setRail}
          onMinted={reloadBalance}
        />
      ) : (
        <WithdrawPanel
          actors={actors!}
          balance={balance}
          fee={fee}
          minterFeeDrops={info?.fee_drops ?? 0n}
          opRef={opRef}
          setRail={setRail}
          onSettled={reloadBalance}
        />
      )}
    </div>
  );
}

/* ── balance instrument ──────────────────────────────────────────────────── */
function Readout({ balance }: { balance: bigint }) {
  const { whole, frac } = dropsToXrp(balance);
  return (
    <div className="readout">
      <div className="label">Your ckXRP balance</div>
      <div className="amount">
        <span className="whole">{whole}</span>
        {frac && <span className="frac">.{frac}</span>}
        <span className="unit">ckXRP</span>
      </div>
    </div>
  );
}

/* ── mint (deposit XRP → mint ckXRP) ─────────────────────────────────────── */
// guard.rs allows eight new verifications per caller per 60-second window.
// Start at most four checks in that window and leave room for other caller activity.
const DEPOSIT_CHECK_INTERVAL_MS = 15_000;
const DEPOSIT_AUTO_CHECKS = 9;
const DEPOSIT_HASH = /^[0-9a-f]{64}$/i;
const SAME_HASH_GUIDANCE = "Recheck the same transaction hash. Do not send XRP again.";

function MintPanel({
  actors,
  custody,
  tag,
  depositErr,
  hash,
  setHash,
  nextCheckAt,
  setNextCheckAt,
  opRef,
  setRail,
  onMinted,
}: {
  actors: Actors;
  custody: string;
  tag?: number;
  depositErr: string | null;
  hash: string;
  setHash: (hash: string) => void;
  nextCheckAt: number;
  setNextCheckAt: (time: number) => void;
  opRef: React.MutableRefObject<number>;
  setRail: (r: RailState) => void;
  onMinted: () => Promise<void>;
}) {
  const [checkState, setCheckState] = useState<"idle" | "checking" | "waiting">("idle");
  const [note, setNote] = useState<{ kind: string; text: string } | null>(null);
  const [clock, setClock] = useState(Date.now);
  const pollTimer = useRef<number | undefined>(undefined);
  const busy = checkState !== "idle";
  const coolingDown = clock < nextCheckAt;
  const validHash = DEPOSIT_HASH.test(hash.trim());

  useEffect(() => () => window.clearTimeout(pollTimer.current), []);

  useEffect(() => {
    const wait = nextCheckAt - Date.now();
    if (wait <= 0) {
      setClock(Date.now());
      return;
    }
    const timer = window.setTimeout(() => setClock(Date.now()), wait);
    return () => window.clearTimeout(timer);
  }, [nextCheckAt]);

  const copy = (s: string) => navigator.clipboard?.writeText(s);

  function pauseChecks(txHash: string, status: string, guidance = SAME_HASH_GUIDANCE) {
    setRail({ stage: 1, status: "idle", text: status, hash: txHash });
    setNote({ kind: "info", text: guidance });
    setCheckState("idle");
  }

  async function notify(currentOp: number, txHash: string, attempt: number) {
    if (opRef.current !== currentOp) return;
    setNextCheckAt(Date.now() + DEPOSIT_CHECK_INTERVAL_MS);
    setCheckState("checking");
    setRail({ stage: 1, status: "flight", text: "Checking the deposit transaction…", hash: txHash });

    let response: NotifyResponse;
    try {
      response = await actors.minter.notify_deposit(txHash);
    } catch {
      if (opRef.current === currentOp) {
        setNextCheckAt(Date.now() + DEPOSIT_CHECK_INTERVAL_MS);
        pauseChecks(txHash, "The deposit check did not return a result.");
      }
      return;
    }
    if (opRef.current !== currentOp) return;
    setNextCheckAt(Date.now() + DEPOSIT_CHECK_INTERVAL_MS);
    if ("Err" in response) {
      pauseChecks(
        txHash,
        "The minter could not complete the deposit check.",
        `${response.Err.replace(/[.!?]$/, "")}. ${SAME_HASH_GUIDANCE}`,
      );
      return;
    }
    const r = response.Ok;
    if ("Minted" in r) {
      const { whole, frac } = dropsToXrp(r.Minted.drops);
      setRail({
        stage: 3,
        status: "ok",
        text: `Minted ${whole}${frac ? `.${frac}` : ""} ckXRP at block ${r.Minted.block}.`,
        hash: txHash,
      });
      setNote({ kind: "ok", text: `Credited ${whole}${frac ? `.${frac}` : ""} ckXRP.` });
      setCheckState("idle");
      await onMinted();
    } else if ("Pending" in r) {
      if (attempt >= DEPOSIT_AUTO_CHECKS) {
        pauseChecks(txHash, "Deposit still pending. Automatic checks paused.");
        return;
      }
      setRail({
        stage: 1,
        status: "flight",
        text: "Deposit pending. Checking the same transaction again in about 15 seconds.",
        hash: txHash,
      });
      setNote({ kind: "info", text: "Keep the original transaction hash. Do not send XRP again." });
      setCheckState("waiting");
      pollTimer.current = window.setTimeout(
        () => void notify(currentOp, txHash, attempt + 1),
        DEPOSIT_CHECK_INTERVAL_MS,
      );
    } else if ("Quarantined" in r) {
      setRail({ stage: 2, status: "bad", text: `Quarantined: ${r.Quarantined.reason}`, hash: txHash });
      setNote({ kind: "bad", text: `Held for governance: ${r.Quarantined.reason}` });
      setCheckState("idle");
    } else if ("Rejected" in r) {
      setRail({ stage: 1, status: "bad", text: `Rejected: ${r.Rejected.reason}`, hash: txHash });
      setNote({ kind: "bad", text: r.Rejected.reason });
      setCheckState("idle");
    }
  }

  function onNotify() {
    if (busy || !validHash || Date.now() < nextCheckAt) return;
    const tx = hash.trim().toUpperCase();
    const op = ++opRef.current;
    setHash(tx);
    setNote(null);
    void notify(op, tx, 1);
  }

  return (
    <div className="panel">
      <div className="field">
        <label>1 — Custody address for a new deposit</label>
        <div className="addr">
          <code>{custody || "deriving custody address…"}</code>
          <button className="copy" onClick={() => copy(custody)} disabled={!custody}>
            copy
          </button>
        </div>
      </div>

      <div className="field">
        <label>2 — Include this destination tag (routes the deposit to you)</label>
        <div className="ticket">
          <div>
            <div className="meta">destination tag</div>
            <div className="tagnum">{tag ?? "…"}</div>
          </div>
          <button className="copy" onClick={() => tag != null && copy(String(tag))} disabled={tag == null}>
            copy
          </button>
        </div>
        {depositErr && (
          <div className="note bad" style={{ marginTop: 10 }}>
            Could not allocate your deposit tag: {depositErr}. Do not send funds without a tag — try
            reloading.
          </div>
        )}
      </div>

      <p className="hint">
        For a new payment, use the custody address and <b>destination tag</b> above.
        If you already sent XRP, check the original transaction hash below.
      </p>

      <div className="field">
        <label htmlFor="deposit-hash">3 — Deposit transaction hash</label>
        <input
          id="deposit-hash"
          className="input"
          placeholder="A1B2C3… (64-hex XRPL tx hash)"
          value={hash}
          onChange={(e) => setHash(e.target.value)}
          readOnly={busy}
          spellCheck={false}
        />
        {hash.trim() && !validHash && <p className="hint">Enter the 64-character hexadecimal hash.</p>}
      </div>

      <button className="btn" onClick={onNotify} disabled={busy || coolingDown || !validHash}>
        {checkState === "checking" ? "Checking deposit…" :
          checkState === "waiting" ? "Waiting to recheck…" :
          note?.kind === "info" ? "Recheck deposit" : "Check deposit"}
      </button>

      {note && (
        <div className={`note ${note.kind}`} role="status">
          {note.text}
          {!busy && coolingDown && note.kind === "info" && " Recheck available after the 15-second pause."}
        </div>
      )}
    </div>
  );
}

/* ── withdraw (burn ckXRP → native XRP) ──────────────────────────────────── */
function WithdrawPanel({
  actors,
  balance,
  fee,
  minterFeeDrops,
  opRef,
  setRail,
  onSettled,
}: {
  actors: Actors;
  balance: bigint;
  fee: bigint;
  minterFeeDrops: bigint;
  opRef: React.MutableRefObject<number>;
  setRail: (r: RailState) => void;
  onSettled: () => Promise<void>;
}) {
  const [amount, setAmount] = useState("");
  const [dest, setDest] = useState("");
  const [tag, setTag] = useState("");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState<{ kind: string; text: string } | null>(null);

  // The approve op debits `fee` from the balance, so the burnable amount is balance − fee.
  const maxDrops = balance > fee ? balance - fee : 0n;
  const drops = xrpToDrops(amount);
  const destOk = /^r[1-9A-HJ-NP-Za-km-z]{24,34}$/.test(dest.trim());
  const tagNum = tag.trim() === "" ? null : Number(tag.trim());
  const tagOk =
    tagNum === null || (Number.isInteger(tagNum) && tagNum >= 0 && tagNum <= 4_294_967_295);
  const fundsOk = drops != null && drops > 0n && drops <= maxDrops;
  const canSubmit = !busy && fundsOk && destOk && tagOk;

  async function poll(currentOp: number, id: bigint, attempt: number) {
    const opt = (await actors.minter.get_withdrawal_status(id)) as Array<any>;
    if (opRef.current !== currentOp) return;
    const view = opt[0];
    if (!view) {
      if (attempt < 60) setTimeout(() => poll(currentOp, id, attempt + 1), 4000);
      return;
    }
    const st = view.state;
    if ("Requested" in st) {
      setRail({ stage: 1, status: "flight", text: "Burning ckXRP (committing the obligation)…" });
    } else if ("Burned" in st) {
      setRail({ stage: 2, status: "flight", text: `Burned at block ${st.Burned.block}. Signing the XRPL payment…` });
    } else if ("Submitted" in st) {
      setRail({
        stage: 2,
        status: "flight",
        text: `Submitted to the XRP Ledger (attempt ${st.Submitted.attempts}). Awaiting validation…`,
        hash: st.Submitted.local_tx_hash,
      });
    } else if ("Confirmed" in st) {
      setRail({
        stage: 3,
        status: "ok",
        text: `Delivered in ledger ${st.Confirmed.ledger_index}.`,
        hash: st.Confirmed.tx_hash,
      });
      setNote({ kind: "ok", text: "XRP delivered. Obligation discharged." });
      setBusy(false);
      await onSettled();
      return;
    } else if ("Refunded" in st) {
      setRail({ stage: 1, status: "flight", text: `Undeliverable — re-minted to you at block ${st.Refunded.block}.` });
      setNote({ kind: "info", text: "Destination was undeliverable; your ckXRP was returned." });
      setBusy(false);
      await onSettled();
      return;
    } else if ("Failed" in st) {
      setRail({ stage: 2, status: "bad", text: `Stuck: ${st.Failed.reason}` });
      setNote({ kind: "bad", text: `Needs operator: ${st.Failed.reason}` });
      setBusy(false);
      return;
    }
    if (attempt < 90) setTimeout(() => poll(currentOp, id, attempt + 1), 4000);
    else setBusy(false);
  }

  async function onWithdraw() {
    if (!canSubmit || drops == null) return;
    const op = ++opRef.current;
    setBusy(true);
    setNote(null);
    try {
      setRail({ stage: 1, status: "flight", text: "Approving the minter to burn your ckXRP…" });
      const approve = (await actors.ledger.icrc2_approve({
        from_subaccount: [],
        spender: { owner: Principal.fromText(MINTER_ID), subaccount: [] },
        amount: drops + fee,
        expected_allowance: [],
        expires_at: [],
        fee: [],
        memo: [],
        created_at_time: [],
      })) as { Ok?: bigint; Err?: any };
      if (opRef.current !== op) return;
      if (approve.Err) {
        setRail({ stage: 1, status: "bad", text: `Approve failed: ${JSON.stringify(approve.Err)}` });
        setBusy(false);
        return;
      }

      setRail({ stage: 1, status: "flight", text: "Submitting withdrawal…" });
      const res = (await actors.minter.withdraw_xrp({
        destination: dest.trim(),
        destination_tag: tagNum === null ? [] : [tagNum],
        amount: drops,
      })) as { Ok?: { withdrawal_id: bigint }; Err?: string };
      if (opRef.current !== op) return;
      if (res.Err) {
        setRail({ stage: 1, status: "bad", text: `Rejected: ${res.Err}` });
        setNote({ kind: "bad", text: res.Err });
        setBusy(false);
        return;
      }
      const id = res.Ok!.withdrawal_id;
      setRail({ stage: 2, status: "flight", text: `Withdrawal #${id} accepted. The engine is delivering it…` });
      await onSettled();
      await poll(op, id, 1);
    } catch (e: any) {
      if (opRef.current !== op) return;
      setRail({ stage: 1, status: "bad", text: `Call failed: ${e?.message ?? e}` });
      setBusy(false);
    }
  }

  const maxX = dropsToXrp(maxDrops);
  return (
    <div className="panel">
      <div className="field">
        <label>Amount to withdraw</label>
        <input
          className="input amount-in"
          placeholder="0.000000"
          value={amount}
          onChange={(e) => setAmount(e.target.value)}
          inputMode="decimal"
          spellCheck={false}
        />
        <p className="hint" style={{ margin: "8px 0 0" }}>
          withdrawable{" "}
          <b
            style={{ cursor: "pointer", textDecoration: "underline dotted" }}
            onClick={() => {
              const m = dropsToXrp(maxDrops);
              setAmount(maxDrops === 0n ? "" : `${m.whole.replace(/,/g, "")}${m.frac ? `.${m.frac}` : ""}`);
            }}
            title="use max"
          >
            {maxX.whole}{maxX.frac ? `.${maxX.frac}` : ""} ckXRP
          </b>{" "}
          <span style={{ color: "var(--ink-faint)" }}>(after the ledger fee)</span>
          {amount && !fundsOk && drops != null && drops > maxDrops && (
            <span style={{ color: "var(--halted)" }}> — exceeds withdrawable balance</span>
          )}
          {amount && drops == null && (
            <span style={{ color: "var(--halted)" }}> — invalid amount (max 6 decimals)</span>
          )}
        </p>
      </div>

      <div className="field">
        <label>Destination XRPL address</label>
        <input
          className="input"
          placeholder="r… (classic address)"
          value={dest}
          onChange={(e) => setDest(e.target.value)}
          spellCheck={false}
        />
        {dest && !destOk && (
          <p className="hint" style={{ margin: "8px 0 0", color: "var(--halted)" }}>
            not a valid XRPL classic address
          </p>
        )}
      </div>

      <div className="field">
        <label>Destination tag (optional)</label>
        <input
          className="input"
          placeholder="e.g. exchange deposit tag — leave blank if none"
          value={tag}
          onChange={(e) => setTag(e.target.value)}
          inputMode="numeric"
          spellCheck={false}
        />
        {tag.trim() !== "" && !tagOk && (
          <p className="hint" style={{ margin: "8px 0 0", color: "var(--halted)" }}>
            tag must be a whole number between 0 and 4,294,967,295
          </p>
        )}
      </div>

      {fundsOk && drops != null && (
        <div className="ticket" style={{ marginBottom: 16 }}>
          <div>
            <div className="meta">destination receives</div>
            <div className="tagnum" style={{ fontSize: 20 }}>
              {(() => {
                const net = drops > minterFeeDrops ? drops - minterFeeDrops : 0n;
                const n = dropsToXrp(net);
                return `${n.whole}${n.frac ? `.${n.frac}` : ""} XRP`;
              })()}
            </div>
          </div>
          <div className="meta" style={{ textAlign: "right" }}>
            network fee
            <br />
            {minterFeeDrops.toString()} drops
          </div>
        </div>
      )}

      <p className="hint">
        Withdrawing approves the minter to burn your ckXRP, then a threshold-signed XRPL Payment
        delivers native XRP to your destination. The burn is the commit point; the engine drives
        delivery and you can watch it on the rail.
      </p>

      <button className="btn" onClick={onWithdraw} disabled={!canSubmit}>
        {busy ? <><span className="spin" /> &nbsp;Working…</> : "Burn ckXRP → withdraw XRP"}
      </button>

      {note && <div className={`note ${note.kind}`}>{note.text}</div>}
    </div>
  );
}

/* ── logged-out gate ─────────────────────────────────────────────────────── */
function Gate({ onLogin, busy }: { onLogin: () => void; busy: boolean }) {
  return (
    <div className="gate">
      <h1>
        <span className="ck">ck</span>XRP
      </h1>
      <p>
        Deposit native XRP into threshold-controlled custody to mint ckXRP on the Internet Computer.
        Burn ckXRP to withdraw native XRP.
      </p>
      <div className="crossing">
        <span className="x">XRP · XRPL</span> ⟶ [ custody ] ⟶ <span className="c">ckXRP · IC</span>
      </div>
      <button className="btn" onClick={onLogin} disabled={busy}>
        {busy ? <><span className="spin" /> &nbsp;Loading…</> : "Sign in with Internet Identity"}
      </button>
      <div className="disclaimer">
        Test deployment on the XRPL Testnet. Verify the custody address in-app before sending funds.
      </div>
    </div>
  );
}
