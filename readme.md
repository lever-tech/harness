<img src="assets/tui.svg" alt="Lever Harness in a terminal" width="100%">

# Lever Harness

**Agents that live on your machine, reachable from every screen.**

`lh` is a coding agent whose sessions belong to a small daemon on your machine
and not to the window you started them in. Give one a task in the terminal and
close it. Approve its next command from your phone. Open the terminal again,
and the session is where it would have been had you stayed.

## Install

On Linux and macOS, x86-64 and ARM64. It is one binary, and needs nothing else.

```sh
curl -fsSL https://raw.githubusercontent.com/lever-tech/harness/main/install.sh | sh
```

It goes to `~/.local/bin`; run the same line again to update. With Nix:

```sh
nix profile add github:lever-tech/harness
```

## Start

```sh
cd your/project
lh
```

The first time, `lh` asks what to run on: an Anthropic or OpenRouter key from
your environment, or a ChatGPT login. It writes `~/.config/lh/config.yaml`, which
is yours from then on. Any other provider that speaks one of their protocols,
a local one too, is a few lines there.

Out of the box every command asks before it runs. A
[policy](docs/concepts.md#policy) says what need not ask.

| Key | |
| --- | --- |
| `ctrl+p` | everything you can do, by name |
| `alt+g h` | every key |
| `ctrl+s` | your sessions, those that need you first |
| `ctrl+t` | see more or less of what the agent did |
| `esc esc` | go back to an earlier point of the conversation |
| `ctrl+q` | leave; the session goes on |

## What it does

- **Sessions outlive their windows.** Terminals, browsers and phones share the
  same live session. Steer it mid-reply, queue what comes next, or answer its
  question from whichever is at hand.
- **Large outputs stay out of the context.** The model stores what one call
  printed and feeds it to the next, so a long log is filtered without being
  read, or paid for.
- **Nothing is overwritten.** A session is an append-only log. Go back to any
  point, take another way, and go forward again to the one you left.
- **It works where your code is.** A shell can be this machine, a container or
  a host over `ssh`, side by side in one session.
- **Three kinds of tool:** shells, [MCP](https://modelcontextprotocol.io)
  servers, and other agents.

## From another screen

`lh serve` prints an address that opens your sessions in a browser on this
machine. To reach them from a phone, put a proxy or a tunnel with `https` in
front, and tell `lh` its address:

```sh
lh serve --public-url https://box.example.com
```

It draws a code; the phone that scans it is paired. `lh` itself listens on
this machine only.

From another computer with `lh`, `ssh` is enough:

```sh
lh --host 'ssh box lh pipe'
```

There is also a [desktop window](docs/desktop.md).

## From a script

```sh
lh run --session new --prompt "Run the tests and say what fails" --json
```

The [events it prints](docs/run-json.md) are stable, and there are
[patterns in Python](examples/orchestration/README.md) for running many
sessions at once.

## Documentation

- [Concepts](docs/concepts.md): sessions, profiles, tools, policy.
- Configuration: `lh config help`, or
  [the same manual here](crates/config/src/config.md).
- Commands: `lh help`.
- [Driving sessions from a program](docs/external-sessions.md)
- [Architecture](docs/architecture.md), for working on `lh` itself.

`lh` is before 1.0. From 0.1.0 on, each release opens the sessions of every
release before it.

## License

MIT OR Apache-2.0. See [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE](LICENSE-APACHE).
