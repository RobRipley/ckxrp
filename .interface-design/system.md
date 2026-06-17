# ckXRP interface design system

## Direction & feel
A **precise cryptographic settlement instrument**, not a DeFi casino. The user is crypto-native,
moving real cross-chain value via threshold keys, and needs to *see the mechanism work*. Calm,
institutional, exact. "The ledger gone dark."

## Signature
**The crossing rail** — a single horizontal rail showing value's position
`XRP·XRPL → [custody] → ckXRP·IC`, three nodes joined by two segments, lit by the real on-chain
FSM states (idle / in-flight flow animation / done). It **flips direction** for mint vs. withdraw
(it is the hero; there are no Mint|Withdraw tabs, just a direction toggle that reverses the rail).
Custody address, destination tag (rendered as a claim ticket), and tx hash appear inline on/under
the rail. Status lives on the rail — no ephemeral toasts.

## Depth strategy
**Borders-only.** Low-opacity rgba borders (`--edge` 0.09 → `--edge-strong` 0.18), no shadows.
Whisper-quiet elevation: same hue, lightness shifts only (`--ledger-ink` → `-raised` → `-high`),
inputs are *inset* (darker: `--ledger-ink-inset`). Dark mode leans on borders, not shadows.

## Spacing & radius
Base unit **4px**. Radii: `--r-sm` 6px (inputs/buttons), `--r-md` 10px (tickets), `--r-lg` 14px
(panels). Symmetrical padding.

## Color tokens (named for the product's world)
- `--ledger-ink #0a0e16` canvas · `-raised #11161f` panels · `-high #161c27` · `-inset #070a10` inputs
- `--validated #36cfe0` — cyan signal: a validated/confirmed crossing (the single accent for action)
- `--drop #c79a52` — restrained gold: the XRP asset / drops of value (asset labels, units)
- `--rail-track #1b2330` / `-lit #243245`
- text: `--ink-bright #eef2f7` → `--ink #b4bdca` → `--ink-dim #79828f` → `--ink-faint #49515e`
- semantic (desaturated for dark): `--confirmed #54a872` · `--in-flight #e0b24a` · `--halted #e0594f`

## Typography
**IBM Plex Sans** (UI) + **IBM Plex Mono** (institutional computing-instrument feel). Every amount,
destination tag, address, and tx hash is **mono + `tabular-nums`**. Headlines: weight + tight
tracking (`-0.02/-0.03em`). Hierarchy via size **and** weight, not size alone.

## Key component patterns
- **Balance readout (instrument):** large tabular hero number, gold `ckXRP` unit, a "backed 1:1 by
  custody <addr>" + "total minted" footer separated by a soft rule. Not a generic stat box.
- **Direction toggle:** pill group; active = `--validated` fill on `--ledger-ink` text.
- **Rail nodes:** 44px ring, `kind`: `asset` (gold) for the XRPL side, `chain` (cyan) for ckXRP/IC,
  `custody` (neutral→cyan). `.on` lights border + 4px glow ring. Fixed 128px node width so the rail
  stays symmetric; segments are `1fr` (stretch), nodes `auto`.
- **Claim ticket:** dashed-border card; the destination tag / net-received amount as a big gold
  mono number with a small uppercase meta label.
- **Status line:** colored pip (idle/flight-pulse/ok/bad) + mono text + right-aligned short hash.
- **Notes:** bordered mono blocks tinted by semantic color (`ok`/`bad`/`info`); never toasts.

## Rejected defaults
connect-wallet + big-amount-input + purple CTA → the rail is the hero · Mint|Withdraw tabs → one
rail that flips · generic balance card → instrument readout showing the 1:1 backing · ephemeral
toasts → persistent status on the rail · `--gray-700`/`--surface-2` → world-named tokens.
