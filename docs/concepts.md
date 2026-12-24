# Concepts

What the words mean. `lh config help` has every field, and `lh help` every
command.

## Session

A conversation with a model, and the work it does. A session is an append-only
log on your disk: prompts, replies, calls, what they printed and what they cost.

It belongs to the **daemon**, a process `lh` starts when it is needed and that
leaves by itself when nothing uses it. Every window is a client of it, so
closing one stops nothing. Two windows on one session show the same thing.

- **Steer or queue.** A prompt sent while the model works reaches it at its
  next step.
- **Go back.** The timeline (`alt+g t`, or `esc` twice) lists every point of the
  conversation. Standing at an earlier one and writing on makes a branch; the
  one you left stays in the list. Files are not taken back, only the
  conversation.
- **Fork.** A copy that shares nothing with the first afterwards.
- **Refresh.** When the context fills, the session is summed up, its newest
  messages are kept as they were, and it goes on. The log keeps all of it.

## Profile, model, provider

Three records of the configuration, each naming the next:

- A **provider** is an endpoint, the protocol it speaks, and the command that
  prints its key. The configuration never holds the key.
- A **model** is a name at a provider, with its limits and prices.
- A **profile** is a role: a model, instructions, tools, and a policy. It is what
  you start: `lh --profile reviewer`.

```yaml
default: builder
providers:
  local: {endpoint: http://127.0.0.1:8080/v1/chat/completions}
models:
  small: {provider: providers/local, id: local}
shells:
  here: {command: [/bin/sh, -c], cwd: $target, target: $PWD}
  box: {command: [ssh, -T, box], input: stdin, target: box}
policies:
  careful:
    shell: {'(git (status|diff)|ls|cat)( [^;&|<>$`()\n]*)?': allow}
profiles:
  builder:
    model: models/small
    shells: [{shell: shells/here, name: shell}, shells/box]
    agents: [reviewer]
    policy: policies/careful
  reviewer: {model: models/small}
```

## Tools

A model has three kinds, and a profile says which:

- **Shells.** Each is a tool of its own name. What a command runs through is
  written in the record, so a shell may be a container or another machine.
- **MCP servers**, over stdio or HTTP. Their tools are described to the model
  when it asks, and not all at once.
- **Agents.** Other profiles this one may start as children. A child is a
  session too: open it, watch it, prompt it.

**Store and load.** Every output is kept under a name. A call can take one as
its input, so what one command printed is filtered by the next without passing
through the model. An output too long to show is cut, and the whole of it can
still be loaded.

**Mounts** are directories of files, such as skills, that a session may load by
name wherever its shells run.

## Policy

Rules that say whether a call runs: `allow`, `ask`, `deny`, or a program of yours
that decides. Each rule is a pattern that must match the whole command, and the
last that matches wins. A call no rule matches asks. `lh policy check` says what
a command would meet, without running it.

A policy is not a sandbox. It reads what a command says, not what it does, and
an allowed command can do whatever your user can. For a boundary, give the
session a shell in a container or on another machine.

## Clients

- The **terminal**: `lh`.
- The **page**: `lh serve`, in a browser or on a phone. It listens on this
  machine only; reaching it from elsewhere is a proxy's or a tunnel's work.
- The **window**: [desktop](desktop.md).
- **Programs**: `lh run`, whose [events](run-json.md) are stable.

Each can reach a daemon on another machine with `--host` or its like. Both ends
must be the same version of `lh`.

## Where things are

`lh paths` prints them. The configuration is in `~/.config/lh`. Sessions are in
`~/.local/state/lh`, readable by your user alone. `lh` sends a conversation to
the model's provider and to nobody else; what a command or an MCP server sends
is its own doing.
