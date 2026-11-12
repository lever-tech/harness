# External UX research for the lh overhaul

Research role: report evidence, alternatives, and trade-offs—not a proposed product specification. No lh code was audited or changed.

## Reading this report

**Verified** means retrieved documentation or inspected implementation, not independently usability-tested. **Reported** means a user's issue or a vendor's assertion; it is not a reproduced defect or representative survey. **Unverified** means the requested detail could not be established. Options, “best practices,” pitfalls, and the final ranking are research synthesis, not decisions for lh. No comparative user study establishes a single winning harness interaction model.

Local citations below are `file:line` relative to `/Users/max/.cache/harness-refs/`. The inspected snapshots were:

| Repository | Commit |
|---|---|
| pi | `b30d54b8aebe6408e02d1473446d25f8083da68f` |
| opencode | `9118c948c59f91d62215af77b371919b34c44202` |
| codex | `627b579219d492b5445d6d433d3110eb53e507dc` |
| deepseek-harness | `fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159` |

Live documentation and cached development sources are **not necessarily the same release**. A significant example: OpenCode's public keymap uses legacy underscore action names and `<leader>down` to open children; the inspected source uses dotted actions, `down` for its subagent picker, and adds session tabs. Both are reported with their own sources; do not merge them into one supposed shipped keymap. [Public keymap](https://opencode.ai/docs/keybinds/); `opencode/packages/tui/src/config/keybind.ts:110–161`.

### Most important cross-cutting finding

“Completed,” “unseen,” “selected,” and “requires authorization” are different facts. OpenCode stores last execution outcome, busy/idle timestamps, and viewed time separately; Rex's status protocol distinguishes running/blocked state from persistent done/error results. This separation is more consequential than sidebar versus tabs. `opencode/packages/schema/src/session.ts:32–55`; [Rex Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status.md).

## 1. Multitasking, sessions, attention, and terminal coexistence

### Comparison: session model and navigation

Unknown cells are deliberate; absence from this research is not evidence that a feature does not exist.

| Product | Model and layout | Switching and keys | Attention and acknowledgement | Evidence |
|---|---|---|---|---|
| Conductor | Independent workspaces have separate branches/working trees; multiple agents can also share one workspace and its files. Sidebar/workspace organization, not just a chat archive. | `⌘N` creates a workspace. Changelog documents `⌘1–9` workspace selection, skipping collapsed sections, and configurable shortcuts. | Changelog documents workspace status indicators, chat-title notifications, and optional manual ordering instead of sorting by activity. Exact read-clearing predicate unverified. | [Parallel agents](https://www.conductor.build/docs/concepts/parallel-agents); [changelog](https://www.conductor.build/changelog). |
| Herdr | Real terminal panes, tabs, workspaces; sidebar rolls agent states upward. Supports Local and saved SSH machines. | tmux-style `Ctrl+B` prefix; `herdr agent attach reviewer` attaches directly; `Ctrl+B q` detaches and doubled prefix sends a literal prefix. Mouse pane selection/splitting is documented. | Idle/working/blocked; blocked rolls up pane → tab → workspace. “A done agent stays visible until you view it.” Exact dwell/key predicate unverified. Native status reporting and screen-based recognition coexist. | [Docs](https://herdr.dev/docs); [agents](https://herdr.dev/tui/docs/agents/). |
| Rex | Terminal client/server; session picker and tabs. Program status is independent of presentation. | Configurable key sequences and named key modes; examples implement tmux-style tab/pane operations. No claim these examples are defaults. | Unfocused tabs show working spinner/blocked symbols; session picker indicates completed/blocked tasks. Done/error survive process exit and shell prompt. Terminal chooses acknowledgement behavior. | [Installation](https://www.superlogical.com/rex/docs/installation); [status protocol](https://www.superlogical.com/rex/docs/build/program-status.md); [sequences](https://www.superlogical.com/rex/docs/customize/key-sequences.md). |
| Ghostty | Terminal emulator with native tabs/splits, not an agent session database. | Platform-native keyboard/mouse conventions rather than identical defaults across operating systems. Exact switching keys not audited here. | Supports desktop notifications and title control. No verified harness-level read/unread semantics. | [About](https://ghostty.org/docs/about); [OSC 9](https://ghostty.org/docs/vt/osc/9). |
| Claude Code: resume | Saved conversations tied to project directories; `/resume` switches conversations; named sessions and picker. | `claude --continue`, `claude --resume`, `--resume <name>`; `/resume`. Current docs also describe opening a running background conversation rather than copying its transcript. | Restores conversation/state; compacted conversation opens at “Conversation compacted.” Resume is distinct from stopping/restarting a background process. | [Sessions](https://code.claude.com/docs/en/sessions). |
| Claude Code: tasks/subagents | Subagents work within a session; running Bash commands/subagents may be backgrounded. `/tasks` is not the task checklist. | `Ctrl+B` backgrounds a running task; tmux users press twice. `/tasks` opens running shells/subagents; `Ctrl+T` toggles checklist. | Subagent results and permission handling belong to the parent-session workflow. Do not equate this with independent-session orchestration. | [Interactive mode](https://code.claude.com/docs/en/interactive-mode); [subagents](https://code.claude.com/docs/en/sub-agents). |
| Claude Code: agent view | Research-preview table of independent local background conversations, plus peek/reply panel and full attach. Sessions continue when the table closes. | `claude agents`; arrows select; Space peeks/replies; Enter/Right attaches; Left on empty prompt detaches. `/bg` moves a conversation into background. `?` gives contextual help. | Working, Needs input, Idle, Completed, Failed, Stopped. Groups prioritize review/input; notifications on needs-input/finish/failure. Footer counts waiting sessions; the introductory Left-arrow hint expires after ten seconds. No verified general “done unread cleared on dwell” rule. | [Agent view](https://code.claude.com/docs/en/agent-view). |
| Codex CLI, inspected source | Primary thread and tracked agent threads; `/subagents` picker, contextual footer, stable first-seen traversal order. | `Alt+Left/Right` previous/next agent. macOS `Alt+B/F` fallback is allowed only when composer is empty, protecting word motions in drafts. | Picker groups waiting threads first, while hotkey traversal stays spawn-ordered. Inactive-thread pending approvals have their own set. Exact completion-read clearing unverified. | `codex/codex-rs/tui/src/app/agent_navigation.rs:1–56`; `codex/codex-rs/tui/src/multi_agents.rs:107–178`. |
| Codex app | Detailed current app session layout was **not verified**. Old features URL redirects to a general ChatGPT features index. CLI source is not evidence of the proprietary app UI. | App-specific keys unverified. | App-specific badges/read predicates unverified. | [Attempted features URL](https://developers.openai.com/codex/app/features), redirect to [index](https://learn.chatgpt.com/docs/features). |
| OpenCode, public docs | Session list and parent/child sessions. | Leader `Ctrl+X`; leader `l` lists sessions, `n` creates; leader Down opens children; Right/Left cycles children; Up parent. Prefix timeout 2000 ms. | Public keymap is not evidence of exact unread acknowledgement. | [Keybinds](https://opencode.ai/docs/keybinds/). |
| OpenCode, inspected source | Optional open-session tabs, sidebar, quick slots, parent/child navigation. Root tabs aggregate family attention. | `Ctrl+Tab`/`Alt+Down`, reverse `Ctrl+Shift+Tab`/`Alt+Up`; unread `Alt+Shift+Down/Up`; leader digits; leader `w` closes, `Ctrl+Shift+T` reopens. Up parent, Down child picker, Left/Right siblings. Definitions are context-resolved, not all global editor bindings. | Permission/question attention separate from unread error/activity. Focused active route immediately acknowledges idle watermark; background subagent completions signal through the parent. Thus fast cycling can acknowledge results without deliberate review. | `opencode/packages/tui/src/config/keybind.ts:96–161`; `opencode/packages/tui/src/context/session-tabs.tsx:153–169,229–263,479–489`. |
| pi | Saved conversation with an in-file branching tree; `/fork` creates a separate session, `/tree` navigates alternatives in one file. Resume picker searches/names/deletes. | `/new`, `/resume`, `/tree`, `/fork`; these actions have no default app hotkeys in inspected keymap. Picker-local rename `Ctrl+R`, path toggle `Ctrl+P`, sorting `Ctrl+S`, named filter `Ctrl+N`. | No verified built-in dashboard of simultaneously executing independent sessions. Don't mistake branch tree for active-agent fleet. | `pi/packages/coding-agent/docs/sessions.md:5–48`; `pi/packages/coding-agent/docs/keybindings.md:133–145`. |
| Amp | Threads accessible from web/apps/CLI; execution location (orb, runner, local) separate from viewing location. Sidebar pins first, active threads by project, inactive/snoozed/archived sections. | CLI `Ctrl+O` palette; `amp threads continue T-…`; `Ctrl+C Ctrl+N` archives current thread and starts another. | Apps notify when ready; snooze can last until needed, and waiting permission/question resurfaces a snoozed thread. Snooze does not stop execution or automation costs. Exact ordinary read watermark unverified. | [Threads](https://ampcode.com/docs/markdown/threads); [CLI keys](https://ampcode.com/docs/markdown/cli/keybindings); [intro](https://ampcode.com/manual). |
| Crush | Multiple sessions per project; shared backend workspace keyed by resolved cwd. Clients may join the same live conversation; each new invocation starts fresh by default. | Session manager/picker selects existing conversation. `Ctrl+P` command palette; exact session-manager key unverified. | Picker exposes `IsBusy` and `AttachedClients`. Desktop notifications for permission/turn completion only when terminal reports unfocused. Auto selects native locally, OSC over SSH when supported. | [README: shared workspace and notifications](https://raw.githubusercontent.com/charmbracelet/crush/main/README.md). |
| Zed agent panel | Independent agent/terminal threads in one sidebar grouped by project, including linked worktrees; separate history/archive. | Click thread; recent thread switcher cycles forward/backward with Shift. Raw Markdown uses generated action placeholders, so literal platform keys are unverified here. | Sidebar status and agent identity; running threads cannot archive until finished. Configurable desktop/sound notifications when waiting/done; exact unread rule unverified. | [Parallel agents](https://raw.githubusercontent.com/zed-industries/zed/main/docs/src/ai/parallel-agents.md); [agent panel](https://raw.githubusercontent.com/zed-industries/zed/main/docs/src/ai/agent-panel.md). |
| Cursor background/cloud agents | Current docs call these Cloud Agents: isolated VMs, separate branches, parallel execution independent of local connectivity. Desktop/web/mobile/Slack/API entry points. | Desktop Cloud dropdown under input; web agents dashboard. Current switching keys and unread semantics unverified. | Shared run URLs expose conversation, changes, artifacts subject to team and repository access; screenshots/videos/logs support review. Exact approval badge treatment unverified. | [Cloud agents](https://cursor.com/docs/cloud-agent). |
| tmux | Persistent server sessions → windows → panes; chooser plus status line. | Prefix `Ctrl+B`; `s` session picker, `w` window picker, `n/p` next/previous, `l` last window, digits direct; `?` keys; doubled prefix passes through. | Bell/activity markers; prefix Meta+n/p goes to next/previous marked window. Activity is not semantic approval or success. | [tmux manual](https://raw.githubusercontent.com/tmux/tmux/master/tmux.1). |
| Zellij | Mode-based multiplexer with configurable default and unlock-first presets. | Documented example: `Ctrl+G` locked mode, `Ctrl+P` pane mode, h/j/k/l pane focus, Alt navigation. Presets/configuration can change this. | Lock mode is an explicit way to stop multiplexer shortcuts conflicting with inner applications. Semantic agent completion acknowledgement unverified. | [Keybindings](https://zellij.dev/documentation/keybindings). |

### What wrappers provide beyond switching

Conductor documents a branch/environment/review unit, not merely more tabs; Herdr preserves actual PTYs/processes and distinguishes detach, saved layout, screen-history replay, native agent resume, and live process handoff. Cursor/Amp also supply remote execution environments. Therefore “users no longer need a wrapper” is not established by adding a sidebar. It depends on whether their unmet need is **attention routing**, **process persistence**, **code isolation**, **remote execution**, or **coordination**. The first is a smaller product surface than the others. [Conductor parallel agents](https://www.conductor.build/docs/concepts/parallel-agents); [Herdr session state](https://herdr.dev/tui/docs/session-state/); [Cursor](https://cursor.com/docs/cloud-agent); [Amp threads](https://ampcode.com/docs/markdown/threads).

### Terminal attention mechanisms: state is not notification

| Mechanism | Verified form/behavior | Trade-offs and terminal/tmux caveats | Source |
|---|---|---|---|
| BEL | Codex has a bell backend and uses it when auto detection does not select OSC 9. | Lowest-information signal; no session identity, approval distinction, durable unread state, or guaranteed OS notification. | `codex/codex-rs/tui/src/notifications/mod.rs:20–33`. |
| OSC 0/2 titles | Ghostty documents window/icon-title controls; Claude agent view sets title to e.g. `2 awaiting input · claude agents`. | Useful outer-terminal/tab label, not a queue. A multiplexer may own or rewrite titles. Never place secrets or raw control characters in them. | [Ghostty OSC index](https://ghostty.org/docs/vt/osc/9); [Claude agent view](https://code.claude.com/docs/en/agent-view). |
| OSC 9 | `ESC ] 9 ; text ST`; iTerm2 and Ghostty document desktop notification. | Ghostty warns about collision with numeric ConEmu OSC 9 subcommands. Codex auto-selects OSC 9 for Ghostty/iTerm2/Kitty/Warp/WezTerm; that is Codex's policy, not a universal support guarantee. | [Ghostty](https://ghostty.org/docs/vt/osc/9); [iTerm2](https://iterm2.com/documentation-escape-codes.html); `codex/codex-rs/tui/src/notifications/mod.rs:58–66`. |
| OSC 777 | Codex emits `ESC ] 777 ; notify ; Codex ; body ST` when explicitly configured. | Codex replaces body semicolons, strips controls, and wraps for tmux. This verifies a producer, not universal emulator support. | `codex/codex-rs/tui/src/notifications/osc.rs:59–83`. |
| Kitty OSC 99 | `OSC 99 ; metadata ; payload ST`; title/body, notification IDs, activation/close reporting, updating/closing notifications, capability querying. | Richer actionable notifications, but requires supported terminal and input/reply routing; don't assume Ghostty implements every Kitty extension. | [Kitty desktop notifications](https://sw.kovidgoyal.net/kitty/desktop-notifications/). |
| iTerm2 extras | OSC 1337 RequestAttention; OSC 9;4 progress; OSC 21337 indicator/status/status-color. | Presentation-specific extensions. Native dot/progress does not itself provide agent authorization or reviewed-result semantics. | [Escape codes](https://iterm2.com/documentation-escape-codes.html). |
| Rex/Herdr OSC 7501 | Semantic idle/working/blocked/done/error, blocked kind permission/question/auth, record identity/hierarchy, progress and text, optional detection. | Persistent current truth unlike notification events; emerging protocol, not established cross-terminal standard. Rex decides presentation. OpenCode inspected source emits root plus pending-session records. | [Rex protocol](https://www.superlogical.com/rex/docs/build/program-status.md); [Herdr](https://herdr.dev); `opencode/packages/tui/src/context/program-status.ts:15–74`. |
| tmux passthrough | Codex wraps OSC in DCS `tmux;`, doubles embedded ESC bytes, and sanitizes text. | Multiplexer configuration/support still matters. Test terminal × mux combinations, not `$TERM` alone. | `codex/codex-rs/tui/src/notifications/osc.rs:29–35,59–83`; [tmux manual](https://raw.githubusercontent.com/tmux/tmux/master/tmux.1). |

**Being a good tmux citizen is more than not using Ctrl+B.** Modified Enter can collapse to plain Enter; pi documents CSI-u/extended-key setup by tmux version. Claude documents doubled Ctrl+B. Fullscreen TUIs own their scrollback: Claude warns tmux copy mode/native terminal scrolling show only the viewport of an attached background conversation. Give internal search/copy/scroll and conventional fallback keys. `pi/packages/coding-agent/docs/tmux.md:1–55`; [Claude interactive](https://code.claude.com/docs/en/interactive-mode); [agent view](https://code.claude.com/docs/en/agent-view).

### The author's “spun past done too fast” question

Verified counterexamples/alternatives:

- OpenCode TUI acknowledges an unread idle watermark as soon as the terminal is focused and the active route names the session; no dwell timer in that effect. The web route likewise marks viewed only for a focused window. This prevents hidden-window acknowledgements but does **not** establish reading. `opencode/packages/tui/src/context/session-tabs.tsx:229–263`; `opencode/packages/app/src/session/route.tsx:251–283`.
- OpenCode distinguishes successful/failed/interrupted outcome from viewed time, and offers web “mark unread” separately. This preserves the result even after its unread indicator clears. `opencode/packages/schema/src/session.ts:44–54`; `opencode/packages/app/src/session/session-read-menu-item.tsx:33–51`; `opencode/packages/app/src/shell/notifications/notification.tsx:74–75`.
- Rex's done/error survive exit and shell prompts, but the protocol explicitly leaves clearing to the terminal, suggesting return-and-keypress as an example—not a mandated rule. Herdr says “until you view it,” without a retrieved exact threshold. [Rex](https://www.superlogical.com/rex/docs/build/program-status.md); [Herdr agents](https://herdr.dev/tui/docs/agents/).

**Distinct acknowledgement options** (synthesis, not observed universal practice):

| Option | Cost | Serves / risk |
|---|---|---|
| Clear unread on focused selection | Minimal state; immediate feedback. | Fast routine checking; accidental clearing during rapid cycling. Never erase underlying completed outcome. |
| Preview while cycling; commit with Enter/key release | Adds preview-versus-open state and mouse parity. | Deliberate triage without destructive browsing; another interaction distinction to learn. |
| Clear after focused dwell plus result visibility | Timer, viewport/exposure logic, fake-clock tests, cross-client races. | Less incidental clearing; duration still cannot prove comprehension. No optimal threshold verified. |
| Explicit reviewed/acknowledge action | Extra frequent keystroke, batch operation needed. | High-assurance review queues; may accumulate stale badges. Keep read and reviewed separate. |

### Layout options

| Option | Cost | Whom it serves |
|---|---|---|
| Picker plus compact attention count | Lowest persistent width; one invocation to inspect fleet. | Single-window/narrow-terminal and existing tmux users. |
| Collapsible vertical session rail | Horizontal space, truncation/grouping/scroll policy. | Several named concurrent tasks and parent/child context. |
| Open-session tabs plus searchable history picker | Tab overflow; open/recent/all need distinct meaning. | Small working set, direct digits, familiar close/reopen. |
| Fullscreen attention table with peek/attach | Another navigable surface and lifecycle contract. | Supervising many independent jobs; Claude's agent view is a retrieved example. |

### Patterns, pitfalls, and user feedback

**Strong patterns (synthesis):** aggregate off-focus approvals without stealing focus; show exact originating session/tool when opening an approval; stable hotkey order even if a picker prioritizes attention; independent success/failure and read/review state; do not make terminal notifications the sole durable indicator. Codex's stable traversal versus waiting-first picker and OpenCode's separate family attention are concrete precedents. `codex/codex-rs/tui/src/app/agent_navigation.rs:18–56`; `opencode/packages/tui/src/context/session-tabs.tsx:153–169`.

**Clear pitfalls:** silently treating screen-scraped idle as authorization; background modal focus theft; reordering the cycle as jobs finish; auto-acknowledging just because a hidden client has the session loaded. Herdr explicitly warns screen inference can misclassify unfamiliar approval UI and that idle is not permission to act. [Herdr agents](https://herdr.dev/tui/docs/agents/).

**Quality, praise, complaints:** Ghostty's author identifies native controls, platform-consistent shortcuts, system integration, rich terminal protocols, and performance across startup/scrolling/IO as quality goals, and reports unsolicited user surprise at speed. That is a vendor anecdote, not an independent benchmark. [About Ghostty](https://ghostty.org/docs/about). A Zed user reports indistinguishable terminal icons and no background execution feedback forcing repeated polling; this concerns terminal tabs, not necessarily the agent sidebar. [Issue #64360](https://github.com/zed-industries/zed/issues/64360). Conductor's changelog records fixes for sidebar jumping, changing activity order, and status-animation CPU usage—maintenance evidence of these costs, not measured prevalence. [Changelog](https://www.conductor.build/changelog).

**Unanswered:** How many simultaneously active sessions are typical? Is selection enough, or must completion be explicitly reviewed? Does acknowledgement synchronize across devices? Should attention hotkeys freeze a traversal snapshot? How should 80-column terminals expose ancestry? Is process persistence in scope, or can tmux remain its owner? No retrieved study answers these product-specific questions.

## 2. Keyboard models: expertise without permanent teaching UI

### Comparison of verified mechanisms

| Model/tool | Facts and keys | Expert/newcomer trade-off | Source |
|---|---|---|---|
| Vim/Neovim | Modal editing separates inserted characters from commands; Kakoune's comparison describes Vim's operator→object grammar, e.g. `3dw`. | Composable, short command vocabulary after learning; pending operators/mode errors require feedback. This is a model description, not a controlled speed comparison. | [Kakoune rationale](https://kakoune.org/why-kakoune/why-kakoune.html); [Neovim docs](https://neovim.io/doc/user/starting/). |
| Kakoune | Selection/object→verb, immediate visible selection, multiple selections; `g` prefix produces info box listing recognized keys; fuzzy completion. | Can inspect/correct target before action; imports different editing grammar from Vim. Author's learnability argument, not independent evidence. | [Why Kakoune](https://kakoune.org/why-kakoune/why-kakoune.html). |
| Helix | Normal/insert/select modes; normal mode has goto `g`, match `m`, view `z`, space and window minor modes; selection operations and picker-specific bindings. | Selection-first commands and structured prefixes; text-editor complexity is not automatically warranted for a chat application. | [Keymap](https://docs.helix-editor.com/keymap.html). |
| Emacs which-key | Displays available continuations after an incomplete prefix; adjustable idle delay. | Recognition when needed without a permanent reference sheet; prefix tree must be coherent. | [which-key README](https://raw.githubusercontent.com/justbur/emacs-which-key/master/README.org). |
| Emacs Transient | Retrieved README and source manual describe keyboard-driven command menus and prefix/suffix/infix commands/options. | Rich command-specific configuration before execution; heavier interaction than a one-action picker. Not equivalent to an ordinary menu tooltip. | [Transient manual source](https://raw.githubusercontent.com/magit/transient/main/docs/transient.texi). |
| lazygit | Context-specific actions, `?` bindings menu, `/` view filtering/search; flat/tree file view and fold/expand actions. | Same key reused by focused context; focus must be visually unambiguous. | [Generated keybindings](https://raw.githubusercontent.com/jesseduffield/lazygit/master/docs/keybindings/Keybindings_en.md). |
| k9s | `?` active mnemonics/help; `:` resource commands and arguments (`pod ns-x`), `Ctrl+A` aliases; delete requires Tab/Enter confirmation. | Discoverable command language plus local actions; command semantics still need learning. | [Commands](https://k9scli.io/topics/commands/). |
| yazi | Arrow and h/j/k/l parity, multi-key groups (`g g`, `c c`, comma sorting), selection mode, tabs, task manager `w`. | Familiar navigation for both newcomers and Vim users; text-filter focus must take precedence over single-letter actions. | [Quick start](https://yazi-rs.github.io/docs/quick-start/). |
| gitui | Advertises context-based help and customizable Vim-like bindings; explicitly keyboard-only control in README. | Useful context-help precedent, **not** a mouse-first-class precedent. Exact help key not verified. | [README](https://raw.githubusercontent.com/gitui-org/gitui/master/README.md). |
| VS Code / Zed | Command palettes search actions; Zed documents `Cmd/Ctrl+Shift+P` and narrowing `new file` to `workspace: new file`. | Vocabulary search avoids memorizing each binding; direct shortcuts still matter for repeated actions. | [VS Code UI](https://code.visualstudio.com/docs/getstarted/userinterface); [Zed palette](https://zed.dev/docs/command-palette). |
| Telescope / fzf | Telescope fuzzy lists with modular pickers/sorters/previewers, insert and normal picker modes, `?` normal-mode action help. fzf supports fullscreen, height/inline and tmux popup layouts plus previews. | Reusable navigation/search grammar; layout and preview should fit content rather than become mandatory chrome. | [Telescope](https://raw.githubusercontent.com/nvim-telescope/telescope.nvim/master/README.md); [fzf](https://raw.githubusercontent.com/junegunn/fzf/master/README.md). |
| Claude Code | Readline-like prompt keys; editor Vim mode via `/config`, Esc/Ctrl+[ normal, motions/operators/text objects/visual mode; retains mode/cursor across transcript/panels. `Ctrl+O` transcript; `?` viewer help. | Optional familiar prompt grammar; input normal mode is distinct from transcript focus. Left on empty input can enter agent view even from Vim modes. | [Interactive mode](https://code.claude.com/docs/en/interactive-mode). |
| Codex, inspected | Runtime precedence context→global→defaults, duplicate binding validation; Vim composer contexts/operators/search/text objects; `/vim` and “Start in Vim mode” configuration. | A real optional composer mode exists in this snapshot; older assumptions that Codex lacks Vim are unsafe. | `codex/codex-rs/tui/src/keymap.rs:1–13,74–95`; `codex/codex-rs/tui/src/keymap/bindings.rs:385–446`; `codex/codex-rs/tui/src/config_panel/mod.rs:371–372`. |
| OpenCode | Leader `Ctrl+X`, configurable timeout, palette `Ctrl+P`; public docs expose which-key controls. Inspected diff view has j/k, gg/G and `?`. | Namespaced application commands coexist with ordinary prompt entry. Which-key controls are verified; exact delayed-popup behavior and built-in prompt Vim parity are unverified. | [Keybinds](https://opencode.ai/docs/keybinds/); `opencode/packages/tui/src/config/keybind.ts:41–90`. |
| pi | Named configurable actions; Esc abort, Ctrl+C clear/exit, Ctrl+G external editor, Ctrl+O tool expansion, Ctrl+T thinking toggle. Extension API can replace editor with `VimEditor`; documented example `modal-editor.ts`. | Small core plus extensibility; Vim example is **not** proof Vim is the default built-in editor. | `pi/packages/coding-agent/docs/keybindings.md:120–167`; `pi/packages/coding-agent/docs/extensions.md:3116–3141,3326`. |
| Amp | `Ctrl+O` palette; configurable chords, `Ctrl+G` external editor, double Esc interrupt, Ctrl+J newline fallback. | Chords give namespaces; doubled Esc avoids a single Esc immediately interrupting. Prompt Vim support unverified. | [CLI keybindings](https://ampcode.com/docs/markdown/cli/keybindings). |
| Crush | `Ctrl+P` palette, `Ctrl+L` model picker; themes preview while navigating, Enter accepts, Esc reverts. | Recognition/preview are explicit. Exact prompt Vim mode unverified; guessed raw keymap paths returned 404. | [README](https://raw.githubusercontent.com/charmbracelet/crush/main/README.md). |
| Rex | Bind arbitrary sequences with `>` and named modes with `mode/key`; Esc cancels sequence. Prefix-only and immediate binding conflict: latest binding wins. | Programmable small vocabulary; collisions need inspection. `rex keymap` lists bindings, source locations, mode properties. | [Sequences](https://www.superlogical.com/rex/docs/customize/key-sequences.md); [modes](https://www.superlogical.com/rex/docs/customize/key-modes.md). |

### Input-centric chat: distinct options

| Option | Cost | Serves |
|---|---|---|
| Always type into composer; application commands behind leader/palette | Simplest focus model, two-key frequent app actions. | Newcomers/readline users; expert app navigation still short. |
| Optional Vim **composer** | Motions/operators/register/undo semantics and visible mode; not merely h/j/k/l. | Existing Vim users writing substantial prompts. |
| Separate transcript navigation mode/focus | Clear transition and return-to-draft contract; selection/search/copy implementation. | Experts inspecting long transcripts without leaving terminal. |
| Selection-first transcript objects | Stable targets for turn/tool/message; visual selection before copy/expand/fork. | Structured review; costs an object model but not a full text editor. |
| Context surfaces plus on-demand help | Common dispatcher, context help, mouse parity, conflict validation. | Mixed experience users, particularly when actions vary by selection. |

These can coexist only if mode and focus have separate meanings. “Normal” must not silently mean prompt editing in one place and destructive transcript commands in another. The retrieved Claude example preserves prompt mode while opening panels, and Zed explicitly distinguishes transcript-focused scrolling from message-editor focus. [Claude interactive](https://code.claude.com/docs/en/interactive-mode); [Zed agent panel](https://raw.githubusercontent.com/zed-industries/zed/main/docs/src/ai/agent-panel.md).

### Discoverability without perpetual tips

**Strong patterns (synthesis):** one action registry feeds dispatcher, palette and current-binding help; prefix continuation help after a short wait; `?` overlay where `?` is not literal input; searchable palette for rare actions; keyboard labels updated after remapping. Kakoune/which-key, Telescope, lazygit/k9s, and Codex's explicit runtime validation supply concrete examples. Sources: table above; `codex/codex-rs/tui/src/keymap.rs:8–13,74–85`.

**Clear mistakes:** global single-letter commands while typing; stale hard-coded hints after remapping; permanent tutorial text consuming the status line; Esc simultaneously meaning cancel menu, leave insert mode and kill turn; claiming a leader avoids *all* conflicts. Ctrl+X already participates in readline external-editor chords; Ctrl+B is tmux prefix; Ctrl+S may be terminal flow control; Ctrl+I/Tab and Ctrl+[/Esc can be indistinguishable without enhanced reporting. Retrieved concrete precedents include Claude's `Ctrl+X Ctrl+E`, doubled Ctrl+B, and pi's modified-Enter warning. [Claude interactive](https://code.claude.com/docs/en/interactive-mode); `pi/packages/coding-agent/docs/tmux.md:1–55`.

Mouse users remain first-class when row click selects, a visible disclosure expands, context menu offers the same commands, and native text-selection escape is documented. pi's tool region accepts left-click expansion; Amp documents Shift-drag/right-click to bypass the TUI and use terminal-native behavior. Keyboard-only gitui is not evidence for mouse accessibility. `pi/packages/coding-agent/src/modes/interactive/components/tool-execution.ts:166–170`; [Amp settings](https://ampcode.com/docs/markdown/cli/settings).

**Evidence limitation:** no controlled study comparing these harness keyboard models was retrieved. Kakoune's rationale, which-key documentation, and vendor claims describe mechanisms or advocacy, not experimentally established newcomer/expert superiority. An attempted Microsoft Research CommandMaps publication page timed out; a guessed hotkey-study PDF returned 404. Do not cite either as read.

**Unanswered:** Is app navigation frequent enough to justify a normal mode? Which prefixes survive the actual terminal/tmux/Zellij population? Can help disappear after the first uses while remaining one action away? Which mouse/keyboard actions must preserve a multiline draft? What is the minimum honest Vim subset, rather than an incompatible imitation?

## 3. Menus, pickers, trees, and command arguments

### Comparison of verified mechanisms

| Tool | Layout, matching, preview, hierarchy | Command discovery versus arguments | Source |
|---|---|---|---|
| fzf | Fullscreen default, `--height` partial-height layout, tmux popup integration, fuzzy filtering, optional preview window and preview bindings. | Selects candidates; shell/application decides what a selected result means. Preview can run an external command, so it is not intrinsically side-effect-free. | [README](https://raw.githubusercontent.com/junegunn/fzf/master/README.md). |
| Telescope | Configurable layouts/themes, pickers, sorters, previewers; list navigation and preview scrolling are separate actions; insert/normal help. | A picker invokes an action on a selected item; does not require every action's argument language to live in the fuzzy query. | [README](https://raw.githubusercontent.com/nvim-telescope/telescope.nvim/master/README.md). |
| VS Code / Zed | Palette narrows action vocabulary; Zed describes searching `new file` to find `workspace: new file`. | Names/search are distinct from the command's eventual interaction. Detailed argument widgets vary by action and were not comprehensively audited. | [VS Code UI](https://code.visualstudio.com/docs/getstarted/userinterface); [Zed palette](https://zed.dev/docs/command-palette). |
| Claude Code | `/resume` picker; slash commands can have arguments; e.g. `/resume <name>`, `/compact` instructions. Current command completion also works mid-prompt. | Slash invocation is an input language, not just a modal action picker. `/resume` with no argument opens selection; supplied name can directly identify a session. | [Sessions](https://code.claude.com/docs/en/sessions); [interactive mode](https://code.claude.com/docs/en/interactive-mode). |
| OpenCode | Session timeline/list and palette action definitions; full-screen diff toggle, file tree, mouse-controlled tree in inspected diff view. | `command.palette.show` is separate from session/other command actions. Exact palette argument-flow implementation not audited. | `opencode/packages/tui/src/config/keybind.ts:57–90,110–123`. |
| pi resume picker | Search, rename, delete; path display, alternate sorting and named-only filter. | `/resume` opens picker; command handlers remain separate from search state. | `pi/packages/coding-agent/docs/sessions.md:14–34`; `pi/packages/coding-agent/docs/keybindings.md:133–145`. |
| pi tree navigator | Fold/unfold branch segments; user-only, no-tools, labeled-only and all filters; edit label; label timestamps. | `/tree` chooses conversation position, while `/fork` creates separate session. Hierarchy has an actual semantic meaning, not decorative indentation. | `pi/packages/coding-agent/docs/keybindings.md:169–183`; `pi/packages/coding-agent/docs/sessions.md:36–48`. |
| lazygit | File tree or flat view, directory collapse/expand, all-fold/all-expand, selected-file diff and panel focus. | Context-specific actions affect selected resource; `/` filters/searches the view. | [Keybindings](https://raw.githubusercontent.com/jesseduffield/lazygit/master/docs/keybindings/Keybindings_en.md). |
| yazi | Direct parent/current/preview navigation behavior; arrow/hjkl movement; separate preview seeking; selection and tab operations; fzf integration. | Interactive prompts and shell commands are distinct from navigating/choosing files. | [Quick start](https://yazi-rs.github.io/docs/quick-start/). |
| k9s | Resource navigation with command aliases and namespace arguments. | `:pod ns-x` is an explicit command plus argument; `Ctrl+A` lists aliases and `?` current commands. | [Commands](https://k9scli.io/topics/commands/). |
| Crush | Palette launches theme list; navigation live-previews, Enter accepts, Esc restores old theme. | Discovery then parameter selection, with reversible preview before commit. | [README](https://raw.githubusercontent.com/charmbracelet/crush/main/README.md). |
| Claude agent view / Conductor | Agent view Space opens recent-output/question peek without entering full conversation. Conductor chat search expands thinking/tool groups hiding a match. | Peeking/searching should reveal enough context before committing to a deeper surface. | [Agent view](https://code.claude.com/docs/en/agent-view); [Conductor changelog](https://www.conductor.build/changelog). |

### Distinct layout/argument options

| Option | Cost | Serves / limitations |
|---|---|---|
| Centered overlay, filter + dense rows | Smallest common picker; limited vertical room. | Commands/models/small session sets; can hide transcript context behind it. |
| Fullscreen list with optional preview | More space, explicit navigation destination and return state. | Hundreds of sessions, long names, hierarchy, substantial preview. |
| Inline completion under composer | Minimal transition; may push transcript or overlap status. | Slash names, mentions, short arguments; poor for deep trees/long previews. |
| Tree list with fold and search-as-flat-results | Need identity, ancestor context, match/reveal and fold policy. | Parent/child sessions and branched histories; avoid making user unfold every path to find a leaf. |
| Palette selects action, then argument editor/picker | Shared command schema and a second step; direct typed form can bypass selection. | Newcomers discovering commands and experts entering `/command arguments`; avoid two unrelated implementations. |

### Patterns and pitfalls

**Strong patterns (synthesis):** preserve selection by stable ID when results refresh; show a title plus enough disambiguating context (project/path/parent/status), not only UUID; highlight matched text; make preview optional on narrow screens; distinguish selection from invocation and preview from mutation. Codex explicitly records picker row IDs to restore cursor on refresh, and Conductor's changelog calls out owner/repo disambiguation and skipping collapsed workspace groups for numeric switching. `codex/codex-rs/tui/src/app/agent_navigation.rs:55–56`; [Conductor changelog](https://www.conductor.build/changelog).

**Clear mistakes:** search field hijacked by single-letter app keys; switching/reordering the highlighted candidate as async results arrive; fuzzy query doubling as an unmarked command-argument parser; mandatory side preview leaving names unreadable; a tree whose mouse disclosure has no keyboard equivalent for required workflows. OpenCode's inspected diff definition explicitly deprecates keyboard tree navigation as mouse-controlled—a concrete trade-off, not a pattern to copy unquestioningly for power-user session trees. `opencode/packages/tui/src/config/keybind.ts:74–79`.

A coherent separation can offer three entry paths to the **same command**: direct hotkey; palette search then argument selection; `/command args` for textual invocation. This is a synthesis option, not a claim every compared product already has a unified schema. The costs are argument validation, cancellation semantics and identical behavior across paths.

**Unanswered:** Does session search include transcript content or only titles? How expensive is live preview? Does filtering expose collapsed descendants and restore old folds when cleared? Should arguments be edited in composer or a transient form? Which dense fields can truncate safely? No comparative density/selection-time measurements were retrieved.

## 4. Status, phases, progress, timing, tokens, and cost

### Comparison of exact retrieved displays/data

| Tool/source | Verified phase/display | Counters and caveats | Evidence |
|---|---|---|---|
| Codex live status | Default `Working`; test expects `Working (0s • esc to interrupt)`. Compact elapsed formatting handles seconds, minutes, hours. | Elapsed/interrupt information kept ahead of optional context suffix, avoiding its truncation first. | `codex/codex-rs/tui/src/status_indicator_widget.rs:75–100,227–268,458`. |
| Codex reasoning/compaction/reconnect | `Thinking`; `Compacting context`; `Reconnecting to server…`; history tests include `Reconnecting... 2/5`. | Observable UI distinctions, not evidence of a separate public “request sent” versus TTFT phase. | `codex/codex-rs/tui/src/chatwidget/status_state.rs:186–192`; `codex/codex-rs/tui/src/chatwidget/compaction.rs:6`; `codex/codex-rs/tui/src/chatwidget/reconnect.rs:51`; `codex/codex-rs/tui/src/chatwidget/tests/history_replay.rs:1791`. |
| Codex completed turn | Snapshots: `Worked for 12s • 2:32 PM`; older timestamp becomes `Sep 6 at 2:32 PM`; tools annotation includes `Local tools: 3 calls (2.5s)`. | Persistent completion summary differs from disappearing spinner; display duration without timestamp if timestamp absent. | `codex/codex-rs/tui/src/history_cell/separators_tests.rs:44–65,126–157`. |
| OpenCode exploration | `Exploring: …` becomes `Explored: …`; counts tool classes (grep/glob/websearch → search; webfetch → fetch). Spinner while incomplete. | Group summary derives from actual tool records; not invented phase narrative. | `opencode/packages/tui/src/routes/session/group-view.tsx:110–157`. |
| OpenCode retry | `⚠ Retrying in ${seconds()}s` / `Retry due`, plus `attempt ${retry().attempt}`. | Countdown is to the retry, not an ETA for task completion. | `opencode/packages/tui/src/routes/session/index.tsx:2563`. |
| OpenCode session state | Outcome succeeded/failed/interrupted; busy, idle, viewed; session cost and token usage fields. | Finished success is not inferred from “not busy”; timestamps distinguish ongoing run and last completed run. | `opencode/packages/schema/src/session.ts:32–55`. |
| pi retry | `Retrying (${attempt}/${maxAttempts}) in ${seconds}s... (${keyText("app.interrupt")} to cancel)`. | Attempt bound, countdown and current cancel binding all displayed. | `pi/packages/coding-agent/src/modes/interactive/components/status-indicator.ts:56`. |
| pi compaction | `Compacting context...`; auto form `Auto-compacting...`; optional `Context overflow detected, ` prefix. | Manual/automatic and overflow cause distinguished. | `pi/packages/coding-agent/src/modes/interactive/components/status-indicator.ts:90–91`. |
| pi footer | Token totals, cache read/write (`R`, `W`), cache-hit proportion when known, `$…` to three decimals, `(sub)` for subscription-backed use; context percentage/window, `?` when unavailable. | Context gets warning/error colors over 70%/90%. Cached footer stats avoid scanning entire session each frame. | `pi/packages/coding-agent/src/modes/interactive/components/footer.ts:98–117,159–212`. |
| Claude status line | Custom script receives model, directory, session ID/name, prompt ID, context usage, cost, wall-clock session duration/API duration, line changes and more. | `cost.total_cost_usd` explicitly estimated client-side list-price cost, may differ from bill. Session duration accumulates across resumes, excluding stopped time. Script runs locally, no API tokens; optional timed refresh. | [Status line](https://code.claude.com/docs/en/statusline). |
| Claude agent view | Working/Needs input/Idle/Completed/Failed/Stopped; sleeping loop has count/countdown; row summaries and PR status. | Row summaries are short billable model requests, including mid-turn rewrites. This is a cost/latency/privacy trade-off, not free status computation. | [Agent view](https://code.claude.com/docs/en/agent-view). |
| Amp | Cost shown by default via `amp.showCosts`; sounds at done/blocked, terminal bell over SSH or forced. | Setting confirms cost visibility, not exact accounting accuracy or phase timing. | [CLI settings](https://ampcode.com/docs/markdown/cli/settings). |
| Rex protocol | Working, blocked with reason, done/error; optional numeric progress. Cancel/interruption should report idle; unknown states ignored. | Progress is only valid when program knows it; terminal presentation not mandated. | [Protocol](https://www.superlogical.com/rex/docs/build/program-status.md). |

### Phase coverage: what was and was not established

| Requested distinction | Retrieved evidence | Remaining uncertainty |
|---|---|---|
| Queued user message | pi queues follow-ups/dequeues; Claude and Amp distinguish queued from steer-now behavior. `pi/packages/coding-agent/docs/keybindings.md:166–167`; [Claude interactive](https://code.claude.com/docs/en/interactive-mode); [Amp keys](https://ampcode.com/docs/markdown/cli/keybindings). | User-message queue is not provider admission queue. Provider queued state not verified. |
| Request sent → waiting first token | Claude exposes API durations; Codex distinguishes working/thinking. [Status line](https://code.claude.com/docs/en/statusline); sources above. | No exact retrieved display reliably separates DNS/connect/request-body-sent/provider-queued/first-token across these products. Do not label all pre-output delay “thinking.” |
| Thinking → streaming | Codex state and OpenCode reasoning render strings verified above. | Whether every provider emits genuine reasoning-start event or UI infers it was not established. |
| Running tool | OpenCode counts active/completed tools; Codex MCP cell records duration. `opencode/packages/tui/src/routes/session/group-view.tsx:110–157`; `codex/codex-rs/tui/src/history_cell/mcp.rs:126–127`. | Per-tool elapsed policy/parallel-tool aggregation not comprehensively audited. |
| Waiting approval/question/auth | Claude Needs input; Rex blocked kinds; OpenCode family permission/form signals. Sources in §1. | All products' exact ordering, notification suppression and focus behavior not verified. |
| Retrying/countdown | pi and OpenCode exact strings above; Codex reconnect attempts. | Distinguish transport reconnect from provider retry; no single equivalent retry state assumed. |
| Compacting | pi manual/automatic/overflow; Codex compaction header. | No reliable ETA or progress percentage verified. |
| Tokens/sec and TTFT counters | No exact persistent t/s or TTFT UI verified in the inspected displays. | Unverified, not asserted absent. Token accounting differs in caching/reasoning/stream availability. |

### Distinct options

| Option | Cost | Serves |
|---|---|---|
| One compact truthful phase + elapsed | Small phase reducer; handles missing events explicitly. | Everyone needing confidence the agent is alive without dashboard noise. |
| Compact default + on-demand diagnostics | Detail panel for request/tool timing, tokens, retries, context and cost provenance. | Power users diagnosing latency/cost; keeps frequent screen clean. |
| Dense configurable status line | Width prioritization, user configuration, possible script overhead. | Experts already maintaining status lines/tmux; risk creating configuration work before basic usability. |
| Persistent completion footer | Durable duration/end-time/usage fields and historical rendering. | Reviewing old turns and interruptions; immutable useful facts remain after spinner disappears. |

### Patterns and pitfalls

**Strong patterns (synthesis):** use observed phases; keep approval distinct from failure and running; explicit retry countdown/attempt number; show unknown context/cost honestly; preserve completion duration/end time; prioritize phase and elapsed over decorative/model wording when narrow. pi's `?` and `(sub)`, Claude's explicit estimated-cost contract, and Codex's completion snapshots are especially transferable precedents. Sources: comparison table.

**Clear mistakes:** false percentage for open-ended agent work; “thinking” when actually waiting on human or retry timer; subscription list-price equivalent displayed as an actual bill; cumulative session elapsed called turn duration; countdown without cancellation; high-frequency expensive status recomputation. pi explicitly caches stats because session scans per frame would be costly. `pi/packages/coding-agent/src/modes/interactive/components/footer.ts:98–117`.

**Unanswered:** Is primary elapsed active runtime or wall-clock including user waits? Are tool durations exclusive/inclusive across concurrency? What cost sources exist per provider (actual, estimated, unknown, subscription-equivalent)? Is a sampled rate stable enough to be useful? Are TTFT diagnostics worth persistent width? No benchmark measured status CPU overhead or optimal refresh rate here.

## 5. Transcript presentation and stable reading

### Comparison of verified mechanisms

| Tool | Tool groups and expansion | Subagents, compaction/notices, scrolling | Evidence |
|---|---|---|---|
| OpenCode TUI | Exploration groups summarize counts, expand to children; thinking group changes plus/minus; mouse-up toggles disclosure, hover feedback. Low verbosity summarizes tools/thoughts/instruction loads. | Group anchors provide a distinct disclosure location; subagent navigation is a separate session operation. Exact TUI viewport stability under every expansion was not independently run. | `opencode/packages/tui/src/routes/session/group-view.tsx:110–190,201–223`; `opencode/packages/tui/src/config/keybind.ts:138–141`. |
| OpenCode web | Follow state is explicitly following, returning, detached or anchored; anchored means keep revealed tool in place. | Only reader input releases a tool anchor; window blur ends contact, not the anchor. Merely resting near bottom does not resume following. | `opencode/packages/app/src/session/timeline/machine.ts:22–53,198–213`. |
| pi | Tool renderer stores expanded flag; fallback initially shows preview lines then `... (N more lines, … to expand)`; Ctrl+O global tools action; result accepts left-click expansion. | Thinking toggle independent. `/tree` keeps original branches; compaction adds summary without deleting source entries. Fullscreen transcript has internal search/jump keys and explicit bottom/follow action. | `pi/packages/coding-agent/src/modes/interactive/components/tool-execution.ts:150–170,211–212`; `pi/packages/coding-agent/docs/keybindings.md:99–118,158–167`; `pi/packages/coding-agent/docs/sessions.md:38–58`. |
| Claude Code | Ctrl+O transcript mode expands default-collapsed content, including “Called slack 3 times” and one-line cross-session message previews. | Background tasks are distinct from task checklist; compacted resume opens “Conversation compacted.” Attached background sessions always fullscreen; internal PageUp/PageDown/mouse scrolling. | [Interactive mode](https://code.claude.com/docs/en/interactive-mode); [sessions](https://code.claude.com/docs/en/sessions); [agent view](https://code.claude.com/docs/en/agent-view). |
| Codex CLI | Dedicated MCP, notices and multi-agent history cells; completion separator records elapsed/end time. Multi-agent rendering distinguishes completed/interrupted activity. | Agent picker/inline activity are both represented, rather than every child being an unstructured blob. Exact collapse/click map and expansion scroll stability not verified. | `codex/codex-rs/tui/src/history_cell/mcp.rs:126–127`; `codex/codex-rs/tui/src/multi_agents.rs:309–338`; `codex/codex-rs/tui/src/history_cell/separators_tests.rs:44–65`. |
| Amp | Alt+T expands thinking/tool details; setting controls details; TUI manages transcript selection, with Shift bypass to native terminal selection. | Thread panes expose changes/terminal/artifacts separately; full transcript export available. No exact scroll-anchor implementation verified. | [Keys](https://ampcode.com/docs/markdown/cli/keybindings); [settings](https://ampcode.com/docs/markdown/cli/settings); [threads](https://ampcode.com/docs/markdown/threads). |
| Zed | Transcript pane supports scrolling/jumping by messages when focused, with separate editor-focused scrolling actions. | Threads can open as Markdown. Following agent edits is optional, not implied by viewing thread; notification preferences separate. | [Agent panel](https://raw.githubusercontent.com/zed-industries/zed/main/docs/src/ai/agent-panel.md). |
| Conductor | Chat search expands groups/thinking hiding matches; recent messages load first, older messages fetched when scrolling; outline retains all messages. | Changelog reports long-chat performance and sidebar stability fixes. Exact transcript anchor contract unverified. | [Changelog](https://www.conductor.build/changelog). |

**Exact tree glyph example:** OpenCode's local session-tree test expects `├─`, `│  └─`, and `└─` prefixes for descendants. This verifies tree display in a **session list test**, not that tool-call groups universally use those glyphs. `opencode/packages/tui/test/util/session.test.ts:17–22`.

### Distinct options

| Option | Cost | Serves |
|---|---|---|
| Inline chronological tool rows | Lowest indirection; high transcript volume. | Auditing exact sequence and failures; poor default density for repeated search/read calls. |
| Semantic collapsed groups, lossless expand | Group identity, count/outcome summary, keyboard/click disclosure. | Routine reading without sacrificing underlying data; summary must not conceal errors. |
| Inline child summary + drill into child session | Parent breadcrumb/back-navigation and child lifecycle mapping. | Delegated work; keeps parent readable but preserves evidence trail. |
| Pinned live activity panel + durable transcript events | Two synchronized views and viewport budget. | Supervising parallel tools/agents; avoid letting the panel become the only record. |
| Immutable terminal scrollback versus owned fullscreen transcript | Scrollback is conventional but hard to reflow; fullscreen permits virtualized expand/search but needs internal copy/search and tmux disclosure. | Different terminal habits; “best” depends on whether mutable transcript structure is central. |

### Patterns, pitfalls, and reported complaints

**Strong patterns (synthesis):** collapse repetitive low-risk tool work, not failures/approvals; always preserve exact underlying tool records; anchor expansion at a stable row/item ID; follow only when reader is at the tail; explicit “return to latest”; keep notices typed/visually distinct from assistant prose; label compaction as context transformation rather than pretending earlier work vanished. OpenCode's follow-state machine and pi's retained compaction entries are unusually concrete evidence. Sources: table above.

**Clear mistakes:** appending every background notice into the active streaming line; forced follow while reading old output; using raw scroll offset without stable content identity when preceding rows grow; disappearing tool failure inside a green aggregate; transcript truncation that destroys the only available data rather than merely collapsing its display.

**Reported, not reproduced:** a Claude Code user says a background task notification wipes the assistant message currently streaming; another reports background Bash completion never waking a waiting subagent. These show why “notification delivered,” “transcript retained,” and “agent resumed” need independent testing; they do not prove current versions always fail. [Issue #108903](https://github.com/anthropics/claude-code/issues/108903); [issue #104789](https://github.com/anthropics/claude-code/issues/104789).

**Unanswered:** Is expansion local to a view or persisted/shared? Should failures force-expand only their failed leaf? What happens when a selected tool is compacted/removed? How do tail-follow and keyboard selection interact? Does copy use visible summary or full tool output? Terminal rendering was inspected, not interactively tested across terminals.

## 6. Session identity, short IDs, and ancestry

### Comparison of verified identity schemes

| Tool | Persistent identity and display/reference rules | Implication/trade-off | Source |
|---|---|---|---|
| Git | `git rev-parse --short[=<length>]` produces a unique prefix, length at least 4; default from `core.abbrev`. `--disambiguate=<prefix>` lists matching objects. | A short display is a resolver operation over a namespace, not a permanently unique fixed-length ID. Minimum/display width and persistent identity are different choices. | [git-rev-parse](https://git-scm.com/docs/git-rev-parse). |
| Jujutsu | Commit IDs and change IDs can be referenced by unique prefix; nonunique prefixes error. Default formatting uses `id.shortest(12)` and highlights unique prefix; can display only shortest or prefix/rest separately. | The highlighted portion tells users what is enough to type. `revsets.short-prefixes` affects disambiguation scope; change IDs can have divergent changes. | [Revsets](https://docs.jj-vcs.dev/latest/revsets/); [configuration](https://docs.jj-vcs.dev/latest/config/). |
| Docker | `docker container ls` displays truncated identifiers; `--no-trunc` exposes full output. | Short presentation plus full copy/inspection route. Exact generation algorithm/short-length collision handling not verified in this research. | [container ls](https://docs.docker.com/reference/cli/docker/container/ls/). |
| OpenCode | Generated session ID is `ses_` plus descending identifier. Generator produces 26 chars: 12 timestamp/counter-derived hex chars and 14 random alphanumeric chars; total generated session ID 30 chars. Schema validation accepts a string starting `ses`, not only this generated shape. | Type prefix helps recognition; generator shape must not be mistaken for all valid imported IDs. Timestamp-heavy beginning may provide poor visually discriminating short prefix among nearby sessions; actual shortening UX not verified. | `opencode/packages/schema/src/session-id.ts:1–12`; `opencode/packages/schema/src/identifier.ts:3–31`. |
| Codex | `ThreadId` wraps UUID; new IDs use UUID v7; Display implementation outputs UUID string. | Full standard UUID identity, ordinarily 36-character hyphenated form; not evidence of an 8-character session ID. Picker uses nickname/role when available. | `codex/codex-rs/protocol/src/thread_id.rs:16–31,76–79`; `codex/codex-rs/tui/src/multi_agents.rs:100–103`. |
| pi | Session ID defaults UUID, can be supplied by caller. Entry IDs usually 8-char hex with full-UUID fallback; session entries have parentId tree links. | Do not confuse short **entry** IDs with **session** IDs. Tree ancestry means a branch point, not necessarily a supervising agent. | `pi/packages/coding-agent/docs/session-format.md:3–14,54–66`; `pi/packages/coding-agent/src/core/session-manager.ts:279–283`. |
| Claude Code | Sessions can be named/resumed by name, session reference or transcript path; current statusline provides session_id/session_name. | Human label and durable machine identity coexist. Exact generation algorithm/short-ID resolver limits not verified here. | [Sessions](https://code.claude.com/docs/en/sessions); [statusline](https://code.claude.com/docs/en/statusline). |
| Amp | Thread URLs use `T-…`; same thread reachable through CLI/web/apps, referenced by `@T-…`, with commit trailer `Amp-Thread-ID`. | Deep-link identity across clients and artifacts; exact full suffix length/generator unverified. | [Threads](https://ampcode.com/docs/markdown/threads). |
| tmux | Session/window/pane IDs have `$`/`@`/`%` prefixes and remain stable for their lifetime; names and unambiguous prefixes can also target them. | Short local indexes are useful but not durable global identity after server/session lifetime. | [Manual](https://raw.githubusercontent.com/tmux/tmux/master/tmux.1). |
| OpenCode ancestry | Session info has optional parentID and fork metadata separately. Web header code traverses ancestors with a seen set; TUI has parent/child navigation. | Parent agent relationship and fork provenance should not be conflated; guard against cycles/broken ancestors. | `opencode/packages/schema/src/session.ts:32–38`; `opencode/packages/app/src/session/session-identity-header.tsx:469–473`; `opencode/packages/tui/src/config/keybind.ts:138–141`. |

### Distinct options

| Option | Cost | Serves |
|---|---|---|
| Human title + project + short disambiguated ID | Resolver/display-width logic; rename and duplicate titles. | Most users identifying a task without copying UUIDs. |
| Fixed compact display suffix/prefix, reject ambiguity | Predictable width, but collisions need expansion/chooser. | Dense terminal lists; must never silently pick a candidate. |
| jj-style highlighted unique portion | Namespace/indexing and consistent matching, extra visual semantics. | Heavy CLI users typing references; avoid relying on color alone. |
| Local numbered slots + durable ID underneath | Slots can move/reassign; show scope and avoid treating slot as global identifier. | Fast switching in a small working set. |
| Breadcrumb title path with parent/back actions | Truncation, missing ancestors, fork versus delegation labeling. | Nested agents/branches; title-first route back to origin. |

### Patterns and pitfalls

**Strong patterns (synthesis):** title is a label, not identity; full ID always copyable; short references fail closed on ambiguity; breadcrumb names origin and offers a direct parent/back route; preserve machine identity when renaming; distinguish hierarchy type. Git/jj supply verified disambiguation precedents; OpenCode's separate parent/fork fields and pi's entry/session distinction explain why one generic “child” relation can be misleading. Sources: table above.

**Clear mistakes:** fixed 6/8 hex advertised as globally unique; using array index as persistence key; silently choosing newest when a prefix is ambiguous; showing only long UUIDs; deriving hierarchy from title strings; globally changing command target because a list reordered; assuming a type prefix plus timestamp is the useful part to abbreviate.

**Unanswered:** What is the resolver namespace—current project, all local sessions, shared server, remote history? Must references remain valid after archives/imports? Can short labels change as namespace grows? How are same-title parent/child sessions distinguished in notifications? Should a branch and delegated child have different breadcrumb glyphs? Exact Docker shortened-ID collision handling remains unverified.

## 7. Interaction journaling and local observability

The user's objective requires distinguishing four layers: **conversation transcript** (what agent/user exchanged), **runtime trace** (requests/tools/retries), **semantic interaction journal** (what user selected, dismissed, opened, interrupted), and **terminal recording** (what pixels/bytes were presented). None alone explains the entire interaction. This taxonomy is synthesis, grounded in the distinct mechanisms below.

### Comparison of verified recording mechanisms

| Mechanism/tool | Format and capture | Privacy/control | Overhead and analytical limits | Source |
|---|---|---|---|---|
| asciinema | asciicast v3: JSON header then newline-delimited `[interval, code, data]`; output `o`, optional input `i`, marker `m`, resize `r`, exit `x`. v3 intervals are relative to previous event, not v2 absolute timing. | CLI does **not** capture keyboard input by default; spec recommends explicit user request. Header env should not capture extra variables by default (official recorder captures SHELL). Output itself can contain secrets. | Excellent replay evidence; control bytes reveal keys, not semantic intent; output-volume/storage costs. No measured CPU/storage benchmark retrieved. | [asciicast v3](https://docs.asciinema.org/manual/asciicast/v3/). |
| Vim/Neovim `-w` / `-W` | All typed keys written to scriptout; `-w` appends, `-W` overwrites; replay using `-s`/`:source!`; docs also reference `vim.on_key()`. | Explicit startup operation; captures sensitive typed content. | Compact interaction trace, but timing/context/state/meaning are not supplied by key stream alone. No overhead measurement retrieved. | [Starting](https://neovim.io/doc/user/starting/). |
| Claude local transcripts | Continuously saved conversation `.jsonl`; session docs describe paths/export/locating transcript. Prompt history is separate per working directory; duplicate adjacent prompt entries deduplicate. | Review before export/sharing; transcript can contain conversation/tool data. This is not evidence raw key events are captured. | Useful agent/task analysis, weak for failed command discovery or cycling past a session. | [Sessions](https://code.claude.com/docs/en/sessions); [interactive history](https://code.claude.com/docs/en/interactive-mode). |
| Claude OpenTelemetry | Explicit telemetry enablement; OTLP/prometheus/console exporters as applicable. Session/token/cost/active-time/tool-decision metrics; prompt, tool/API/error/compaction events; prompt correlation ID. | User/admin configured export; prompt/tool detail controls documented. Repository settings cannot choose a telemetry endpoint/capture content in current docs. Anthropic operational telemetry is separate from configured third-party telemetry. | Default documented metric export 60s, log export 5s; batching is not proof negligible overhead. API/turn events still do not capture every UI decision. | [Monitoring](https://code.claude.com/docs/en/monitoring-usage); [statusline prompt_id](https://code.claude.com/docs/en/statusline). |
| Codex normal rollout | Canonical session records persisted JSONL for replay/inspection under sessions; recorder documents jq/fx inspection. | Local persistence != a vendor analytics export. Rollout content still sensitive. | Transcript reconstruction, not a full keystroke/user-exposure journal. | `codex/codex-rs/rollout/src/recorder.rs:1,74–80`. |
| Codex opt-in rollout trace | Local bundle only with `CODEX_ROLLOUT_TRACE_ROOT`; ordered raw events/payload references reduced offline into semantic graph/state.json. | Explicit README: not telemetry, not uploaded; may contain prompts/responses/tool input/output/terminal output/paths. | “Observe first, interpret later”; hot path avoids building final graph. Useful causality between threads/tools/runtime, but no numeric overhead benchmark. | `codex/codex-rs/rollout-trace/README.md:3–37`. |
| Codex OTel prompt event | `codex.user_prompt` logs prompt length; content `[REDACTED]` unless `log_user_prompts`; trace version records counts of text/image/local-image inputs. | Content gating is explicit in code. This alone does not establish every exporter default or retention policy. | Semantic counts without text are useful and smaller; not enough for reconstructing prompt editing. | `codex/codex-rs/otel/src/events/session_telemetry.rs:1173–1212`. |
| OpenCode diagnostic logs | Installed builds document `~/.local/share/opencode/log/opencode.log`, process run ID and role; server role includes session/provider/plugin/permission/tool activity. Heap/CPU profiling is separate. | Docs warn remove keys, authorization headers, prompts, file contents and sensitive data before sharing; heap can include credentials. | Logs aid operations; do not infer a complete user interaction journal. Debug profiles are not normal always-on costs. | [Troubleshooting](https://opencode.ai/docs/troubleshooting/). |
| OpenCode event logger, inspected | Bus logging only selected updates: agent/provider/model/command/config. | Narrow event selection visible in implementation; not a proof of systemwide telemetry policy. | Explicitly not “records everything user did.” | `opencode/packages/core/src/event-logger.ts:7–15`. |
| pi | JSONL append-only tree, messages/tool results/model/thinking changes/usage/compaction/labels; HTML/JSONL export, share upload, `/bug` report may include/omit/summarize transcript. | Ephemeral `--no-session`; docs warn exports may contain prompts/results/file content. Bug report review/export options. | Rich agent trajectory; no verified built-in raw interaction/action journal. Footer caching illustrates avoiding history scans each frame. | `pi/packages/coding-agent/docs/session-format.md:3–14,83–204`; `pi/packages/coding-agent/docs/sessions.md:64–80`; `pi/packages/coding-agent/src/core/session-manager.ts:978–980`. |
| Zed telemetry log | Client metrics/crash reports separate from required hosted-service data. Usage types include feature/tool use, extensions, project stats; Open Telemetry Log action / Help → View Telemetry Log exposes reported events. | Configurable diagnostics/metrics; docs say no code/sensitive project details in client metrics. Random telemetry ID may link to email after login—“anonymous” does not mean un-linkable. | Sends every five minutes or 50 events; rate-limited. Local inspection is a valuable trust/debugging feature. No numeric overhead benchmark. | [Telemetry](https://raw.githubusercontent.com/zed-industries/zed/main/docs/src/telemetry.md). |
| DeepSeek harness product analytics | Explicitly selected events through OTLP/HTTP; consumer owns event occurrence/approved fields; record name/body/timestamp/attributes. Exporter does not automatically collect session data/IDs; ordinary web clients don't collect product events. | Desktop collection policy and explicit field selection; event report API described without message contents/credentials. | Synchronous enqueue, SDK batching/retry; local submission not delivery acknowledgement. | `deepseek-harness/docs/subsystems/product-telemetry.md:5–9,54–60`. |
| DeepSeek harness session telemetry | Canonical ordered ledger mirrors separated from operational signals; dedupe identity `(session.id, session.format_version, event.seq)`; feedback backend has own queue and 4,000,000-byte ceiling. | Sharing full/feedback-only/disabled; on-demand backend requires new explicit feedback to release prefix. | Cursor means handed off, **not delivered**; crashes/retries can lose/duplicate; product and session data not conflated. | `deepseek-harness/docs/subsystems/session-telemetry.md:5,24–60,62–90`. |

### Distinct journal options

| Option | What it buys | Cost / whom it serves |
|---|---|---|
| Existing session transcript only | Task outcomes, model/tool behavior, context usage. | Lowest new complexity; researchers cannot infer abandoned UI actions or actual exposure. |
| Local semantic action journal | Command invoked, source (key/palette/mouse), context/focus, session selected, preview/open/acknowledged, interrupted, popup dismissed. | Schema/versioning and bounded writer; best fit for nonintrusive UX analysis without recording drafts. |
| Explicit terminal recording plus markers | Visual replay and timing of flicker/reflow/scroll bugs. | High-volume potentially sensitive output; opt-in capture, retention, safe sharing/redaction. |
| Runtime trace/OTel linked by turn/request IDs | Correlate UI waits with requests/tools/retry/approval. | Export plumbing, sampling, privacy and overhead budgets; serves performance/reliability diagnosis, not all learnability questions. |
| In-memory bounded recent-event ring, exported with feedback | Useful lead-up to bug report, no indefinite archive. | May lose crash-time evidence and longer-term patterns; explicit review/consent before export. A candidate design, not claimed implemented by every compared product. |

### A minimal analytical vocabulary to evaluate (not a specification)

For the “gold mine” goal, semantic events can answer more with less than indiscriminate keylogging:

- `action.invoked`: stable action ID, invocation source, context, success/cancel/error, elapsed; **not prompt text**.
- `session.previewed`, `session.opened`, `result.acknowledged`: separate events, correlated with completion generation. This makes accidental rapid cycling observable rather than assumed away.
- `attention.created`, `attention.presented`, `attention.opened`, `approval.resolved`: distinguish generated event from actual exposure/response.
- `picker.opened`, `picker.accepted`, `picker.dismissed`: result count, duration, perhaps query length—not raw query/path by default.
- `transcript.follow_changed`, `group.expanded`, `copy.invoked`: identify friction without recording clipboard or full tool output.
- `render.slow`, `journal.dropped`: bounded diagnostics and loss counters; link to build, terminal capabilities, window dimensions and local pseudonymous session reference.

These proposed event names are synthesis inspired by Zed's inspectable action metrics, Codex's separate trace/telemetry contracts, and DeepSeek's explicit record selection and loss semantics—not claims of existing shared standard. Sources: comparison table.

### Patterns and pitfalls

**Strong patterns (synthesis):** local-first with a visible “what is recorded” inspector; content capture separate from action metadata; explicit export/consent/retention; bounded buffers and files; best-effort loss counters rather than blocking input; stable correlation IDs; offline reduction rather than expensive hot-path analysis. Do not represent a queue acceptance as successful export. Zed's log inspection and Codex/DeepSeek's explicit privacy/delivery distinctions are concrete precedents. Sources: table above.

**Clear mistakes:** “anonymous” but includes filenames, drafts, clipboard or stable account-linked IDs without disclosure; always-on raw keylogging; credentials in heap/log export; unbounded all-frame recording; filesystem/network waits in input handler; silently enabling remote analytics from project configuration; automatic model-driven UX changes based on noisy telemetry without review. The last is a product-risk inference, not a measured failure in the tools surveyed.

**Unanswered:** What consent applies to local action metadata versus recording text? How much history survives? What overhead budget (p99 input/render delay, bytes/hour) is acceptable? Can users inspect/delete/export exactly their journal? How to redact paths/identifiers while retaining cross-session causality? Which events demonstrate confusion rather than deliberate exploration? No retrieved vendor benchmark proves negligible overhead, and no turnkey pipeline automatically turns these logs into reliable product improvements.

## Retrieval gaps, alternate routes, and evidence quality

### Initial 403s were overcome

| Initially inaccessible | Alternatives tried | Result |
|---|---|---|
| conductor.build homepage | Browser-like User-Agent; `/docs`; concrete docs links; changelog; docs subdomain. | Homepage/docs/changelog retrieved with User-Agent. Docs subdomain yielded 308; usable main-site docs supplied facts. No remaining claim depends on a blocked homepage. |
| herdr.dev homepage | Browser-like User-Agent; `/docs`; discovered `/tui/docs/…`; web.archive CDX listing. | Live homepage and docs retrieved. CDX listed a snapshot, but snapshot body was not needed or read; no claim relies on archive contents. |
| Zed agent-panel page | GitHub raw guessed path, recursive tree discovery, corrected `docs/src/ai/agent-panel.md`; related parallel-agents/telemetry Markdown; another live docs page. | Initial raw guess 404; corrected source and related docs retrieved. Live command-palette page also retrieved. Original agent-panel 403 remains irrelevant to facts sourced from repository docs. |

### Not retrieved or not sufficiently verified

- **Codex app detailed current UX:** old app features URL returned redirect behavior; curl followed to general `learn.chatgpt.com/docs/features`, which was retrieved but did not establish app session switching/read semantics. Further attempts: `/codex/app`, `/codex/app/commands`, and `/codex/app/features.md` returned 308 in the Python retriever; OpenAI’s introducing-the-app article returned 403 with browser-like User-Agent. No app-specific conclusions imported from CLI memory.
- **Crush Vim/keymap implementation:** README retrieved; two plausible raw paths (`internal/ui/keymap.go`, `internal/tui/keymap.go`) returned 404. Exact Vim mode and session-picker key left unverified.
- **Gitui standalone key-binding file:** guessed `KEY_BINDINGS.md` 404; README retrieved and used only for context-help/customizable Vim-like/keyboard-only claims. Exact help binding left unverified.
- **Rex initial paths:** guessed root `key-sequences`, `key-modes`, `program-status-protocol` returned 404; installation links led to verified `customize/…` and `build/program-status.md` sources.
- **asciinema recording guide:** guessed `/manual/cli/recording/` 404. Format specification retrieved; do not infer CLI upload behavior from the missing page.
- **Learning studies:** Microsoft CommandMaps publication page timed out; guessed Toronto hotkey PDF 404; no study findings claimed. One GNU Emacs page timed out; which-key was retrieved separately. Both guessed Magit manual URLs returned 404; the Transient README and source manual were then retrieved from `magit/transient` on GitHub.
- **Issue search:** GitHub issue search rate-limited some OpenCode/Crush queries. Retrieved Zed/Claude reports are illustrative anecdotes, not balanced sentiment analysis, prevalence estimates, or independently reproduced bugs.
- **Exact read/dwell semantics:** unknown for Conductor, Herdr's view predicate, Claude general completion unread handling, Codex app/CLI completion-read policy, Amp, Crush, Cursor, and Zed. OpenCode focused-route acknowledgement is inspected; Rex protocol deliberately delegates policy.
- **Performance and usability:** no interactive product installs, screenshot captures, comparative user tasks or recording-overhead benchmarks were run. Exact strings come from docs/code/tests, not fabricated screenshots. Ghostty's positive user feedback is its author's anecdote. Broad claims about what users “love” were not substituted for evidence. In particular, no representative praise/complaint comparison was established for pi, Amp, Crush, Rex, Cursor, or Codex app; implementation mechanisms are better evidenced than sentiment.

### Checks and handoff

This is documentation-only research. The only file created/edited for this task is `docs/overhaul/ux.md`; no code changed and no commit made. Other agents can write in this shared worktree; their files are not part of this report. Code test suites are not relevant to the report. Validation covers seven-topic section coverage, citation paths/line bounds, table shape, trailing whitespace and the twenty ranked entries. No code test suite was run for this documentation-only change. These checks cannot establish live-product behavior or source truth beyond the observations above.

## Twenty transferable ideas, ranked by value over complexity

This is a one-page prioritization aid for the coordinator, **not** a design decision. Complexity is relative implementation/product surface, not a schedule estimate. Evidence links point to the detailed comparisons above.

| Rank | Idea | Value / complexity | Evidence / caveat |
|---:|---|---|---|
| 1 | Separate execution outcome, unread result, selection and approval state. | Very high / low–medium | OpenCode schema, Rex state lifetimes (§1, §6). Prevents “visited means no longer completed.” |
| 2 | Route off-focus approval attention without stealing input focus. | Very high / medium | OpenCode family attention, Codex pending approvals, Claude Needs input (§1). |
| 3 | One action registry for dispatch, palette, current-binding help and mouse menu. | Very high / medium | Codex context/uniqueness validation; on-demand help tools (§2). Registry unification is synthesis. |
| 4 | Keep hotkey traversal stable; prioritize attention in a separate picker/order. | High / low | Codex first-seen cycle versus waiting-first picker (§1). |
| 5 | Put a fuzzy working-set picker and compact attention count within a few keys. | High / low–medium | pi, Claude peek/table, Telescope/fzf (§1, §3). No mandatory rail required. |
| 6 | Preserve completion outcome and duration/end-time after spinner disappears. | High / low | Codex completion snapshots; OpenCode outcome (§4). |
| 7 | Show retry countdown, attempt bound and current cancel action. | High / low | pi/OpenCode exact strings (§4). |
| 8 | Use unknown/estimated/subscription labels rather than false accounting precision. | High / low | pi `?`/`(sub)`, Claude estimated cost (§4). |
| 9 | Use `?`/palette and prefix continuation help instead of perpetual tips. | High / low–medium | which-key/Kakoune/lazygit/k9s; Claude expiring hint (§1–2). |
| 10 | Preserve each session's draft, focus and reading position when switching. | High / medium | Claude preserves prompt mode/cursor; OpenCode anchors (§2, §5). Full per-session contract is synthesis. |
| 11 | Collapse repetitive tool work losslessly; keep failures and approvals prominent. | High / medium | OpenCode grouped counts, pi expansion (§5). |
| 12 | Anchor expansion and stop following when user reads history. | High / medium | OpenCode follow-state machine (§5). |
| 13 | Design terminal/tmux fallbacks before shipping modified-key-only shortcuts. | High / low–medium | pi CSI-u guidance, Codex empty-composer fallbacks, Claude doubled prefix (§1–2). |
| 14 | Title-first identity with full-ID copy and ambiguity-safe short references. | High / low–medium | Git/jj, Codex labels, pi IDs (§6). |
| 15 | Distinguish preview/open/acknowledge so quick cycling need not count as review. | High / medium | OpenCode immediate ack and Rex delegated policy (§1). Candidate improvement, not tested winner. |
| 16 | Add a bounded local semantic action journal with a user-visible inspector. | High / medium | Zed telemetry log, Codex traces, DeepSeek selected events (§7). |
| 17 | Share command execution across palette, direct key and slash-with-arguments. | High / medium | Palettes, k9s/slash patterns (§3). Shared-schema design is synthesis. |
| 18 | Show parent/fork breadcrumbs and a direct return action, not opaque child IDs. | Medium–high / low–medium | OpenCode parent/fork distinction, pi branch tree (§6). |
| 19 | Keep terminal status semantic and notifications capability-aware, sanitized and optional. | Medium–high / medium | OSC 7501 versus OSC 9/99/777, Codex tmux wrapping (§1). Don't implement every protocol at once. |
| 20 | Offer explicit opt-in visual recording correlated with semantic markers for hard UX bugs. | Medium / medium–high | asciicast v3 and runtime traces (§7). Content/retention/overhead costs make always-on raw capture a poor default. |
