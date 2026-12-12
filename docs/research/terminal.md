The terminal client lets a person read, direct and supervise many lh sessions.
This records the choices behind its keys, layout, attention and appearance.

## Why separate writing from navigation?

- The comparison covers Vim's operator-first grammar, [Kakoune]'s visible
  selection-first grammar, [Helix]'s prefix modes, Readline-style chat input
  in [Claude Code], and searchable action palettes in [Zed]. These establish
  interaction mechanisms, not a measured speed or learnability ranking.
- The compromise is ordinary prompt editing plus a separate history focus,
  not an embedded Vim. Short motions and chords serve repeated inspection;
  the palette serves actions whose keys a person need not remember.
  `crates/view/src/command.rs` is the common command catalogue.
- Application focus and editor mode are different concepts. A single letter
  must remain text in the draft even when it is a history command elsewhere.
  The menu takes focus before a pending question; the question waits until
  the menu closes (`crates/view/src/app.rs`).
- Legacy Tab/Ctrl-I and Escape/Ctrl-[ coincide. Kitty reporting improves
  distinctions but still needs legacy fallbacks; see the [keyboard protocol].

## Why keep the composer small?

- [reedline] and [rustyline] duplicate terminal ownership. A pure composer
  plus an external editor avoids embedding a full editor.
- Editor handoff belongs to the client, not its remote tool environment.
  Failed or oversized returns leave the draft intact. Transcript inspection
  does not edit context (`crates/view/src/app.rs`, `crates/lh/src/cli/attach.rs`).
- Wrapped vertical motion and recall share a key but not a boundary: recall
  starts only at a visual edge. Paste is one undoable insertion, never a
  sequence of commands. These choices preserve multiline drafting.

## Why one full-screen menu?

- The palette and its argument stage own a separate query. Searching for an
  action must not overwrite a half-written prompt. Action selection and
  argument entry share a menu, not an ambiguous combined fuzzy language.
- Full-screen choice avoids squeezing a list beside an independently active
  conversation. Escape unwinds stages; what loses nothing, as going back
  along the timeline does not, is not confirmed. Asynchronous relisting
  preserves the selected item's identity, not its old row number
  (`crates/view/src/menu.rs`, `crates/view/src/app/menus.rs`).
- Tool toggles stay open for several changes: an exception to one choice
  then dismissal. They reflect confirmed settings, not optimistic keypresses.
- Fixed-at-creation profiles are rejected: a person must be able to choose
  another predefined profile inside the client [D-54]. Shell arguments stay
  launcher-defined, not hard-coded directory navigation.

## Why this split between view and terminal?

- `lh-view` owns interaction, `lh-front` supplies styled text and width rules,
  and `lh-terminal` owns the tty. Keeping key meaning out of the tty adapter
  prevents another renderer from becoming another application [D-35].
- Ratatui's buffer does not replace interaction. [Crossterm]'s parser is
  private, not a byte-fed API. The Unix adapter and row-diff painter stay;
  another backend must remove owned rules or solve an actual platform need.
- A deterministic Rust probe finds `لا` is 2 graphemes but 1 column with
  unicode-segmentation 1.13.3 and unicode-width 0.2.3: summing grapheme widths
  is wrong; see [segmentation] and [width]. The current editor follows
  `crates/front/src/width.rs` display clusters, not full UAX #29.

## What survives when the grid shrinks?

- The owner requires tiny grids to stay "easy to parse by eye" [D-54].
- History gets the remaining space after the draft, live facts and the start
  block. The start block stands at the top of the screen, in what the facts
  leave of a third. The draft grows to a third of the screen; essential facts
  can take half, while optional facts stay within a third. Approvals outrank
  feedback, faults and asides when allocating those rows
  (`crates/view/src/page/lines/live.rs`).
- Truncated essential facts end with an ellipsis and, when it fits, a count
  of omitted rows. A long approval is not replaced by its short status label;
  history and zoom remain available to inspect it.
- The border spends space on the consequence of the next action before
  ordinary session metadata, and that before what the session spent, how
  full its context is and its counts. Parts drop whole, on either side; an
  identity cut to too few letters gives way to the rule.
- Branding stands at the top of the screen, fits whole or gives way to useful
  text, and occupies only an empty session (`crates/view/src/app/start.rs`).
- Agent status belongs to the sessions menu. The border counts active agents;
  history contains no synthetic agent row.
- Group headers remain visible after opening. Enter toggles the selected
  history disclosure; its mouse target uses the same chevron at every depth
  (`crates/view/src/outline.rs`).

## What would drag-to-copy require?

`y` already copies the selected block's recorded content through OSC 52.
The painter only has styled terminal rows. It cannot tell which bytes belong
to a source line once a wrap dropped a space, or which fragments belong to the
same table cell once neighboring cells wrapped independently.

OpenCode's TUI `src/util/selection.ts` delegates range extraction to its
OpenTUI renderer. lh would need that mapping in its own formatter. The smallest
route is a sparse map from displayed ranges to logical text and table cells,
plus primary-button drag and release reports. Copy a nonempty drag on release;
keep a plain click for focus and disclosure. Copy the selected text with soft
wraps joined, and emit adjacent cells in table order. Reuse the clipboard limit
and clear the drag after copying. This needs tests for Unicode column widths,
rewrap or stream updates during a drag, wrapped cells and emulator passthrough.
A clipboard slice of the painted rows would copy the wrong text.

## Why explicit theme roles rather than seed colors?

- The owner rejects derived three-seed themes as "needlessly complex" and
  widespread accent as "It feels somehow purposeless". Explicit styles let
  dotfiles supply the palette without lh inventing a color-mixing system
  [D-51]. `crates/front/src/theme.rs` states roles whole; it derives no colors.
- With no theme, colors come from the terminal. The brand palette lives in
  the configuration written by init, not hidden defaults. The fallback avoids
  blue text because common dark palettes make it unreadable.
- A message of the person's stands on `paper`, a ground of its own, across
  the width (`crates/front/src/line.rs`: `Line::paper`). The fallback draws it
  in 256-color 236 under bright white: a band must be dark on a light terminal
  too, and palette 8 is already the selection's.
- Amber distinguishes requests or client feedback; red marks faults. There
  is no decorative accent role: `match` marks the parts of a menu row that
  answer what was typed, and says nothing else. RGB degradation and colorless
  selection live in `crates/terminal/src/palette.rs`.
- Approval must not become a policy-file editor. The owner rejects that flow:
  "config should be deterministic, reproducible, and hard to drift" [D-51].

## Why a list of status parts, not a format language?

- The owner limits the formatting idea: "only status line clicked with me".
  The implementation narrows it further to ordered border parts, which
  stand at the right of the border; its left is fixed. Optional fields make
  separators the hard part of a format language; a list avoids that language
  entirely (`crates/view/src/app/border.rs`).
- Cache warmth is an estimate from the last request and configured lifetime,
  not a provider query. Its purpose is to expose the choice before paying:
  continue, compact with a cheaper summarizer, or start anew. A cold-request
  confirmation/threshold is rejected in favor of this display and existing
  commands, so unattended work gains no new question [X120].
- The context gauge uses the owner's input estimate and automatic compaction
  threshold. The hard request limit is separate. Rates use provider timings
  or an adequately long observed stream; without a decode rate, request TTFT
  is the observed first output timed from that attempt's start.
- The expanded ledger keeps end date-time for retrospective reading. Mixed
  prices explain unpriced tokens instead of showing an unexplained bound.

## Whose attention comes first?

- `lh next`, the sessions list and in-client attention traversal use the same
  attention classes: asks, unseen failures, unseen completions, running, idle.
  Siblings inherit their subtree's urgency; recency breaks class ties. This
  is not the earlier proposed FIFO queue (`crates/session/src/roster.rs`).
- Quiet agents in other trees are hidden rather than folded [E1]. Parents
  receive ordinary child results; approvals still reach the person.
- A completion counts as seen after 1 second with its end in sight, focused,
  following the tail, with no menu or lost connection. Rapid cycling clears
  nothing. This is a shared completion watermark, not the proposed explicit
  per-person review acknowledgement (`crates/view/src/app/sessions.rs`).
- Switching retains drafts and reading positions. At most 16 hidden views
  stay subscribed; older ones rest and resubscribe on return, on one connection.

## Why not become a terminal multiplexer?

- [Amp removes its sidebar] because a second multi-environment multiplexing
  layer gives a "less-than-optimal user experience". The useful distinction is
  semantic supervision versus arranging terminals. lh supplies attention and
  one visible session; tmux or another terminal arranges simultaneous views.
- [Claude's agent view] adds reply without leaving the list. Inline peek/reply
  and two visible slots are worth adding only if observed review/comparison
  loses its place despite preserved drafts and back/attention actions.
- [OSC 7501] carries status, not child launch or attachment. Its proposed
  terminal-by-multiplexer integrations have encoding fixtures, not verified
  interoperability. Titles and notifications do not prove review.

[Kakoune]: https://kakoune.org/why-kakoune/why-kakoune.html
[Helix]: https://docs.helix-editor.com/keymap.html
[Claude Code]: https://code.claude.com/docs/en/interactive-mode
[Zed]: https://zed.dev/docs/command-palette
[keyboard protocol]: https://sw.kovidgoyal.net/kitty/keyboard-protocol/
[segmentation]: https://docs.rs/unicode-segmentation/1.13.3/
[width]: https://docs.rs/unicode-width/0.2.3/
[Amp removes its sidebar]: https://ampcode.com/news/so-long-tui-sidebar
[Claude's agent view]: https://code.claude.com/docs/en/agent-view
[OSC 7501]: https://www.superlogical.com/rex/docs/build/program-status.md
[reedline]: https://docs.rs/reedline/0.53.0/
[rustyline]: https://docs.rs/rustyline/19.0.0/
[Crossterm]: https://docs.rs/crossterm/0.29.0/crossterm/event/
