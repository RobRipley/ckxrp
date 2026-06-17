import { DROPS_PER_XRP } from "./config";

/** Split drops (6-decimal base units) into a whole + trailing-trimmed fractional part. */
export function dropsToXrp(drops: bigint): { whole: string; frac: string } {
  const neg = drops < 0n;
  const a = neg ? -drops : drops;
  const whole = a / DROPS_PER_XRP;
  const frac = a % DROPS_PER_XRP;
  const fracStr = frac.toString().padStart(6, "0").replace(/0+$/, "");
  return { whole: (neg ? "-" : "") + whole.toLocaleString("en-US"), frac: fracStr };
}

/** Parse an XRP decimal string into drops (bigint), or null if malformed / >6 decimals. */
export function xrpToDrops(xrp: string): bigint | null {
  const s = xrp.trim();
  if (!s || !/^\d*\.?\d*$/.test(s) || s === ".") return null;
  const [w, f = ""] = s.split(".");
  if (f.length > 6) return null;
  const whole = w === "" ? 0n : BigInt(w);
  const frac = f === "" ? 0n : BigInt(f.padEnd(6, "0"));
  return whole * DROPS_PER_XRP + frac;
}

export const shortPrincipal = (p: string): string =>
  p.length <= 16 ? p : `${p.slice(0, 7)}…${p.slice(-5)}`;

export const shortAddr = (a: string): string =>
  a.length <= 14 ? a : `${a.slice(0, 6)}…${a.slice(-5)}`;

export const shortHash = (h: string): string =>
  h.length <= 18 ? h : `${h.slice(0, 9)}…${h.slice(-6)}`;
