# Web client

The page `lh serve` hands out. It draws what the `lh-web` Wasm coordinator
(`crates/web/src/`) states and carries its lines through `transport.mjs`. Its
styling is three sheets over one another, `tokens.css` -> `shell.css` ->
`app.css`. The palette and faces come from
[lever/brand](../../../../brand/AGENTS.md).

## Architecture

1. **No framework, no build step.** Plain ES modules, bundled into `lh` by
   `crates/lh/src/cli/serve/assets.rs`. A new file under `site/` is served
   only once it is added to `BUNDLED` there, and a stylesheet is also linked in
   `index.html`, in the layer it belongs to. A JS or CSS change reaches a
   running page only through a rebuild of `lh` with the `web` feature.
2. **Rust owns the truth, JS owns the DOM.** JS never parses the daemon's
   wire, orders sessions, or invents a phase, a clock or a history. Every
   protocol line passes `bridge.mjs` (`lh_take`), and all Markdown passes
   `lh_markdown`.
3. **Text, never markup.** No untrusted string reaches `innerHTML`. Nodes are
   built with `createElement` and `textContent`. The only inline SVG is the
   fixed icon set in `icons.mjs`.
4. **Modules** (keep them apart):
   - `transport.mjs`: the byte stream down, serialized writes up, the
     reconnect ladder. No DOM and no JSON. Tested by
     `node --test crates/web/tests/transport.test.mjs`.
   - `reveal.mjs`: how far of a reply that is arriving the page shows, paced
     by the gaps the stream itself left — no frame rate, no invented speed. No
     DOM (a node is anything with a writable `data`) and no clock of its own:
     the page hands it its nodes and the frame's time. Tested by
     `node --test crates/web/tests/reveal.test.mjs`.
   - `bridge.mjs`: the Wasm C-ABI (`lh_room`, `lh_take`, `lh_commands`,
     `lh_markdown` and the limits), bounded both ways.
   - `notice.mjs`: the status slot's word for a moment, and nothing once it is
     up. How long a word stands is the state's to say (`in_ms`) and the saying
     is numbered, so the same words said again start their time again; the
     page is the clock. No DOM and no clock of its own. Tested by
     `node --test crates/web/tests/notice.test.mjs`.
   - `drafts.mjs`: what one document holds of each session while it lives —
     its draft, its caret, where it was left reading. A session's draft is the
     owner's, kept beside that session's log, so nothing here is the only copy
     of anything. The draft with no session yet (`NEW_SESSION`) is the page's
     alone, in storage under `lh.new-draft.v1:<path>`. `tidy` never forgets a
     session whose text the owner does not hold, nor the one on screen: a
     session made a moment ago is no row of a roster that has not been read
     again. It owns `giveBack`: what a prompt handed back to a draft becomes —
     the draft when it has nothing written, `null` where a prompt the owner
     recalls is in the person's hands there, and otherwise the text below a
     blank line — and `makeOpening`: the first session the page is told of
     while it makes one is the session it made. Tested by
     `node --test crates/web/tests/drafts.test.mjs`.
   - `markdown.mjs`: the DOM for `lh_markdown` tokens, over an allow-list of
     tags.
   - `views/marks.mjs`: what a query asks of the words of a row — the words it
     is read as, whether the row holds every one of them (`holds`), the ranges
     of each text that answer them (`answers`, case folded and joined where
     they meet), and the nodes those ranges are drawn as, a `match` span each.
     The palette and the `@`-mentions both ask, and only the rows a list paints
     are asked what of them to paint. Tested by
     `node --test docs/kit/web/palette.test.mjs`.
   - `icons.mjs`: 14px monochrome icons, 1.5px strokes, square caps, miter
     joins.
   - `views/sidebar.mjs`: the head, the `new session` row, the sessions as a
     tree reconciled in place (title plus one state word), the held texts,
     the fold, and the rail dragged to width.
   - `views/transcript.mjs`: prompts as bubbles on the right, replies as
     prose, work as a tree of folds, one telemetry line per turn, the prompt
     spine, and the history before the page as the top of the column is
     reached. Blocks are reconciled in place, so a focused fold and a
     selection survive streaming.
   - `views/composer.mjs`: the draft and the plane around it: the count in the
     row, the profile and effort chip, attachments, the approval (command,
     note, deny/allow, paging), and the one action slot. Also the
     `@`-mention picker.
   - `views/palette.mjs`: the commands and their asks in columns, in the
     composer's place. Also the log of what the status slot said, the latest first, each with the second it was said in, under
     the one row that opens it: a row of it is read, never chosen.
   - `views/prefs.mjs`: the preferences, a popover raised from the sidebar's
     foot (the sessions page's head on a phone) or by `ctrl+,`: the server's
     settings, then this device's, each a segmented control that takes a
     value in one press. It places itself inside the room `#app` keeps clear
     of the screen's cut-outs, read from the frame's padding, so no sheet but
     `shell.css` reads an inset. `prefRows` is pure and tested by
     `node --test crates/web/tests/prefs.test.mjs`.
   - `device.mjs`: what this device keeps of the page and the server never
     hears of — the column, the send key, motion, notifications — under
     `lh.device.v1`, only what differs from the defaults. No DOM: storage is
     handed in. Tested by `node --test crates/web/tests/prefs.test.mjs`.
   - `link.mjs`: which server the page talks to and with what credential — its
     own, by cookie; another one an app named, by the bearer it paired for, kept
     per address so one app holds many servers; or one on this machine, by the
     key that is the whole path of its address. No DOM, and no JSON of the wire:
     the one document it reads is the pairing answer, which is a credential and
     not a line of the protocol. Node tests it as it is.
   - `objects.mjs`: a session's stored files (`object/<session>/<sha256>`)
     fetched through the link and held as a bounded set of `blob:` addresses,
     since an `<img src>` carries no bearer. No DOM. Node tests it.
   - `web.mjs`: boot and wiring of the bridge, the transport, the timers and
     the views, plus history, the settings the server keeps — declared in
     `crates/lh/src/cli/serve/prefs.rs`: title, theme, ground, layout —
     written one at a time, each against the revision the last one left. Not one
     of them says how much of a session shows when it opens: prefs never reach
     the wasm coordinator, so every page opens at the level its code defaults
     to and the person moves from there.
   - `theme.js`: the saved theme, ground and frame, and the device's column
     and motion, applied by a blocking script before the stylesheets so the
     first paint is already the person's choice. A ground a desktop host set
     clear before it runs is kept apart as `data-host-ground`, which a
     server's `solid` never paints over.

## Styling: three sheets, one direction

1. `tokens.css` — the brand's values and the rulers every app shell shares. The
   hex, the faces, the radii and the `--lv-*` roles live here and nowhere else:
   the ground and its rule ladder, the paint roles (`--lv-pane`, `--lv-plane`,
   `--lv-plane-hover`), the layout rulers (`--lv-measure`, `--lv-hang`,
   `--lv-gutter`, `--lv-bento-gap`, `--lv-inset`, `--lv-plane-pad`,
   `--lv-head`, `--lv-rail`, `--lv-pane-min`) and the three targets
   (`--lv-target`, `--lv-target-sm`, `--lv-target-plane`). `--lv-bento-gap` is
   the air a cell stands in — the frame's margin on every outer edge and
   between two panes — and only the bento frame reads it. `--lv-inset` is the
   air a pane keeps between its own edge and the controls standing on it, and
   `--lv-plane-pad` the same air inside a plane, less the plane's hairline, so
   a control in either corner stands the same distance from the corner it is
   drawn in. `--lv-pane-min` is the one floor under both panes; `--lv-target`
   is what a pointer lands on and the phone raises it, while
   `--lv-target-plane` is what a control on a plane takes, and it never moves.
   `--rail` is the one width written by the page: `views/sidebar.mjs` sets the
   px the person dragged on `#app`, and `--lv-rail` stands under it as the
   default the sheet declares.
2. `shell.css` — the frame, and nothing of what this app puts inside it: the
   reset and base type, the ground (with the one clear-ground opt-in), the
   `#app` grid and its rail, the panes and their heads, the dock, a plane's
   edge, and the prose and tables `markdown.mjs` draws. A bento, a compact
   mode or a second app layers on this sheet alone; it never names a roster
   row, a block or the composer.
3. `app.css` — everything this app is: the roster, the transcript and its
   blocks, the work folds and the motions they carry, a turn's line, the
   spine, the composer, the palette, and the phone's overrides at the end.

The order is the cascade, and a rule in a later sheet wins at equal
specificity. No sheet below `tokens.css` holds a hex, a face or a radius.

## Visual rules

- **Tokens only.** No hex colour, font stack or radius outside `tokens.css`.
  Draw with the roles there and the brand ladder under them, and give a control
  one of the two targets: the one a pointer lands on, or the compact one a row
  inside a plane holds.
- **The dock stands over the pane's bottom edge.** `main` is the positioned
  pane and the dock is absolute on its bottom edge, so `#transcript` keeps the
  pane's whole height and its scrollbar runs top to bottom. One
  `ResizeObserver` measures the dock and publishes `--dock-h` on the pane; the
  column then ends `--dock-h` and its own step above its content's end,
  `.latest` stands centred on the pane at `12px + --dock-h`, over the composer
  it returns to, and the spine centres on what the dock leaves visible. The
  dock takes no pointer of its own — what it covers is the transcript's to
  scroll and to select — and the plane inside it takes the pointers that are
  its own. The dock paints the ground it stands on, out to its own edges, and
  the plane inside it paints itself as well: the strip is opaque on both frames,
  so a word scrolling under it is never read below the composer, beside it, or
  in the air between the composer and the pane's own edge.
- **No tree lines.** Indentation says what a row belongs to (`--d` in the
  roster, `.group-children`'s padding in the transcript) and a chevron says
  whether it is open. Nothing draws a stem or a branch beside a row.
- **A fold's words end at the column's edge.** Only the summary row is inset,
  by its own chevron: a fold's body, its `more`, and a provisional thought or
  call start where the reply above them starts. A 22px gutter down the side of
  long prose was the one thing that made them read as a different column.
- **The roster scrolls without a scrollbar** (`scrollbar-width: none`): its
  thumb would stand in the strip the pane's edge is pulled by. A wheel, a touch
  and the keyboard still reach every row.
- **The screen's cut-outs are not the page's to draw under.** The page asks to
  be drawn under the notch, the status bar and the home indicator
  (`viewport-fit=cover`), and a window an app filled edge to edge does the same,
  so `#app` keeps the room each edge asks for in `env(safe-area-inset-*)` — the
  bento frame's margin is that much more of an edge — and the panes move inside
  it. `env()` is 0 where the screen has cut nothing out, so a frame on a desk is
  untouched; what is left of the screen shows the ground, which under
  `data-ground="clear"` is the host's own wallpaper. No sheet below `shell.css` reads an inset: a pane,
  the dock or the phone's nav row that padded itself would be a second answer to
  the same question.
- **The ground is opaque unless it is asked not to be.** `:root` paints
  `--lv-ground` whole. A desktop host that draws this page over its own
  wallpaper opts in with `data-ground="clear"` on the root: the ground goes
  transparent, a surface keeps 88% of itself, and the `--lv-rule*` hairlines
  stay whole — a rule is a line, never a wash. It is the only place the page is
  see-through, and nothing changes until someone asks for it.
- **One ground, edge to edge — or a bento, where the frame says so.** Compact
  is the default and the only frame a phone has: no gap or margin between the
  panes, which are one ground, and the sidebar's 1px edge line (`--lv-rule-hi`)
  is a resize affordance rather than a seam — invisible until its strip is
  hovered, focused or dragging. The rail width is the person's own, in
  `lh.rail.v1`. Folded, the pane's corner carries unfold then new session, and
  the column reserves their height. With `layout = bento` (`prefs.rs`,
  `data-layout="bento"` on the root) the same geometry is drawn as panes
  standing *in* that ground, from 721px up: `--lv-bento-gap` on every outer
  edge and between the panes, each pane on its own `--lv-rule` edge and
  `--lv-r-inner` corner, and the seam line gone (`#sidebar::after { content:
  none }`) so no second line sits a pixel inside the first. What shows in the
  gaps is the page's own ground — the host's wallpaper under
  `data-ground="clear"`, where the borders carry the whole separation. In
  bento the split is the gutter's: the strip takes the whole gap between the
  two panes — never either pane's border — and draws one thin bar down the
  middle of it, invisible at rest, the control value under the pointer, ink
  while it is pulled. In the compact frame the same strip straddles the seam and
  the pane's own edge line is the affordance, as it always was. The two panes
  share one floor: the rail is never drawn under `--lv-pane-min` and the chat
  is never left under it either, so either side can take almost the whole of a
  wide window and neither can be squeezed past usable. The frame's sheet holds
  the floor as well as the page does, in the `#app` grid as well as in the
  drag's own limit.
  The mode is additive and inert below 721px, which is `app.css`'s own
  breakpoint: there the frame is one column edge to edge and there is nothing
  to divide.
  A plane (composer, palette) is bounded by a 1px edge on the brand's inner
  corner (`--lv-rule`, `--lv-r-inner`) over the ground it paints, so it is one
  opaque thing with a line round it, and two families live inside that. A chip
  or a control that must read as raised takes the plane fill — an attachment,
  an ask's payload, the row that is selected. What runs the plane's whole width
  instead — its field, its notes, its rows — takes no fill at all, so it sits
  under that line as the ground. A bubble, a run of code, `.latest`, the spine
  and a swipe's peek keep a flat fill, because each of them stands over words
  that scroll beneath it.
- **Motion only on the last work in flight**, and none under
  `prefers-reduced-motion` or the device's `motion = reduced`
  (`data-reduce-motion`). The motion is an arriving answer or thought
  showing a little more of itself as the stream takes its time (`reveal.mjs`),
  driven by `requestAnimationFrame` and stopped once nothing is left to catch;
  a settled reply, one opened in full, and a page with no motion all stand
  whole. What the front has not reached is out of the page entirely — the box
  it would stand in, an empty code frame or a rule, goes with it — so nothing
  unseen can be selected, read out, or mistaken for the reply.
- **One light, and it crosses every row at the same speed.** What a fold's
  words say of work that is not done comes stated from `lh-web`, never worked
  out here, and it says two things: the work is going, and whether the head's
  own words are still being written (`writing`). The light is a tile of 48
  `ch`, drawn through the words it crosses and moved a whole tile every 2.4 s —
  20 `ch` a second, one cell a frame, the rate the terminal client moves at. A
  `ch` is the width of a zero in the head's own face: at the sizes these sheets
  set, one is 7.80 px on a call's monospace head and 8.75 px on a thought's
  sans one — an eighth of a cell, which is nothing a band five cells wide can
  show. What the two surfaces agree on is the rate, never the pixel.
- **A light is held at the front of words still being written, and lets go
  once.** The head of a thought is the first line of what it is thinking, and
  the page draws it a character at a time on the pace of the reply itself
  (`reveal.mjs`), so the crown of `data-motion="front"` stands on the last cell
  a person can read, and the words are what moves. The label before the
  words — `thinking · ` — is drawn whole, as the terminal draws it: only the
  words are written, and only ever read back whole (`headParts` in
  `transcript.mjs`). A pause is not the end of anything: the words are whole
  when a newline has ended the first line or the stream has, or when the row
  cuts them — and then the light lets go for good and sweeps. It goes on from
  the cell it was held on (`--shine-from`: the width the head was drawn in,
  less one cell and the tile's own half), so the hand-over is continuous
  rather than a jump to a place the tile happens to have. Held or sweeping,
  the light is never a share of the element's width: a width the words stretch
  would be a speed they stretch with it. Only a thought's head is held: every
  other row says what a call is, whole, the moment the log knows it.
- Nothing in the sidebar travels: a fold's chevron is the one thing that
  changes there, turning to face what it opens in the frame it is opened, and
  no session row, state word or edge line moves at all — a session's state is a
  word (asks, failed, working, new, draft).
- **A session's neighbours are one step, and the step is the list's own
  order.** `alt+↑` and `alt+↓` step through the sessions from wherever the
  person is, the composer included; `ctrl+shift+←` and `ctrl+shift+→` do the
  same where the caret is not in a field, so a draft keeps its own word-wise
  selection; `alt+[`, `alt+]`, `alt+,` and `alt+.` stay the plain list
  step, the bracket pair and the pair the terminal client binds; the palette's
  `previous session` / `next session` call the same function, and the phone's
  swipe is its own way to it. That function asks `roster::list`'s order — an ask
  before a fault, a fault before a turn nobody has seen, that before what runs,
  and the rest by when they last ran — and wraps, so one step past the last
  session lands on the one that needs a person most. The page keeps no rank of
  its own: it never orders sessions. The prompt jumps are one modifier further
  out (`alt+shift+↑` / `alt+shift+↓`) because the session step took `alt+arrow`.
  Every way in calls one function, so the URL (pushed, so back returns), the
  selection and the caret behave the same whichever way the step was taken,
  open or folded. The pointer's way is the palette: the pane's head holds the
  commands, not a pair of chevrons.
- **A corner is for what floats, and a corner inside a corner is concentric.**
  A thing with a fill or an edge that stands over the page — a prompt's bubble,
  a run of code, a plane, the composer's own controls, `.latest`, the palette —
  takes a corner from `tokens.css`: the brand's inner corner, or
  `--lv-r-control` for a control-sized box. What stands in another rounded
  thing's corner takes that corner *less the air between the two*, so the two
  arcs share a centre and the inner one never crosses the outer: a control
  `--lv-inset` (8px) in from a `--lv-r-inner` (12px) corner is drawn `12 - 8 =
  4`, and a control in a plane's corner is the same 4, because the plane pads
  itself `--lv-plane-pad` (7px) under its own 1px hairline. A corner button
  that answered with the outer radius would be drawn as a second, larger arc
  crossing the first. A thing that runs edge to edge and ends on the borders of
  what holds it — a roster row, a palette row, a mention row — takes none: it
  is not floating, and a rounded one would read as a second plane inside the
  pane.
- **No perpetual teaching.** No hint, tip or placeholder that repeats how to
  operate the page. Operation lives in the palette. State and consequence may
  appear unasked. The prompt's empty field says `Reply` — the name of the thing
  it holds, one word, never how to use it — and an ask being answered says what
  that ask wants instead.
- **Voice.** Controls and readouts are lowercase. Errors and prose use
  sentence case.
- **Touch.** On a coarse pointer, return breaks the line and only the send
  button sends. Targets are at least `--target`.

## Deviations from the brand

Record any departure from lever/brand here as `file | rule | failure
prevented`.

- `tokens.css` `--lv-muted` | brand `#767676` light / `#666666` dark | raised
  to `#666666` / `#858585`, so small text clears WCAG AA 4.5:1 on both
  grounds.
- `tokens.css` `--lv-rule-control` | a ninth monochrome token beyond the brand
  set | WCAG 2.1 1.4.11 needs 3:1 for focus rings and control boundaries,
  which `--lv-rule-hi` does not reach on both grounds.
- `tokens.css` `--lv-ask` | brand `#8f6520` light | 4.35:1 on
  `--lv-surface-hi` (`#ebebeb`) fails AA for the 12px state word; raised to
  `#7c5518`, 5.56:1 there and 6.63:1 on white.
- `shell.css` `#sidebar::after` | WCAG 2.1 1.4.11 needs 3:1 for a control's
  boundary | the resize line is `--lv-rule-hi` — 1.32:1 on the dark ground and
  1.36:1 on the light — and 1:1 at rest by construction, since it is drawn only
  while the person aims at it. The strip takes a `--lv-muted` focus ring, the
  edge answers a drag, and the bento frame moves the same response onto the
  pane's own border.
- `shell.css` `.shell` | brand `GUARDRAILS.md` accessibility floor: an
  interactive boundary is `>= 3:1` | a plane's resting edge is the ground's own
  line (`--lv-rule`), 1.16:1 on the light ground and 1.11:1 on the dark — the
  value is the owner's choice, not a token short of the contrast. The focused
  edge takes `--lv-rule-hi` (1.28:1 light, 1.32:1 dark), rather than the
  `--lv-rule-control` 3.36:1 that was measured and read as a lit frame round
  the whole composer: the owner's decision after seeing it. The fill is the
  ground at rest and under the caret alike — a composer that changed colour
  under the person's hands was read as the page moving — so what carries focus
  is the edge's step and the caret in the field.
- `tokens.css` `--lv-target-plane` | brand `--target` for a control a finger
  lands on | the composer's own controls keep the desk's 34px on a phone as
  well, by the owner's decision: the composer is one row at the bottom of the
  screen and is drawn the same size on every frame, so it never changes size
  under the thumb that is writing there. The rows and the head still take the
  44px a thumb needs.
- `tokens.css` dark rungs | the brand's dark elevation ladder | capped at three,
  `#000` ground to `#111` surface to `#222`, by the owner's settled decision: a
  fourth step is not to be added.
