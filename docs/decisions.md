The owner’s words and the delegated decisions that still guide lh.
Quoted questions and ideas preserve intent, not claims of built behaviour.

A `[D-NN]` is the round of the overhaul in which he said it: rounds are in
order, so a higher number is the later word.

## The owner's words

### His first message

Kept word for word (typos included). It is the source of the backlog's
groups A to H and of the standing principles. Re-sent by the owner on 2026-11-13 with: "Please make sure you consider the thoughts, ideas and vision from it for you planning and further steps. Let's make sure the next iteration of harness can do a sevral fold better job."

```
this is my harness which I use as daily driver. It got a lot of bugs and logically unsound product behaviours. 

Here are the ones that quickly come to my head:
- often spinners and time are broken after state machine change of some agent.
- there is equal or more sign before prcie whch I don't know why is it there
- after automatic compaction the messages before it disappear in history, which must not happen. everything must be presrved and easy to analyze from source.
- it must be possible to rewind to any point, including before compaction.
- scrolling with mouse being over the input scrolss history isntead of input.
- the tool list must be collapsable by clicking the branch symbols on the left.
- tool list must not have dolar signs and must have one line spacing between items.
- unfolding the tool list while at the very borrom of the history must also scroll to bottm so the oppened items are instantly visible instead of requiring user to scroll after openning.
- agents are always attached to the bottom of the screen above input, but I believe it should be the part of the history at it's bottom, and somewhere around the input (perhaps in the border or status bar) there must be said how many agens are running now).
- agents just show "working", but instead they must show exactly what are they doing (e.g. `requested`, `generating` etc).
- the `sessions` menu is very noisy and of very bad UX. There is so many uselsee text, little priorities on what matters, and the sorting is off (why not currently running sub-agents are at the top?). Additionally it should share the tree folding/unfolding visual and logic with tool call list, as I believe many stuf could be reused.
- the menus like `session` in general seems sub-optimal. what's the point of not having them to take full screen? wouldn't that be more efficient, simple and productive, as there is no point in interacting with chat and session in parallel back and forth -- menus usually require one commited action and they disappear.
- wouldn't having a 6 char ID per session still enough to avoid collisions, but also be much easier to remember than 8? Perhaps we could do something similar to what git does with commits where id is long, but only portion is showed, but then we need a clean disambiguation for when those portions are the same.
- I think the spinner with status have a lot of space for improvement and more useful representation of what LLM is doing, whether it is waiting or actually doing something etc.
- The compaction is probably should be colapsable.
- from logical point of veiw the way compaction works now is probably sub-optimal and has a higher likelyhood of leading to drift and breaking sessions. Many times I had something break right after compaction, and for me pi agent was working a lot better for long-term tasks. I'd actually love the extensive research on this topic, including the tweaks like keeping last few message after compaction to preserve the sens of direction, and how do other harness implement it, and what about custom propietary compactions like Codex seems to do via API.
- generally there are so many wierd errors appearing quite often, like for isntance IoError: Too many open files (os error 24), ProviderEror, major providers like OpenAI and Anthropic sessions breaking because harness dropped something it should not drop, etc. It doesn't feel durable and robust. I want it to be essentially bulletproof allowing to run long-term tasks without being afraid that it will stop at some point. That being said errors must not be hidden, or logged to later be analyzed, and there are definetely some class of error which must fail fast isntead of tying to recover.
- in history there are often log messages like `resumed after compaction` which simply help with nothing and are noise. I'm not even sure if such logs should be the UI of history at all.
- the badge with the scenario id in the border of the input should ideally show current session and it's parent, and then sort of alternative to three dots or more for the parents of the parent, and clicking the parent would allow to go back.
- there is a huge missed opportunity of making everything keyboard driven, especially the most often used parts. The expirience like in neovim is a north start of productivity, where each needed action is just a few kestrokes away from the user.
- Ctrl + P doesn't work well, beacuse it relies on the same menu as slash commands do, and when there is something written in the input, it's impossible to write any arguments to commands, which many require.
- I've noticed there are sometimes tips like "press enter again to send the queue" (I'm paraphrasing), which are not useful in daily, expert workflow, and is inefficient becasue it keeps teaching for the life time something that user learns right after a few times of using. I believe it even deserves a section in AGETNS.md as a category of UI/UX tha must be forbidden, please make sure you specify it correctly and understand what I mean.
- The timers are feeling off, because sometimes they cound only the tool time, sometimes they coud the whole ellapsed time, sometimes some of them get reset in one cases while other don't, and when provider provides no thinking blocks, for some reason there is no time for thinking which is valuable. It would also be valuable to see the datetime of when the turn has ended to retrospectively analyze long-running sessions.
- There are also a lot of unresolved questions with multitasking which makes it feel awkward. How can we make it to easily switch between the sessions where user currently works? How can we make it informative so they never get lost of what's happening? What should happen if the other session that is not currently focuse have and approaval request? What if user spins through active/done sessions using hotkeys, and becasue they did it too quickly, the one of done sessions is no longer marked as done and they can spin back to it without typing `/session`? What if user is already using multiplexing like tmux? How decen of a workflow can we make with a single terminal window, while not overengineering things and keepign them simple? Would it be possible to make it so our harness not only replaces the mass market harnesses for users like claude code, but will also be able make them feel like they no longer need meta harness wrapers and orchestrators like https://www.conductor.build , https://herdr.dev/? Or perhaps we can even get inspired from great quality terminal software like https://www.superlogical.com/rex/docs/installation and https://ghostty.org/docs/about? In terminal there is usually enough space for vertical sidebar which (as just a possible idea, not a requirement) can act as sessions list with visual clues of what's happening like needing attention or is in process, and perhaps even tabs could be added (jsut brainstorming, make sure nothing is overengineered and everything is coherent without a mess of dozens sub-optimal ways to do the same thing). How can we make sure we do not re-invent the wheel, while also having features out of the box?
- The web UI is awful and is far from coherent with the TUI. Web UI must become a Tier 1 client on par with terminal if not more powerful considring how much more flexible web is. At the same time it must stay simple and scalable. Perhaps even support the desktop and mobile versions with something like Tauri.

And there are so many many more. There is a deep lack of coherence, first principles thinking, robustness, and incremental grow where things that are already defined are thought so well through, that they have little need to change later.

Please find many more other similar points as you go and add them to the list you'll keep addressing. You are free to change anything and in any domain/scope, including doing product and architectural decisions, as long as you keep making product better, simpler, more powerful, robust easy to maintain and closer to its values. The biggest north star is "do more with less".

The harness is designed for power users (similar to neovim), but it should not sacrifice the ease of use and awesome UX for inexpirienced users too. The minimalism is something to what harness must adhere as you may notice from the directions I try to push things to and my points, but this is a special type of minimalism where function defines shape, where instead of sacrificing data or features in sake of minimalism, we find clean and aesthetically pleasing way to integrate them together in a coherent, flow-like experience.

It's worth mentioning the DX of this project could also be a lot better. There are a lot of place in the code that are structurally unsound, repeat themself, legacy etc etc. A huge ton of it deserves a complete rework. Feel free to change aboslutely anything. This project is not released anywhere and is a perfect case of greenfiled, so no need to implement and backward compatibility ot drag the burdne of the old code.

By the way, your children agent are somewhat inferior to you, especially for open-ended and creative tasks. They are extremely thorough and follow precise instructions really well though. They tend to write hard to read code by not using any spacing and inlining pieces that ideally should span several lines into a single line, but otherwise, not taking into accound visual perspecitve, the code they produce is more often robust and correct than note, and if it doesb't work, they almost always can figure out why. So please exercise your judgment and make sure you are in total controll of the vision, direction, architecture, open questions etc.

Do you have any questions before you start? Is everything clear? Could you save the lsit somewhere and append it with new items update its progress as you go, so it persists after compactions?
```

### What values and scope guide changes?
- "I feel like it becomes unjustifiably complicated too quickly though. I want to do more with less and find the most optimal possible set of generic functionality that will be ever needed for agent and would unlock powerful workflows." [D-15]
- "extreme flexibility, modularity and portability" [D-20]
- "minimal essntial set of concepts that unlocks everything needed while amplifying the efficiency with which LLMs do their job" [D-20]
- "does too much" [D-20] — on pi’s scope.
- "Reason from the very first principles" [D-20]
- "Keep trying to catch as many issues and improvement opportunites as you can, as well as fundamental reconsidirations and refinements." [D-54]
- "Always try to find ways to "do more with less"" [D-54]
- "I love the UI/UX direction and the novel things
you've introduced. I'd like you to amplify this direction and first principle thinking. There
are still many minor QoL feature to improve, and perrhaps big ones too ... exercise as much of
product and engineer creativity as possible to make the harness better, more aligned with
value, provide more value, grow to a big project and the most important: "Do more with less".
If you have some ides that you perhaps feel are too ambitious or outstanding, please do not
throw them away, but rahter let's discuss ... You are literally have no limits, as long as
aligned with goals and values." [D-50]

### How should configuration and sharing work?
- "no custom logic, but still custom instructions ... Sounds good" [D-21] — no extension logic in context or compaction; instructions remain files.
- "if we need yaml anyway, why also introduce toml on top" [D-26] — rejecting a second configuration language.
- "I don't like the idea of inheritence. I like the idea of including though, If it happens that we are constantly fighting yaml just to make config readable, scalable, portable and ergonomic, perhaps we should consider replacing it or changing the way config works?" [D-27]
- "I feel like it's a case specific instead onf a genreal solution. It feels a bit cleaner than before, but also I'm not sure how it would allow to make profiles moer portable. What if I want to share an orchestration system with several agents each having their particular set of tools, MCPs and skills for each among my coworkers?" [D-28] — on portable crews, rather than provider/model/profile-specific reuse.
- "sounds good" [D-29] — whole-entry replacement, never field-level replacement.
- "yes. Let's keep it simple" [D-29] — no root defaults and file-local aliases; the coordinator later revises the merge-key ban [D-42].
- "agree" [D-29] — a pinned YAML parser dependency.
- "1. yes" [D-39] — keep lh-yaml over that dependency.
- "Your call, I trust your judgment." [D-53] — old configuration fields need not be carried.
- "It looks rather complicated, is it justified? Could it be simpler, more coherent, easy to understand, yet flexible and powerful? I'm okay with current if jsutified. Also what's the `model` field?" [D-59] — questioning the mount model.
- "I guess it's a concern of the personal config? ... I'd like the default config to be as lean and un-oppinionated as possible in terms of rules and prompts passed to LLM by default." [D-59] — rejecting built-in behavioural prompt rules.
- "configuring harness with real programming language like neovim does with lua or like river wm that exposes args for configuration allowing to use any programming language? Would it also allow to cheaply create the neovim level of customizability (or at lease partialy)?" [D-59] — a question about programmable configuration, not an adopted language.
- "your call. I'm not sure if snippets is the best name, though. Reason what;s the best soltuion." [D-60] — on naming person-only prompt mounts.
- "feels rather limitg" [D-51] — on explicit theme roles and the default palette.
- "so many thing being colored in accent color actually looks off and even a bit repulsive after sometime ... It feels somehow purposeless" [D-51] — on explicit theme roles and the default palette.
- "needlessly complex, and it's something that many users can (and in unix rice comunity often do) via user's own dotfiles that will pass the theme to the harness" [D-51] — on explicit theme roles and the default palette.
- "There should be some special brand color palette that is used in the default config, but if user create their own config and have no color specified, perhaps we could use default colors. Perhaps we could even allow customization using not only the truecolor but also the terminal predefined ones." [D-51] — on explicit theme roles and the default palette.
- "It seems needlessly complicated ... the 'change the config for you' also feels off. I tend to believe that config should be deterministic, reproducible, and hard to drift so user is in a full control, and it would be personally helpful for me to integrate the config into my nix dots" [D-51] — rejecting an approval prompt that edits configuration.

### What belongs in shells, tools and libraries?
- "personal compute environment" [D-12] — an idea for a programmatic agent environment.
- "doing this whole loop feels wasteful even if we consider ssh present" [D-17] — rejecting talk-back orchestration inside a target environment.
- "should not require complex machinery at all" [D-18] — on review loops.
- "pretty much as it is right now" [D-21] — shipped flows in sh, drivers as commands.
- "do we benefit from introducing tokio into the core? Are the alternative packages or configurations? I hate the idea of chasing the spec of such messy standards like OAuth and MCP" [D-26]
- "That's a huge and I don't like it. I don't feel like it worth it. Is there an optimal compromise? If not perhaps it's better to keep our own solutions, but with clear separation so they could easily be replaced with dependencies if needed." [D-27] — rejecting the cost of rmcp.
- "be considered simply done ... refined to the best possible shape and that's why it's not updated" [D-28] — asking whether a stable YAML parser can be finished rather than abandoned.
- "I'm okay with just rust for now too" [D-33] — any-language embedding only if cheap.
- "Reason deeply what's the most optimal separation of concern and where it's the best to draw the line. Where does libghosttry draw the line? How much of the functionality can be reused and would be beneficial for ohters? Even if we be conservaitve and split into more pieces, would it still be usable via simply embeding multiple pieces if needed?" [D-33]
- "I think yes" [D-33] — library-first as a bet.
- "the lh's shell tool is environment agnostic and can work with so many various exiotic tools (e.g. postgress shell), not only UNIX. I don't want to hardoce the concept of directories, but rather keep the harness general in a way that also seamlessly allows to manipulate pwd." [D-54]
- "no `cd`. If user want to change dir, they should manually update the shell of the session as it was done in previous version of the harness (there the pwd was executed on start and passed intho the shell env args). proceed. Do not stop unti all non-ambigious tasks are complete" [D-56] — (replaces D-55’s proposed cd command).
- "what if will make `shell` tool rather a namelss tool or tool placeholder, so users can define the name of the tool (which for majority of users will be something like `bash` or perhaps still `shell` as 95% will only ever use harness with unix system), and they can also define multiple of those tools allowing much greate cusomizability?" [D-59] — named, multiple shell tools.
- "taking a mooment to map and organize all the APIs, flags, env variables etc harness exposes and make sure they are coherent, with no claching, and find opportuninties for clearly useful but missing interfaces?" [D-59] — an API-coherence review.
- "Let's not do these needless optimizations for something that user needs to do only ones and then never bothers. Now however we'd also rethink how user will change shells in the app during conversation, which indeed means we it will bother user, so let's think. Correctly notifying model about the change in a lean way is another important concern." [D-60] — rejecting shell: LINE shorthand.
- "yes" [D-60] — named shells.

- "yes, as well as it may have no mcp and agent tools. then LLM will act as a chat only without tools." [D-63] — a profile may have no shell (`shells: {}`).
- "nothing. Your point that it could be done with scripting around lh is valid. Just make sure lh has and advance interface for powerful scriptin (do not implement now as you wrapping up, simply document your vision of how it should be, if there is anything you want to document)." [D-63] — on what `/goal` should be beyond a pinned prompt; the vision is `research/scripting.md`.

### What authority and context do agents have?
- "should be possible" [D-21] — a deliberately named wider child must be possible.
- "there should still be a quick way to read the last message only" [D-22] — alongside a parent’s access to its children’s full logs.
- "cerate a bunch of [files] and never clean up" [D-22] — why scratch space is worth trying.
- "at least giving user a choice if they don't want agent to leave markdowns all over the place" [D-22] — why scratch space is worth trying.
- "sounds rather complex, almost like we need to re-introduce the idea of editor or programming environment" [D-22] — on shell-free listing, loading and editing of stored data.
- "should be a concern of overridable default prompt rather than code" [D-23] — where an agent keeps notes.
- "let's have 32" [D-59] — the concurrent-agent limit.
- "Child has no guarantees to have the same shells as parent. These are heuristics that bload code and introduce debt. Just let the child be as is and make the `/shell` affect only the currently running coversation/agent" [D-62] — (replaces D-61’s child-shell inheritance proposal).
- "I like the idea behind "Telling the model, lean", I think we'll definetely need some similar mechanism at least to allow enable and disable MCPs mid conversation, which we should also implement. When changed at the beggining of conversation, there is no need to notify that something was remove, simply not list those MCPs when model checks. Also just to be clear, these sorts of changes are conversation-scoped and do not change profile or any persistant configuration. Also perhaps to complete the lsit we can also do the same for sub-agents." [D-61] — conversation-local shell, MCP and agent selections.

- "No it should ge the ones of the its own profile and the shells msut be the concern of each profile." [D-61] — a child’s shells belong to its own profile, not its parent’s.

### How should MCP work?
- "No, remote MCP must work out of the box without any additional ackages." [D-28]
- "agree" [D-34] — 0600 state-directory token files, credential commands for vaults, no native Keychain backend.

### What should context, compaction and stored data preserve?
- "remembers everything and allows to go in the pas and future along different branches" [D-23] — asking about rewind with all branches retained.
- "sounds resonable, but let's research" [D-24] — on loading MCP arguments by field.
- "the stderr is printed by default into the repsone in context rn though. Should we change the behaviour there too for consistency?" [D-24]
- "yes. Ideally they deserve a proper rewrite from the first principles to maximize the singal to maximum and reduce the noise to minimum." [D-53] — rewriting tool descriptions for signal.
- "is there a way for model to list the items in ths storage? if so, maybe we could next to each item also show amount of byes and/or words/lines? Something in similar style to `lh -la`, but only what matters for efficiency of LLM. Maybe we could also matk binaries there and find anything else useful to show next to iems?" [D-59]
- "Do you think it should be tail tokens or rather tail turns? Or maybe tail tokens that round down to the turn? should we also remove the tool calls, or result of them, or somehow just shrink their output drastically?" [D-59]
- "measure. I believe if implemented correctly it may save a lot of money. I'd however keep it as explicit and in user control as possible. I'd also like to indpendatnly have a way to check if the current session is still cached by provider, if there is a cheap way, as that would often allow to understand if it is worth to continue from current 200k tokens checkpoint, or create new session, or perhaps use the cheapest model to compact 200k and continue with previous model." [D-59]
- "build it, but make it and explicitly configurable option of the profiles by the user. It also has a potential to play well with the previous pouint ... The confirmatin in that case by the way must also be configurable so user can configure harness in a durable way that can do multi-day tasks without ever requiring attantion of the user." [D-59] — forking with configurable confirmation.
- "I'm not sure. I still want the ability to reuse and compose promprs manually, as I often spend time writing the same pieces of text again and again, however I'm no longer sure the previous solution is the most optimal one. Please do the R&D and first principles reasoning to find out the most "do more with less" solution here." [D-53]
- "there must be a way to manually invoke snipet or skill, because there is a huge ecosystem of skills/commands that expect that LLM can't call or see them unless user manually enables/sends it. As an additional opportunity it would be sweet if it was implemented in a generic way that allows the reuse and composition of prompt pieces." [D-54] — (replaces D-53’s rejection of manual prompt invocation).

- "forks should not copy the name at all." [D-63]
- "yes." [D-63] — to: by "parent and child profiles" on the cache [D-51], did he mean an `agent` call that starts its child as a copy of the parent? Not built; a model-facing parameter, so it needs a trial first.

### What durability does he expect?
- "sounds good. PLease make sure the durability, fine-grain modularity and deep reproducability/logging are all well thought through" [D-29]
- "do you think there is a place for `/continue` that will seamlessly continue the turn for agent if it didn't end properly, jsut as there were no failure or interuption?" [D-54] — continuing an interrupted turn without adding a message.
- "Would it also work with sleep on lid close, so when I close my laptop when LLM is working, go from home to office and then open laptop again, harness seamlessly continues the work." [D-59]

### What should clients, web and app feel like?
- "agree, let's keep it simple for now. do more with less." [D-27] — no interactive terminal or editor inside the web tab.
- "if you mean within the client, then it's surely should be possible to change the model or profile in the client to one of the predefined ones." [D-54] — (replaces D-43’s fixed-profile decision).
- "please make sure the TUI cleverly adapts to the tiny grids and that the UI+UX is well defined and easy to parse by eye." [D-54]
- "yes" [D-59] — the page is also the app.
- "Could it be possible to optionally serve it with the web app, so somwhere in the settings of the web app user can toggle the TUI expirience to get the same expirience in the browser as in the terminal ... Please make sure it doesn't become a burden and introduces debt. Make sure it is lean, coherent and lightweight so users do not need to instal megabytes of wasm binaries first to get it work." [D-59]
- "the previos version of harness had a nice branding with logo. Use the same logo but explore just as good or better ways to non-intrusively, styleshly integrated the branding. If there are no better ones, I was rather satisfied with the previous one so we can preserve it if don't think you can do better." [D-59]
- "It look promising. Let's make sure it's not a gimmick though ... only status line clicked with me" [D-51] — status line only, rather than a universal format language.
- "quite an intersting concept. I'd definetely like to experiment with it. I intutively afraid of bloat, decreased coherence and needlessly complicated UX ... the implementation of the idea would mean the most" [D-51] — on an inbox experiment.
- "Let's play with it ... more as a global switchable toggle" [D-51] — on global history zoom.
- "I rather love the idea, but I feel bad about dropping the native web because of how much more possibilities ... If that's cheap, it would be nice to have a 'terminal over web' option" [D-51] — native web stays; terminal-in-web is only an optional extra.
- "we must be mindful of cache. If the parent and child profiles have two different underlying LLM models, the child one will be hugely overpayed ... not sure if simply forbiding ... is a good enough solution" [D-51] — on fork and rewind cache costs.
- "Facinating. Definetely explore this one. It would probably allow to cerate custom GUIs using something like quickshell, right?" [D-51] — on observers and custom GUIs.
- "Explore and brainstorm deeply. Figure out the best solution and justify it." [D-53] — on exploring an inbox.

### How should remote access and identity work?
- "it seems complciated, and high risk of debt. Maybe there are better existing transport protocols" [D-52] — on the proposed public lh connect transport.
- "No, I need to be able to access via web or client app, as on many devices I simply can't dirrectly connect via ssh or it's too troublesome." [D-53] — (replaces D-52’s ssh-only remote answer).
- "I guess that's the defaul behavioud and running daemon without a client using flags would make it run indefinetely until stoped, to preserve the case of remote host. There should also be flags that allow to choose the host for the client on start and would not run a host locally." [D-59]
- "agree. I think we should keep it simple and also allow user to bring their own solutions if needed allowing them to choose the level of complexity and functionality based on their needs. Our harness though must be extremely frandly to mix with and such sort of softare and to build services, authorization, statistic boards, etc from it." [D-59]
- "I'm not sure if there is a point. Isn't it's something that could be done by the user on top of harness?" [D-59] — questioning built-in identity rather than user-supplied services.

### Where do sandboxing and approvals belong?
- "isn't it's a responsibility of the user to run agent in the sandbox? ... But we still need to keep thinking about it and make sure it's possible to make it impossible for model to do what it shouldn't, and do not rely on it's probabilistic behaviour." [D-59]
- "agree" [D-59] — stall detection and budgets in flows.

### How should work with him be organised?
- "Please merge everything to main ones you are done making the rewritten version the ptimary one, and make sure that you preserve the research, but filter it out so only signal stays and noise dies." [D-63]
- "You are free to take time and polish the result to the perfection. Please make sure the harness is deeply aligned with values of the project (especially "do more with less") and provides peak expirience, efficency and value. I trust you on product judgments from now on. Consult me only if there is anything big, crucial and blocking, otherwise accumulate questions and ask me them only when you have a bunch of them and they block further efficeint development." [D-40]
- "80% from scratch solidifying the architecture and hard pieces so then agents have much less opportunity to mess up" [D-26] — on the coordinator owning architecture before delegating extensions.
- "let's focus on what really matters and is hard to change later" [D-29]
- "yes" [D-34] — approvals and the terminal before the config loader.
- "it's taking too long ... children write a pretty awful code ... Could you from now on finish everything impoertnat yourself so the terminal daily driver gets to 100%?" [D-48]
- "yes. Such type of functionality seems to be pretty trival and easy to change at any point. Although it's good to reason through such things, I'd like you to put more focus on fundamental, more important, distingushing and effective parts of the project." [D-53] — restore from a remote client is not fundamental work.

## Decided by the coordinator, standing

### Why keep configuration files closed?

- Includes are closed units with declared inputs; replacement takes a whole
  entry. This makes a shared crew portable without hidden fallback fields.
  Includes stand only at root keys, so tool data is not mistaken for loader
  syntax. [D-29, D-41; crates/config/src/tree.rs]
- YAML merge keys replace the earlier ban: the parser repeats fields inside
  one file before lh reads them. This removes repeated profile fields without
  cross-file inheritance or root defaults. (replaces D-29’s merge-key ban)
  [D-42; crates/yaml/src/lib.rs]
- Foreign trees are confined, but digest approval of their contents is not
  built. An include is trusted as the person’s own line until sharing has real
  use; confinement is not consent to changed code. [D-41]
- Configuration errors do not quote source lines: those can hold secrets and
  errors can reach a model. [D-42; crates/config/src/check.rs]

### Why keep platform work outside agent semantics?

- Agent semantics belong in portable libraries; the embedder joins them to
  platform I/O. Provider codecs stay separate from the session machine, so
  embedding the machine does not require codecs. Host modules become crates
  only when a second consumer exists. [D-33, D-38]

### Why distinguish stored values from what the model reads?

- Each call is frozen and decided when reached, not before the whole reply.
  Later calls can load earlier results, and a crash leaves at most one call
  whose effect may have run. [D-29; crates/session/src/machine/call.rs]
- The fold checks call/decision/result order and frozen loads on reading as
  well as writing. Reproducibility must not depend on a well-behaved writer.
  [D-29; crates/session/src/fold.rs]
- Stdout and stderr get separate, equal display budgets: build tools often
  write everything to stderr. Cross-stream order is sacrificed; a command
  that needs it merges its own streams. [D-31; crates/host/src/executor.rs]
- MCP text is the model’s view even when the stored value is structured JSON:
  servers write text for models and structured values for programs. Raw JSON
  bytes preserve identifiers that re-serialization could change. [D-31]
- File expansion belongs at the host, not in clients or protocol text parsing.
  Only listed names are mentions, so ordinary @words remain prose; the log
  keeps the sender’s portion so edit-and-resend does not append files twice.
  [D-57; crates/view/src/app/along.rs, crates/daemon/src/actor.rs]

### Why keep authority in layers?

- A session’s own layer answers alone: its profile is the whole statement of
  what it may do, and no ancestor’s profile can narrow or widen it. This
  avoids regex algebra and keeps every session readable on its own terms; a
  parent decides only whether it may be started at all, and the tree’s
  `auto`, `running` and `attended` cross every edge. [D-30;
  crates/core/src/grant.rs]
- Stop reaches the whole tree on its first use. Turn-specific ownership and
  a second escalation stage add distinctions nobody requested; the accepted
  cost is also stopping a person’s work in a child. [D-30]

### Why preserve uncertainty after a failure?

- A torn final log line is cut only after validating the header. Effects begin
  after their record is flushed, so that fragment was never acted on; an
  unreadable version must never be repaired by this build. [D-37;
  crates/daemon/src/log.rs]
- An unreduced automatic-summary failure may continue with fitting context;
  manual or reduced-summary failures end the turn. Work that can go on should
  not halt, but a context that cannot fit must not be hidden. [D-37, qualified
  by current crates/session/src/machine/compact.rs]
- Refusals go to the sender, not watchers, and stay out of the session log:
  they are not work the session went through. The person’s journal records
  what clients hear instead. [D-58; crates/daemon/src/actor.rs]

### Why is the inbox a walk rather than another screen?

- The terminal keeps the session view as its main screen. Visiting the session
  is the approval preview: it preserves context without a second preview or
  row-level approval rule, and avoids an extra key for one-session users.
  [D-53; crates/view/src/app/sessions.rs]
- A question discards pending input when it takes focus: keys meant for the
  previous view must not grant consent. One controller gives terminal and
  page the same meaning for a key. [D-35; crates/view/src/app.rs]

### Why one host and no public connect protocol yet?

- Every entry point, headless included, uses one daemon. One log owner and
  roster keep tree limits and the session’s truth shared. [D-36]
- Keep the client protocol private until an outside client establishes its
  needs. A pipe bridge would freeze the vocabulary; JSON-RPC, WebSocket,
  gRPC, varlink and 9P replace framing, not that vocabulary. This does not
  replace the owner’s web/app remote requirement. [D-52, D-53]

### Why do child answers remain tool results?

- A running child keeps its parent’s turn open. Completion tells the parent
  which wait to call, rather than forging an implicit tool call or giving
  the child’s words user authority. No idle parent is woken into a turn
  nobody requested. [D-37; crates/daemon/src/registry/agents.rs]

### Why refresh a resting session’s profile?

- Reopening takes the profile’s current frame instead of refusing changed
  prompts. Otherwise a prompt-file edit makes existing sessions dead ends;
  the accepted cost is a cache write. [D-47; crates/daemon/src/sessions.rs]
