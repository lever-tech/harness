# Configuration

A person's configuration is one YAML file, `~/.config/lh/config.yaml`, and the files it includes.
The whole idea: **a file is a closed unit with declared inputs, and `include` is the one
operation.** It splits a person's file into several, shares a crew between people, and stamps a
pattern out several times. lh merges nothing and inherits nothing: every record it reads is
complete as written, and nothing is looked up outside the file a name is written in. Writing a
shared part once is YAML's own business, inside one file (rule 9).

```yaml
default: home
providers:
  openai: {endpoint: https://api.openai.com/v1/responses, wire: openai_responses, api_key_command: pass show openai}
models:
  strong: {provider: providers/openai, id: gpt-6.1-sol, context_tokens: 272000}
servers:
  slack: {command: [mcp-slack]}
profiles:
  home:
    model: models/strong
    mcp: [servers/slack]
    agents: [crew/lead]
crew: {include: ../crew, with: {strong: models/strong, servers/slack: servers/slack}}
```

## Words

- A **record** is a map lh reads by a closed list of fields: a profile, a model, a provider, a
  server, a policy. What kind it is comes from the field that uses it, never from where it sits.
- An **entry** is a record with a path: `models/strong`, `profiles/home`.
- A root key is one lh reads (`default`, `profiles`, `models`, `providers`, `policies`, `shells`,
  `servers`, `theme`, `themes`, `status`, `notify`, `zoom`, `keys`), a file an include brings in, or a
  namespace of entries, as `servers: {slack: ...}` served by `mcp: [servers/slack]`, or the map an
  anchor's fields wait in to be taken with `<<`. `lh config check` refuses a key that is neither,
  and one that holds a value where entries belong: a `profile:` for `profiles:` would otherwise
  hide every entry under it. A key on the way is a plain name: not empty, not `.`, `..` or
  `include`, and without `/`. `inputs` belongs to a file that an include brings in, never to the
  person's root file.

## Rules

1. **The profile** is what a person or an agent starts. Its fields are a closed list; an unknown
   field is an error at its line; a field left out has the schema's constant default, never a
   value from another entry. A profile is a role; a model is what it runs on. A profile that names
   no `model` runs on the one `default: {profile, model}` names, its `effort` is an ordered
   preference the model's offer is weighed against, and `efforts`, `default_effort` and
   `compact_threshold` are the model's own: stated once, for every role that runs on it.
2. **Names.** Where a field takes a record, the value is the record written in place, or a
   string: the path of an entry, keys joined by `/`, counted from the root of the file the string
   is written in. A name that is neither a key of that file nor one of its inputs is an error at
   its line. Entries do not nest: a name may not point into a profile.
3. **Include.** `KEY: {include: PATH, with: {...}, replace: {...}}` as the whole value of a root
   key brings a file in under that key. Anywhere else `include` is an ordinary key. PATH is a
   YAML file, or a directory holding `config.yaml`, relative to the including file. The included
   file stays closed: its names count from its own root. Each include is its own copy: the same
   file included twice is two independent trees. A file that includes itself, directly or
   through others, is an error; so are more than 64 includes or 8 levels.
4. **Inputs.** `inputs: [strong, servers/slack, effort]` declares what an included file needs
   from whoever includes it: a record, a map of records, or a plain value. In that file, a name
   that is an input or below one points into what was given, and a string that is exactly an
   input's name stands for the given value wherever it is written. `with` gives every declared
   input and nothing else; each value is an entry of the including file when it names one, else
   the value as written. An input is not also a key of its file, and no input is inside another.
   The person's root file declares none.
5. **Replace.** `replace` maps the path of an entry the included file itself defines to a whole
   value from the including side. The replaced entry is not consulted any more: no field falls
   back to it. A field, an input, or anything inside a further include cannot be replaced.
6. **Profiles a person starts** are the members of each file's `profiles` map, named by their
   path without the `profiles` keys on the way: `profiles/home` is `home`, `crew/profiles/lead`
   is `crew/lead`. An entry elsewhere is a profile only agents reach, by its path. Two listed
   profiles with one name are an error. `default`, in the root file, names the profile a bare
   `lh` starts; with one listed profile it may be left out. A profile that says `hidden: true` is
   left out of every listing, and the only-listed-profile rule counts it out; by its name, short
   or as a path, and as another profile's `agents` entry, it is reached all the same.
7. **An absent server.** A server with neither `command` nor `url` is no server: selecting it
   grants nothing and starts nothing. It is how a receiver declines a server a crew asks for:
   `with: {servers/slack: {}}`.
8. **Scalars are text until a field asks.** A string field takes `no`, `1.0` and `true` as
   written; a number field parses its digits; only a field that takes any JSON (`extra_body`)
   reads an unquoted `true`, `false`, `null` or number as that. Maps keep their written order.
9. **YAML.** Block and flow style, quoted and multi-line strings. Inside one file an alias
   (`*name`) repeats a whole value, as a copy, and a merge key takes a map's fields:
   `{<<: *base, model: models/strong}` reads as if the fields of `base` were written where `<<`
   stands, except those the map writes itself. It is one level deep, so a field is taken or
   replaced whole; `<<: [*a, *b]` takes from several, the first that has a field giving it. Both
   are text repeated before lh reads a record: each field keeps the line it was written on, and
   neither reaches into another file. Tags, duplicate keys and several documents are errors, and
   a file is bounded in bytes, values and depth.

   ```yaml
   base: &base {rules: [rules.md], mcp: [servers/slack], policy: {shell: allow}}
   profiles:
     home: {<<: *base, model: models/strong}
     fast: {<<: *base, model: models/small, mcp: []}
   ```
10. **Tools a profile offers** are what it names: `shells`, `mcp` and `agents`, each a list. A shell
    is a record whose fields are a closed list (`command`, `cwd`, `target`, `input`, `env`,
    `description`, `timeout_s`, `output_bytes`), and a tool of its own name. It is selected as any
    record: `shells: [shells/bash, {shell: shells/box, name: docker, target: /srv}]`, where a record
    written in place needs a `name`, and `target` overrides where it runs in that profile alone.
    A profile without `shells` offers the one default, `/bin/sh -c`; `shells: []` offers none.
    `command` is what a command runs through, as its last argument, or its stdin with
    `input: stdin`. A session keeps the shells its profile named when it began, and an agent has the
    shells of its own profile. `--shell [NAME=]VALUE` where a new session begins, or where a fork's
    copy begins, says where one runs instead, that shell's or the first one's, and changes no
    record. An `agents` entry is a profile it may start, named or shadowed under a name of this
    profile's own: `agents: [crew/lead, {profile: helpers/builder, name: builder}]`. The name is
    what this profile's model is told, calls, and reads back; the profile behind it is what runs,
    and is nowhere in what that model sees. A shadow is one profile's business: another profile
    naming the same entry starts it by its own name, and the graph, the cycle check and `lh config
    check` all walk the profile behind the name.
11. **Files.** A rule file, skill directory or script is a path relative to the file that names
    it. The person's own files are those under the directory of their root file. A file included
    from outside it is foreign, and confined to its own directory: its paths and its includes
    stay inside. A link out of a foreign tree is refused. A value given through `with` or
    `replace` keeps the base and the reach of the file it was written in: the receiver may give
    its own file, the crew may not reach out.
12. **Nothing runs early.** Loading, checking and showing a configuration run no command. A
    provider's key command runs at the first request to it; a server starts at the first list or
    call by a session that holds it; a provider's declared `limits` command runs at a request a
    session on that provider makes, and no more than once an interval, the interval being at
    least the deadline one run is killed at, so two runs never overlap.
13. **Billing.** A provider says how it charges with `billing: metered | plan`, and a model of
    that provider may say it for itself: the model's own field wins, and `metered` is the
    default. `metered` is charged by the token, so a price the provider reports is a price and its
    zero against tokens spent is no price at all. `plan` is not billed per token: no dollar is
    shown for it anywhere, no estimate stands in for one, and what it spent is counted in tokens.
    `lh stats` reads this from the file as it is now, since the log holds no billing: a model is
    looked up by the endpoint it was served at and its id, so one id served by two endpoints
    bills as each of them says, and the record that counts is the one written — in a `models`
    map, or in place in a profile. An attempt whose endpoint the file no longer names is read as
    metered and counted apart, and `lh stats` says how many there are, because a plan's dollars
    would be fiction. A file that cannot be read at all is the third case: `lh stats` stops on it
    rather than read every attempt as unmapped, while a terminal's stats panel and a served page
    say the configuration could not be read and draw no dollars. A configuration is read for
    billing record by record, so a file a session never runs may still be one billing refuses:
    that is no reason to keep a person out of a session, and no figure is made of the guess.

## Not built yet

- Approval of a foreign include by the digest of what it names, and the diff when it changes.
  Until then an include is trusted as the person's own line that names it.
- A repository's own `.lh/config.yaml`; flows; skills that need a server.
