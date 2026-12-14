import { useEffect, useRef, useState, type ReactNode } from "react";
import type {
  ReserveObservation,
  ReserveSnapshot,
} from "declarations/ckxrp_minter/ckxrp_minter.did";
import { MINTER_ID } from "./config";
import { dropsToXrp } from "./format";
import { readReserveSnapshot } from "./ic";

const BROWSER_CACHE_MS = 60_000;
const READ_TIMEOUT_MS = 8_000;

type SnapshotReading = { snapshot: ReserveSnapshot; receivedAt: number };
type ReadFailure = "unsupported" | "unavailable";

async function fetchSnapshot() {
  let timer: number | undefined;
  const timeout = new Promise<{ kind: "unavailable" }>((resolve) => {
    timer = window.setTimeout(() => resolve({ kind: "unavailable" }), READ_TIMEOUT_MS);
  });
  try {
    return await Promise.race([readReserveSnapshot(), timeout]);
  } catch {
    return { kind: "unavailable" as const };
  } finally {
    window.clearTimeout(timer);
  }
}

function evidenceMessage(snapshot: ReserveSnapshot | undefined, failure: ReadFailure | null, expired: boolean) {
  if (failure === "unsupported") {
    return { label: "Unsupported", text: "This minter version does not expose reserve snapshots." };
  }
  if (failure === "unavailable") {
    return { label: "Query unavailable", text: "The minter’s reserve snapshot could not be read." };
  }
  if (expired) {
    return { label: "Refresh needed", text: "The browser’s copy is older than one minute." };
  }
  if (!snapshot) {
    return { label: "Unknown", text: "Reserve evidence is available after a snapshot read." };
  }
  const status = snapshot.evidence_status;
  if ("Disputed" in status) {
    return { label: "Disputed", text: "The configured sources disagreed on the latest check." };
  }
  if ("Unavailable" in status) {
    return { label: "Unavailable", text: "The last reconciliation attempt lacked required evidence." };
  }
  if ("Stale" in status) {
    return { label: "Stale", text: "The minter reported stale XRP Ledger evidence." };
  }
  const observation = snapshot.last_completed[0];
  if ("NoObservation" in status || !observation) {
    return { label: "No snapshot", text: "The minter has no completed reserve observation." };
  }
  const verdict = observation.verdict;
  if ("UnderBacked" in verdict) {
    return { label: "Shortfall", text: "The recorded custody balance fell short of the obligations." };
  }
  if ("SupplyMismatch" in verdict) {
    return { label: "Supply mismatch", text: "The recorded ledger supply exceeded the minter’s event tally beyond tolerance." };
  }
  if ("UnexplainedSurplus" in verdict) {
    return { label: "Surplus", text: "The minter recorded an unexplained custody surplus." };
  }
  return { label: "Observed", text: "The minter’s recorded reconciliation was within tolerance." };
}

function Time({ millis }: { millis: number }) {
  const iso = new Date(millis).toISOString();
  return <time dateTime={iso}>{iso.slice(0, 10)} {iso.slice(11, 19)} UTC</time>;
}

function IcTime({ nanos }: { nanos: bigint }) {
  return <Time millis={Number(nanos / 1_000_000n)} />;
}

function Amount({ drops, unit = "XRP" }: { drops: bigint; unit?: "XRP" | "ckXRP" }) {
  const { whole, frac } = dropsToXrp(drops);
  return <>{whole}{frac && `.${frac}`} {unit}</>;
}

function ReserveRow({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div>
      <dt>{label}</dt>
      <dd>{children}</dd>
    </div>
  );
}

function Observation({ value, historical }: { value: ReserveObservation; historical: boolean }) {
  const { inputs, verdict } = value;
  const obligations = inputs.ledger_supply + inputs.operator_capital +
    inputs.quarantined + inputs.owed_unsent_withdrawals;

  return (
    <>
      <h3 className="reserve-observation">{historical ? "Historical observation" : "Recorded observation"}</h3>
      <dl className="reserve-grid">
        <ReserveRow label="Validated XRPL ledger">
          {inputs.ledger_index.toLocaleString("en-US")}
          <small>First seen <IcTime nanos={value.ledger_first_observed_at_nanos} /></small>
        </ReserveRow>
        <ReserveRow label="Custody read observed">
          <IcTime nanos={value.observed_at_nanos} />
        </ReserveRow>
        <ReserveRow label="Custody XRP balance"><Amount drops={inputs.custody_balance} /></ReserveRow>
        <ReserveRow label="Total reserve obligations"><Amount drops={obligations} /></ReserveRow>
        <ReserveRow label="ckXRP ledger supply"><Amount drops={inputs.ledger_supply} unit="ckXRP" /></ReserveRow>
        <ReserveRow label="Quarantined deposits"><Amount drops={inputs.quarantined} /></ReserveRow>
        <ReserveRow label="Withdrawals still owed"><Amount drops={inputs.owed_unsent_withdrawals} /></ReserveRow>
        <ReserveRow label="Operator reserve"><Amount drops={inputs.operator_capital} /></ReserveRow>
        <ReserveRow label="Recorded verdict">
          {"Ok" in verdict && <>Within tolerance <small>Tolerance <Amount drops={value.tolerance_drops} /></small></>}
          {"UnderBacked" in verdict && (
            <span className="reserve-halted"><Amount drops={verdict.UnderBacked.shortfall} /> shortfall</span>
          )}
          {"SupplyMismatch" in verdict && (
            <>Supply mismatch <small>Minter event tally <Amount drops={verdict.SupplyMismatch.derived} unit="ckXRP" /></small></>
          )}
          {"UnexplainedSurplus" in verdict && <><Amount drops={verdict.UnexplainedSurplus.surplus} /> unexplained surplus</>}
        </ReserveRow>
      </dl>
    </>
  );
}

export function ReservePanel({ preview = false }: { preview?: boolean }) {
  const [reading, setReading] = useState<SnapshotReading | null>(null);
  const [failure, setFailure] = useState<ReadFailure | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [now, setNow] = useState(Date.now);
  const started = useRef(false);
  const canRead = !preview && Boolean(MINTER_ID);
  const receivedAt = reading?.receivedAt;

  useEffect(() => {
    if (receivedAt === undefined) return;
    const wait = Math.max(0, receivedAt + BROWSER_CACHE_MS - Date.now());
    const timer = window.setTimeout(() => setNow(Date.now()), wait);
    return () => window.clearTimeout(timer);
  }, [receivedAt]);

  async function refresh() {
    started.current = true;
    setRefreshing(true);
    const result = await fetchSnapshot();
    if (result.kind === "snapshot") {
      const receivedAt = Date.now();
      setReading({ snapshot: result.snapshot, receivedAt });
      setNow(receivedAt);
      setFailure(null);
    } else {
      if (result.kind === "unsupported") setReading(null);
      setFailure(result.kind);
    }
    setRefreshing(false);
  }

  const expired = receivedAt !== undefined && now - receivedAt >= BROWSER_CACHE_MS;
  const snapshot = reading?.snapshot;
  const observation = snapshot?.last_completed[0];
  const historical = Boolean(failure || expired || (snapshot && !("Observed" in snapshot.evidence_status)));
  const evidence = refreshing && !snapshot && !failure
    ? { label: "Reading", text: "Requesting the minter’s reserve snapshot." }
    : evidenceMessage(snapshot, failure, expired);
  const haltIsHistorical = Boolean(failure || expired);
  const haltLabel = snapshot?.halted
    ? (haltIsHistorical ? "Last reported halted" : "Halted")
    : (haltIsHistorical ? "Last reported no halt" : "No halt reported");

  return (
    <details
      className="reserve"
      onToggle={(event) => {
        if (!event.currentTarget.open) return;
        setNow(Date.now());
        if (canRead && !started.current) void refresh();
      }}
    >
      <summary>
        <span>Reserve coverage</span>
        <span className="reserve-unknown">{evidence.label}</span>
      </summary>
      <div className="reserve-content">
        <p className="reserve-intro" role="status">
          {refreshing ? "Reading the minter…" :
            canRead ? evidence.text : "Reserve snapshots unavailable in this view."}
        </p>
        <div className="reserve-actions">
          <button type="button" className="copy" disabled={!canRead || refreshing} onClick={refresh}>
            Refresh snapshot
          </button>
        </div>
        <dl className="reserve-grid">
          <ReserveRow label="Custody verification mode">
            {snapshot ? ("PairedSources" in snapshot.source_mode ? "Paired XRPL sources" : "Single XRPL source") : "Unknown"}
          </ReserveRow>
          <ReserveRow label="Minter halt status">
            {snapshot ? (
              <span className={snapshot.halted ? "reserve-halted" : undefined}>
                {haltLabel}
              </span>
            ) : "Unknown"}
          </ReserveRow>
          {snapshot?.last_attempt_at_nanos[0] !== undefined && (
            <ReserveRow label="Latest reconciliation attempt">
              <IcTime nanos={snapshot.last_attempt_at_nanos[0]} />
            </ReserveRow>
          )}
          {receivedAt !== undefined && (
            <ReserveRow label="Snapshot received by browser"><Time millis={receivedAt} /></ReserveRow>
          )}
        </dl>
        {observation && <Observation value={observation} historical={historical} />}
        {snapshot && !observation && !("NoObservation" in snapshot.evidence_status) && (
          <p className="reserve-intro">No completed reserve observation is available.</p>
        )}
      </div>
    </details>
  );
}
