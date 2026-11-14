This file explains the configuration's boundaries and the choices behind them.
The manual gives the format; this records evidence, rejected designs and costs.

## Why YAML rather than another language?

- Skills already require YAML front matter. The owner's reason for rejecting
  TOML is: “if we need yaml anyway, why also introduce toml on top”.
- The local survey reads 3,358 SKILL.md files, deduplicated by device/inode.
  It finds 3,335 valid closed headers; 1,734 use multiline scalars and 33 use
  flow collections. A tiny `key: value` reader loses real inputs, not extras.
- Those files contain 1,056 distinct header hashes, including caches and
  copies. There are 695 traversal errors or bounds. This is evidence about
  readable local files, not 3,335 independent authors or the whole ecosystem.
- The portable skill format is YAML plus Markdown, not a configuration or
  permission standard: <https://agentskills.io/specification>.
- A general evaluator is unnecessary for static configuration. Generating YAML
  externally keeps the choice of language with the person who owns the file.

## Why own a reader layer, but not the YAML grammar?

- `lh-yaml` delegates grammar to pinned `saphyr-parser` 0.3.4. Its own layer
  builds an ordered, marked tree and applies application policy.
- Scalars retain decoded text and whether they are plain. The consuming field
  decides numbers, booleans and JSON. A generic typed value loses that choice.
- Keys and values keep source positions, including alias-definition positions.
  An unmarked deserialized value cannot explain an included field's origin.
- The dependency comparison ports 77 reader cases and adds four probes.
  Saphyr's tree API plus 147 lines of glue matches all 81 acceptance/tree
  results, but still needs policy preflight and origin repair. A library call
  does not replace the contract. That experiment predates merge-key support.
- A homegrown subset prototype accepts 3,334 of 3,335 valid skill headers and
  survives 70,840 mutations without a panic. Yet eight of 16 accepted
  adversarial documents differ from the reference reader. Six expose clear
  syntax/tree defects; two folding differences lack independent arbitration.
  Corpus acceptance alone is insufficient to justify owning YAML grammar.

## What does the reader refuse deliberately?

- Explicit tags are refused: the schema decides types, not YAML constructors.
- Collection keys are refused: configuration names and record fields are text.
- Duplicate decoded keys are refused rather than silently choosing a value.
  Written order remains significant for policy rules.
- Multiple documents are refused: one input supplies one value tree. File
  composition belongs to the include loader, not YAML stream semantics.
- Unknown and recursive aliases are refused. Ordinary anchors and aliases are
  accepted, with expansion charged before copies are materialized.
- YAML `<<` is accepted as shallow field copying. Explicit fields win and
  fields replace whole. This is not profile inheritance or recursive merging.
- The later real-file trial compares 19 profiles: aliases alone take 199 lines
  with nine repeated mentions per profile; shallow merges take 145 lines, or
  153 with comments. This reverses the earlier merge ban: reuse is visible at
  each use, works for any record and cannot cross a file boundary.
- Input bytes, expanded nodes and depth are bounded. These are not a proof
  of bounded scanner CPU or a separate total expanded-scalar-byte budget.

## What evidence selects the grammar engine?

- The event-parser trial uses all 402 cases of the official YAML test suite,
  comparing scalar text, tags and alias topology against expected events or
  rejection. Saphyr 0.3.4 passes 402/402.
  Suite: <https://github.com/yaml/yaml-test-suite>.
- A strict Saphyr-layer prototype reads all 3,335 valid surveyed headers with
  zero accepted-tree disagreements against the differential oracle.
- Line truncation, duplication and deletion produce 69,434 skill mutants;
  another 147 adversarial mutants bring the total to 69,581. The prototype
  shows no observed panic, hang or accepted-tree disagreement against strict
  serde-saphyr. These are prototype results, not a run of today's loader.
- The same suite score does not select yaml-rust2: an extra empty clipped
  block-scalar case gives wrong content, and mutations find 199 discrepancies.
- These runs are not sustained coverage-guided fuzzing or a security audit.
  Their strict prototype rejects anchors; the built layer now accepts bounded
  aliases and merges. Do not transfer its entire acceptance policy to lh.
- The pinned parser still rejects a tab immediately after a colon, although
  YAML 1.2.2 permits that separator. A regression test records the known gap;
  this is not intentional rejection of all valid YAML using tabs.
  Specification: <https://yaml.org/spec/1.2.2/>.
- The largest surveyed header is 9,620 bytes. The prototype allows 16 KiB;
  current skill discovery reads only 8 KiB. Full reader-corpus acceptance does
  not establish that current discovery sees every surveyed skill.

## Why include rather than inherit?

- The owner says: “I don't like the idea of inheritence. I like the idea of
  including though”. Named profile bases and overrideable named fragments
  lose for the same reason: a consumer's meaning depends on another profile.
- Complete named values remove repeated connection and model data without
  making one profile the defaults of another. Missing fields use constants,
  not values from the root or the starter file.
- Names are paths in a file, not fixed provider/model registries. The field
  using a record determines its type. More special registries would solve
  particular examples rather than sharing in general.
- Each included instance is closed. Explicit inputs replace ambient lookup;
  including the same file twice permits independent receiver bindings.
- A supplied value retains its author's path base and confinement. Rebasing
  everything to the receiving file breaks movable crews and local inputs.
- Whole-entry replacement avoids field-specific merge and deletion rules.
  Its cost is real: a replaced record misses upstream additions, and a
  receiver cannot reach through an include to patch its nested include.
- Automatic directory-to-map loading loses to explicit includes: a backup,
  cloned repository or skill asset must not become active configuration.
- First-root-wins filesystem objects avoid merging but force whole-object
  copies for small edits. More files do not solve authoring or customization.

## What travels when a crew is shared?

- Share the configuration with its source-relative prompts, skills and ordinary
  shell flows. Git supplies transport and revisions; no new flow interpreter
  or package manager follows from the sharing requirement.
- Receiver-owned model connections and accounts are explicit inputs. Passing
  a model record binds its endpoint and credential source together, instead
  of accidentally retaining an author's endpoint with a receiver's secret.
- Independent include names distinguish two publishers' reviewers. A crew's
  references do not search the receiver for a convenient same-named profile.
- An absent MCP server is meaningful: selecting a record without a transport
  starts nothing. Removing an unavailable service need not mean copying every
  role or inventing a fake executable server.
- Includes and path confinement are not trust grants. Imported configuration
  can name executable servers and policy programs. Review those and their
  dependencies when updating; a Git revision identifies content, not safety.
- Content-bound review of the entire execution closure is a sharing criterion,
  not a guarantee supplied by the include reader. A moving dependency behind
  unchanged argv can change execution without a configuration diff.

## Why mounts and private mounts?

- A mount names host data even when commands run remotely. Loading that data
  does not require the remote shell to possess the host's files.
- Public and private mounts differ in who reads: the model can load public
  mounts; the person can send files from either. Nothing writes through them.
- `private_mounts` wins over `snippets` because it names the same resource with
  one access difference. A private mount can hold whole skills, not just text
  snippets. Separate maps also avoid overloading `model` to mean visibility.

## What belongs in defaults, and what stays the person's?

- The starter supplies provider/model examples and a local shell, not installed
  MCP services or a coworker's accounts. Credentials remain prerequisites;
  its ChatGPT example also requires replacing the literal model id `MODEL`.
- Default instructions keep only the AGENTS.md rule. In the instruction
  ablation, Luna and Sol each run three times per arm: the repository rule is
  followed 6/6 with that line alone and 0/6 with no instructions or batching
  alone. This narrow result does not justify a general behaviour manifesto.
- Named shells have one map form, not a second shorthand to maintain. They
  describe each profile's tools; a child gets its own profile's shells.
- Conversation choices do not edit profiles. Moving a shell or disabling a
  server or child profile affects that conversation alone, not its children.
- “lh never writes the configuration”: it may live in Nix dotfiles. Printing
  a starter leaves creation and replacement to the person. Prompt-generated
  policy and an init command that rewrites the file lose on this boundary.
