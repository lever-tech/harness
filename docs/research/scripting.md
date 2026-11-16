Scripting lh: what a script can do today, and the interface it should have.
A vision, not built. The owner: `/goal` and the like are "scripting around
lh"; "make sure lh has an advance interface for powerful scripting" [D-63].

## Why is there no `/goal`, no hooks, no embedded language?

- A goal is a loop: run a turn, look at the outcome, decide, run again. A
  loop is a program, and the person already has a language for it. lh's
  part is to make every step of the loop one command with a verdict.
- The owner placed stall detection, budgets and review loops in flows
  written in `sh`, not in the harness [D-21, D-59]. A hook in the
  configuration would be a second, weaker way to say `while read`.
- An embedded interpreter was refused each time it came up: it brings a
  language version, a sandbox question and state that outlives a call.

## What is the rule for the interface?

A script is a client. One daemon owns the sessions and every way in is a
client of it, so nothing a script does needs a private door.

1. One verb a command. Standard output is data, one JSON object a line
   with `--json`; standard error is for a person; the exit status is the
   verdict (0 done, 3 denied by policy, 4 waits for approval, 5 needs a
   login, 130 stopped).
2. Whatever a person can do in the terminal client, a command can do. The
   client is built from the same messages (`Up` and `Down` in
   `crates/session/src/protocol.rs`), so each gap below is a few lines.
3. Nothing in a script is interactive. A turn that needs approval ends the
   command with status 4 and the script decides: answer it, or change the
   policy. `--auto` is the person's choice, never a script's default.
4. No state outside the daemon: a script names a session by its id, or by
   a unique beginning of it, and carries nothing else between calls.

## What exists?

- `lh run --session ID|new (--prompt TEXT | --prompt-file FILE | --continue)
  --json`: one turn, followed to its end. `--prompt-file -` reads stdin.
- `lh sessions --json --watch`: the list, then every change of it: the
  event source for "which session needs me" and "is it done".
- `lh fork`, `lh archive`, `lh restore`, `lh delete`, `lh next`.
- `lh policy check TOOL TEXT`: which rule would decide a call.
- `lh pipe`: the daemon's socket on stdin and stdout, the whole protocol.
  `--host COMMAND` on every command makes the same script work on the
  sessions of another machine.

## What is missing, in the order of use?

- `lh show SESSION [NAME]`: print the last reply, or a stored output by
  its name, or records as JSON lines. Today a script reads `log.jsonl`
  itself, a private format with a version.
- `lh watch SESSION --json`: every record and event of one session as it
  happens (the protocol's `Subscribe`). This is the observer the owner
  called "Facinating" [D-51]: a notifier, a statistics board or a custom
  GUI is `lh watch | program`.
- `lh answer SESSION allow|deny`, `lh stop SESSION`: the two things only a
  terminal client can say today.
- `lh rewind`, `lh compact`, and `lh warm SESSION` (the backlog's X127).
- `lh paths`: socket, state, configuration, credentials: what a sandbox
  must keep from an agent, and what a launcher needs [X118].
- A printed description of the protocol (`lh protocol`, generated from the
  types and pinned by `crates/session/tests/integration/protocol.rs`), so
  that a program in any language speaks `lh pipe` without reading Rust.
  The protocol is private until an outside client shows what it needs
  [D-52]; both ends must be the same lh, and `Hello` says so.

## What would make the terminal client programmable?

One idea, to be judged when someone needs it: a command of the client
bound to a program, as a shell is a name bound to a line. `/NAME words`
runs the person's line with the session's id and the words; the program
talks back through the commands above. Keys bind to commands already, so
this gives a key any behaviour, in any language, with no interpreter in lh.

## What is open?

- May a command an agent runs talk to the daemon about its own session
  (fork itself, read a stored output)? It needs the session's id in the
  command's environment and a rule about what it may ask. Until that is
  decided, an agent that can reach the socket can do what its person can:
  the sandbox is the person's [D-59], and `lh paths` says what to hide.
- Static configuration by a program exists (JSON is YAML: generate the
  file). Whether more is wanted depends on the bound commands above.
