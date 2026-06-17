// Wiring resolved at build time from the dfx-written .env (see vite.config.ts).
export const DFX_NETWORK = (import.meta.env.VITE_DFX_NETWORK as string) || "local";
export const IS_LOCAL = DFX_NETWORK !== "ic";

export const MINTER_ID = import.meta.env.VITE_MINTER_ID as string;
export const LEDGER_ID = import.meta.env.VITE_LEDGER_ID as string;
export const II_ID = import.meta.env.VITE_II_ID as string;

// Same-origin query-param routing locally (no CORS / no *.localhost resolution).
export const HOST = IS_LOCAL ? "http://127.0.0.1:4943" : "https://icp-api.io";
export const II_URL = IS_LOCAL
  ? `http://127.0.0.1:4943/?canisterId=${II_ID}`
  : "https://identity.ic0.app";

export const DECIMALS = 6;
export const DROPS_PER_XRP = 1_000_000n;
