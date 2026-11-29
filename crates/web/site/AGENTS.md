# Web client guardrails

This web client implements [lever/brand](../../../../brand/AGENTS.md) on top of the portable `lh-web` Wasm coordinator (`crates/web/src/`) and `transport.mjs`.

## Architectural invariants

1. **Zero framework, zero build step**: plain ES modules embedded directly by `crates/lh/src/cli/serve/assets.rs`. Any new served asset under `crates/web/site/` must be added to `BUNDLED` in `assets.rs`.
2. **Rust owns truth; JS owns DOM**: never parse daemon wire JSON, compute session ordering, or invent client-side clocks/histories in JS. All protocol lines pass through `bridge.mjs` (`lh_take`), and all Markdown passes through `bridge.mjs` (`lh_markdown`).
3. **Text, never raw HTML**: never assign untrusted strings to `innerHTML`. Build DOM nodes via `document.createElement` and `textContent`. Only static icon SVGs in `icons.mjs` use inline SVG markup.
4. **Module boundaries (do not merge back into a monolith)**:
   - `transport.mjs`: SSE down + serialized POST up + reconnect ladder (zero DOM; covered by `node --test`).
   - `bridge.mjs`: Wasm C-ABI wrapper (`lh_room`, `lh_take`, `lh_commands`, `lh_markdown`, limits).
   - `drafts.mjs`: bounded per-session drafts & visit LRU (`lh.drafts.v1:<pathname>`, 256 KiB cap, 16 visits, never evicting a draft with text), held-draft recovery list, and the explicit no-slot reason.
   - `icons.mjs`: monochrome `1.5px` square-cap, miter-join SVG icon builders.
   - `markdown.mjs`: safe DOM renderer over `lh_markdown` tokens (tables, borderless code blocks + copy, diff coloring).
   - `views/roster.mjs`: borderless foldable session tree + `+ new` trigger + mobile pane switch, reconciled in place; held-draft recovery with open / copy / discard.
   - `views/transcript.mjs`: right-aligned user prompts, nested folded work groups, editorial markdown, turn telemetry + hover icons, spatial turn spine, Load Earlier; in-place block reconciliation (a focused fold and a backwards selection survive streaming), group children drawn inside their parent's `<details>`, fold state per block id (the coordinator's `open` on first sight and on a zoom change, the person's otherwise), targeted per-message rewind.
   - `views/dock.mjs`: unified control dock (1px context horizon, approval header reusing composer textarea as optional denial note and swapping `×`/`✓` into the send slot, approval queue paging, attachment chips with detach, a bottom toolbar holding `+` device upload, the profile and effort pickers and the turn controls — `#send` reaches `<form id="composer">` by `form=`, everything else stays outside it — auto-grow to `50dvh`, slim LRU meta bar, recovery banners, inline `@`-mention picker over `state.loadable`).
   - `views/palette.mjs`: Bayer 4x4 dither-scrim `<dialog>` command/argument palette + new-session dialog.
   - `web.mjs`: thin boot & state orchestration connecting `Bridge`, `Transport`, timers, and `views/*`; transient vs fatal errors, history-backed conversation/roster transitions, per-session reading position and caret snapshots.

## Visual & UX guardrails (hard rails)

- **Tokens only**: never hardcode hex colors, font stacks, or ad-hoc `border-radius` in `web.css`; use CSS custom properties from `tokens.css`.
- **Concentric geometry**: structural/pixel elements (`mark`, dither, hairlines, edge-anchored sidebar rows) stay `0px`. Bounded floating surfaces use `--lv-r-outer` (`14px`) -> `--lv-r-inner` (`8px` at `6px` inset) -> `--lv-r-micro` (`5px`). Never nest a `0px` box tightly inside a curved corner.
- **One bordered focal object**: keep sidebar, prompts, code blocks, and inline code borderless (sculpted by ground + `--lv-surface` / `--lv-surface-hi` + space). Reserve perimeter `1px` borders for the control dock and open dialogs/popovers.
- **Area-contrast balance**: use `--lv-surface-hi` + `--lv-ink` for active list/palette rows and hover states, `--lv-body` for long-form prose, and full inversion (`--lv-invert-ground`/`--lv-invert-ink`) only for compact primary triggers (send, allow).
- **Zero vertical chrome tax & zero dirty fades**: never add a permanent desktop topbar or gradient fades over scrolling text. Keep the 16x16 mark anchored to fixed coordinates `(18px, 18px)` when folding/unfolding the sidebar. Keep `--measure-dock` (`44rem`) strictly wider than `--measure-content` (`40rem`), with solid `--lv-ground` below the dock.
- **Static ambient state**: status indicators in the session list are static (`4x4px` squares); never add pulsing dots or idle spinners.
- **Surface consolidation**: never add a second input field for approval notes or a separate approval button row; keep approval context docked above the shared composer textarea with `×`/`✓` in the send slot.
- **Voice**: lowercase interactive controls and compact status readouts; sentence-case errors and prose; zero placeholders on the idle composer; zero onboarding tips.

## Deviations ledger

Any change departing from a guardrail above must record `file:line | rule | failure prevented` inline at the site (or report `Deviations: none`).

- `crates/web/site/tokens.css:13` | brand `--lv-muted` parity (`#767676` light / `#666666` dark) | raised to `#666666` light / `#858585` dark so all small text clears WCAG AA 4.5:1 on both grounds (5.74:1 / 5.26:1 light, 5.69:1 / 5.33:1 dark).
- `crates/web/site/tokens.css:12` | ninth monochrome token `--lv-rule-control` (control boundaries and focus rings) beyond the brand set | WCAG 2.1 1.4.11 needs 3:1 for the focus ring and input borders that `--lv-rule-hi` cannot reach on both grounds.
- `crates/web/site/tokens.css:34` | `--lv-stroke: 1.5px` focus ring and interactive frame width against `VISUAL.md`'s 1px `--lv-rule-hi` | a 1px hairline ring stops reading as a control boundary beside dense mono text.
- `crates/web/site/web.css:1300` | brand `VISUAL.md` §5 keyboard focus (a `1px` outline at `outline-offset: 2px` on every focused control) | the brand ring in `--lv-rule-hi`, then a heavier `1.5px --lv-rule-control` ring, on `#draft` inside the already-bordered `.composer-shell` (and the same stacked ring on `.field select`/`.field input` at `web.css:1687` and `#palette-query` at `web.css:1606`) | a 44px field drew two non-concentric rectangles 6px apart, its 5px ring radius sitting inside the shell's 14px corner, so focus read as a second control inside the one holding it: the shell's whole perimeter now carries the state (`border-color` from `--lv-rule-control`, 3.2:1 dark / 3.1:1 light on the shell surface, to `--lv-ink`, ~20:1 on both), and no inner ring can cross its curve.
