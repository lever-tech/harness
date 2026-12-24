# Architecture

One binary, three layers. A daemon owns the sessions, clients show them, and
the two share one contract. `AGENTS.md` has the rules for changing it.

```text
clients    lh-tui  lh-web + gui   what is drawn
             \       /
              lh-view             what a person sees and does, as values
                 |
contract     lh-client            protocol, records, the mirror of a session
                 |
engine       lh-session           a session as a state machine
             lh-daemon            the owner: actors, logs, workers
             lh-host              files, processes, network, credentials
```

## Crates

| Crate | Holds | I/O |
| --- | --- | --- |
| `core` | values and rules: conversation, policy, grants, usage | no |
| `wire` | request and stream codecs of each provider protocol | no |
| `yaml`, `config` | the configuration, parsed and resolved, and its manual | no |
| `client` | the protocol, the log's records, and a session folded from them | no |
| `session` | the machine that turns inputs into effects | no |
| `host` | the operating system: files, clock, processes, MCP, HTTPS, keys | yes |
| `daemon` | live sessions: an actor and a log for each | yes |
| `front` | styled lines, Markdown, display widths | no |
| `looks` | what the configuration says of a client: theme, keys, status bar | no |
| `view` | the outline, commands and menus every client shares | no |
| `tui`, `terminal` | the terminal client as values, and the tty it is painted on | `terminal` |
| `web` | what the graphical client makes of a session | no |
| `serve` | the protocol over HTTP, pairing, and the page | yes |
| `lh` | the command line | yes |
| `testkit` | loopback providers, temporary directories, a test clock | tests |

`gui/` is the graphical client, for a window and for a browser. It is a Cargo
workspace of its own, because it is large and the rest does not need it.

Dependencies point down only. The crates that do no I/O build for
WebAssembly, and `clippy.toml` refuses them files, sockets and clocks.

## How a prompt travels

1. A client sends it to the daemon as a line of the protocol, over a Unix
   socket. `lh pipe` and `lh serve` carry the same lines over `ssh` and HTTP.
2. The session's **actor** hands it to the session's **machine**, which answers
   with effects: write this record, ask the provider, run this command. The
   machine reads no clock and touches no file, so a test drives it with values.
3. The actor performs the effects. A record is written to the log before anyone
   is told of it.
4. Each client gets the record and folds it into its **mirror** of the session.
   `view` turns the mirror into an outline, and the client draws that.

The log is the only truth. After a crash the daemon folds it again and is
where it was. A client that reconnects says how far it had read.

## What is public

- `lh run --json`, by the version it prints: [the events](run-json.md).
- The configuration file and the exit codes of `lh help`.

The daemon's protocol is private: both ends are the same `lh`. The log's format
is private too, but from 0.1.0 a release opens the logs of the releases before
it.
