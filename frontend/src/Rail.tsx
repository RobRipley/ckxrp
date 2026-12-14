import { shortAddr, shortHash } from "./format";

export type RailStatus = "idle" | "flight" | "ok" | "bad";

export type RailProps = {
  direction: "mint" | "withdraw";
  /** 0 idle · 1 first leg lit · 2 custody reached · 3 delivered */
  stage: number;
  status: RailStatus;
  custodyAddress?: string;
  /** the XRPL-side counterparty (your sending wallet, or the withdraw destination) */
  counterparty?: string;
  statusText: string;
  hash?: string;
};

type NodeSpec = { name: string; sub: string; kind: "asset" | "chain" | "custody" };

// A node is "on" once value has reached or passed it.
function Node({ spec, on }: { spec: NodeSpec; on: boolean }) {
  const glyph = spec.kind === "asset" ? "✕" : spec.kind === "custody" ? "⛓" : "◆";
  return (
    <div className={`node${on ? " on" : ""}${spec.kind === "asset" ? " asset" : ""}`}>
      <div className="ring">{glyph}</div>
      <div className="name">{spec.name}</div>
      <div className="sub">{spec.sub}</div>
    </div>
  );
}

function Seg({ active, done }: { active: boolean; done: boolean }) {
  return <div className={`seg${done ? " done" : active ? " flow" : ""}`} />;
}

export function Rail(props: RailProps) {
  const { direction, stage, status, custodyAddress, counterparty, statusText, hash } = props;
  // Shorten only real XRPL addresses; pass through human labels verbatim.
  const cp = !counterparty ? "—" : /^r[1-9A-HJ-NP-Za-km-z]{20,}$/.test(counterparty) ? shortAddr(counterparty) : counterparty;
  const custody = custodyAddress ? shortAddr(custodyAddress) : "deriving…";

  const xrplNode: NodeSpec = { name: "XRP Ledger", sub: cp, kind: "asset" };
  const ckNode: NodeSpec = { name: "ckXRP · IC", sub: "your principal", kind: "chain" };
  const custodyNode: NodeSpec = { name: "Custody", sub: custody, kind: "custody" };

  // Source → custody → destination, ordered by the direction value travels.
  const [src, dst] = direction === "mint" ? [xrplNode, ckNode] : [ckNode, xrplNode];

  const pip =
    status === "ok" ? "ok" : status === "bad" ? "bad" : status === "flight" ? "flight" : "idle";

  return (
    <div className="rail">
      <div className="rail-track">
        <Node spec={src} on={stage >= 1} />
        <Seg active={status === "flight" && stage === 1} done={stage >= 2} />
        <Node spec={custodyNode} on={stage >= 2} />
        <Seg active={status === "flight" && stage === 2} done={stage >= 3} />
        <Node spec={dst} on={stage >= 3} />
      </div>
      <div className="rail-status">
        <span className={`pip ${pip}`} />
        <span>{statusText}</span>
        {hash && <span className="hash">{shortHash(hash)}</span>}
      </div>
    </div>
  );
}
