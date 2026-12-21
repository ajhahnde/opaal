# Changelog

All notable changes to OPAAL are documented here.

## [Unreleased]

## [1.14.0]

### Added

- Use decimal Number as the default numeric type, with exact input, 34 significant
  digits, nearest-even arithmetic, and checked finite magnitude. Number can be
  used in task inputs and all eight scalar math operations.
- Convert numeric values with `@number`, `@int`, and `@float`. Exactly integral
  Number values can be used in list and string positions, ranges, and take/drop
  counts.

### Changed

- Number is an independent value and type. Numeric literals use compatible Int
  or Float context when available, and stored values retain their families.
  Int and Number arithmetic promotes Int exactly. Float and Number arithmetic
  requires an explicit conversion. Equality and ordering compare all three
  families exactly.
- Untyped JSON numeric tokens decode to Number. JSON output uses canonical
  decimal notation for Number and retains the existing typed encodings for Int
  and Float. Typed TOML continues to decode its concrete numeric families.
- The Rust runtime adds `Value::Number`, checked decimal constructors and error
  reasons, and `ExpressionIntrinsic::Number`. Exhaustive `ModuleTypeError`
  matches need `NumberLiteral`, and the builtin registry array lengths change.
  See the [Rust migration notes](crates/README.md#decimal-number).
- Prepare and accept new plans with OPAAL 1.14.0 after migrating numeric source
  and inputs. Existing audit receipts retain their historical toolchain identity.


## [1.13.0]

### Added

- Annotate results, parameters, and collection slots with `Number` to accept
  either `Int` or `Float` and preserve the original numeric type.
- Use `match` in a binding, return, or other expression to produce a value.
  The checker verifies coverage and checks each arm's result type. Only the
  first matching arm whose guard passes supplies a value.
- Projects that use explicit builtins, value-producing `match`, or `Number`
  annotations can declare `required_opaal = ">=1.13.0,<2.0.0"` in `opaal.toml`.

### Changed

- Exhaustive Rust matches on `opaal_runtime::module::ValueType` need an arm
  for `ValueType::Number`. Values use `Value::Int` and `Value::Float`.
- Expression builtins require an `@` prefix. Use `@status`, `@args`,
  `@env(...)`, `@float(...)`, `@glob(...)`, and `@int(...)`. Update former
  implicit uses and remove type arguments from calls to these builtins.
  Ordinary names and calls resolved through lexical declarations keep their
  spelling. Prepare and accept a fresh plan after migrating project source.
- The Rust syntax API adds `TokenKind::AtWord`, `ExpressionKind::Builtin`,
  and `ExpressionKind::Match`. See the [Rust migration notes](crates/README.md#explicit-builtins-and-value-matches)
  for exhaustive matches over diagnostics, hovers, and depth errors.

### Documentation

- The repository overview covers DNF, Homebrew, and APT installation, source
  builds, and how the interpreter runs OPAAL scripts.

## [1.12.0]

### Added

- On Linux, start the language server with `--discover-project` to discover
  `opaal.toml` directly in a single local workspace. Explicit manifest
  selection takes precedence.
- Build the OPAAL VSIX from source for syntax highlighting and language server
  integration in VS Code, VSCodium, and Cursor.
- Use the shared Vim and Neovim runtime for `.opaal` file recognition and syntax
  highlighting, with language server setup for vim-lsp and Neovim's built-in client.
- Use `opaal-mode` in Emacs for `.opaal` file recognition, syntax highlighting,
  and comment commands, with optional Eglot setup.
- Build one JetBrains plugin ZIP for `.opaal` file recognition, diagnostics,
  definition navigation, and formatting in IntelliJ IDEA and PyCharm.
- Build the OPAAL Tree-sitter grammar for syntax highlighting and symbol tags
  in clients that load Tree-sitter grammars.
- Install the [Zed development extension](editors/zed/) for `.opaal` file
  recognition, syntax highlighting, diagnostics, definition jumps, and formatting.

### Changed

- Project TOML documents and `std::data::toml_decode` accept TOML 1.1 syntax,
  including multiline inline tables and trailing commas in inline tables.

### Fixed

- Fix standard worker startup on Arch Linux x86_64 by recognizing the glibc
  interpreter path in system library metadata.
- Give the language server time to exit when IntelliJ IDEA or PyCharm shuts it
  down normally.
- Reject the JetBrains plugin on IntelliJ IDEA Open Source builds.

## [1.11.0]

### Added

- Select an immutable List window or String excerpt with `value[start:end]`.
  Bounds are zero-based Int positions with an exclusive end. String positions
  count Unicode scalars. Empty List windows retain their element type.
- Infer inline `list::map` closures from a typed input and a single value
  expression. Inferred List types survive empty input and later prompt cells.
- Build eager lists with `[expression for item in items if condition]`.
  Generate from a List or Range, optionally bind original positions and
  tuple slots, and filter using a Bool expression. Empty results retain
  available element types.
- Mark module-level declarations public where they are defined with
  `export def`, `export let`, `export mut`, `export action`, `export type`
  and `export enum`. Inline destructuring exports every bound name. Use a
  grouped export list to select individual bindings or support older tools.
- Iterate with a zero-based Int position using `for index, item in items`.
  Bind tuple slots directly with `for (number, label) in rows` or combine
  both forms with `for index, (number, label) in rows`.
- Add typed tuples and destructuring. Return fixed-size mixed results such as
  `(3, "ready")`, annotate them as `(Int, String)`, and bind their slots with
  `let (count, label) = result`. Tuple patterns also work in function parameters
  and match arms.
- Select a value with `if condition { value } else { fallback }` in bindings,
  return values, and other expression positions. The checker visits every arm
  and execution evaluates only the selected value. `else if` chains end with a
  required `else`.

### Changed

- Linux ARM64 archives and checksums use the `linux-arm64` platform suffix
  starting with 1.11.0. For earlier releases, use the `linux-aarch64` suffix.
- Development guides now group source builds, CI qualification, and runnable
  examples by task. The macOS arm64 build and qualification runner uses macOS 26.
- Update `serde_json`, `unicode-width`, `unicode-normalization`, and `libc` to
  newer patch releases.
- In grouped jobs, an adjacent comma after a bare command name starts a
  tuple when another slot follows. Embedders can preserve a registered
  comma-bearing command head with an escape such as `(name\, argument)`.

### Fixed

- Preserve interpolation before record and closure literals when formatting.
- Preserve bare `#` words, comments after explicit continuations, and the
  line after a final explicit continuation when formatting.
- Preserve quoted text across escaped newlines when formatting.
- Allow unary expressions after whitespace in `if` expression arms so
  formatted arms reparse.

### Security

- Update `rustix` to resolve RUSTSEC-2026-0486 and upgrade the terminal editor
  to remove its unmaintained `chrono` dependency (RUSTSEC-2026-0543).

## [1.10.0]

### Added

- Replace one list element with `items[index] = value` on a mutable local binding.
  Existing aliases keep their values. Indices are nonnegative Int positions;
  bounds are checked before the replacement expression runs. Retained element
  types, resource limits and cancellation apply to the new list and final rebind.
- The four standard print helpers (print, println, eprint, eprintln) accept one
  `Any` argument and display ordinary data directly, including numbers, Bytes, paths
  and structured reports. Existing String bytes, LF behavior, effects and
  partial-transfer evidence are unchanged. Nested values retain their quoted display.
  Error, Callable and opaque operational values anywhere raise `IO005` without output.
  Preparation shares evaluation work/scratch budgets, allows depth 128, and refuses output
  exceeding 1048576 bytes including LF (`IO001`) before transfer. Raw byte writers
  remain byte-exact.

### Fixed

- Destructuring heterogeneous lists no longer narrows every binding to the
  first element's type. Declaration and match patterns inspect the complete
  value under the existing evaluation budget and cancellation checks.

## [1.9.0]

### Changed

- Actions now contain their mandatory static effects prologue inside one outer
  body, with comma-separated requests. Move the old body opening brace before
  `effects`, indent the prologue, and replace request semicolons with commas:
  `action ready() -> Int { effects { clock.wall(), } return 5 }`.
  This is an intentional source break within 1.x. Only the contained form is
  supported; formatting rejects old syntax without rewriting it. Result types,
  effect requirements and grants retain their meaning. Edited sources require
  fresh plans and explicit acceptance before execution. Use OPAAL 1.9.0 or later;
  migrated runnable projects and templates require `>=1.9.0,<2.0.0`, so older
  toolchains refuse them before loading source.

## [1.8.0]

### Added

- Export local top-level declarations with trailing-star prefixes such as
  `export { test_*, Item }`, with shared checking, formatting and editor support.
- Write same-name record fields and nominal pattern bindings once, as
  `{name}` or `Server {name}`, with existing lookup, typing and binding rules
  across checking, formatting and editors.
- Compose list literals with explicit, ordered one-level spreads such as
  `[...items, extra]`, with shared checking, formatting and editor support.
- Update mutable numeric variables with `+=`, `-=`, `*=`, `/=` and `%=` using
  the existing arithmetic, type and assignment rules.
- Select named exports with `import std::math::{abs as magnitude_of}` or local
  and project origins. Selected names preserve original identities and authority,
  support explicit re-exports, and work across checking, formatting and editors.
- Allow module imports to omit a repeated alias and collect entries in a flat,
  ordered group. Explicit renaming remains available for every entry; existing
  single imports remain valid. New syntax requires a matching toolchain.

### Fixed

- Make native standard-stream test fixtures respect host page sizes, including
  hosts with 16 KiB pages.

## [1.7.0]

### Added

- Add native GNU/Linux AArch64 support, including foreground processes,
  controlled native tools, Docker inspection and CLI/language-server archives.
  GNU/Linux AArch64 requires glibc 2.35 or newer and Linux kernel 6.3 or newer.

### Fixed

- Recognize split process-reaping trace records during native qualification,
  preserving checks for the exact child and successful cleanup.
- Handle valid entropy requests in the worker-protocol fuzz driver without
  falsely reporting a stalled worker.

## [1.6.0]

### Added

- Bind byte-pinned native executables through the existing project ToolIdentity,
  process action and explicit accepted-plan lifecycle on Linux x86_64. Native
  versions remain absent; child effects and dynamic dependencies are unenforced.
- Add non-executing repository-check preparation and diagnosis, shared saved/live
  repository policy, pure tests and an independent Python comparison.
- Add closed native plan/check/journal/audit v5 and project inspection v2 forms.
  Existing maintained-only forms remain unchanged; older readers refuse native
  forms rather than downgrading or automatically reaccepting them.

## [1.5.0]

### Added

- Add named pure policy tests with static reachable-effect admission, fresh
  ordinary module contexts, finite case/suite budgets and safe text/JSON results.
- Add accepted-plan task runs with exclusive journal, receipt and reserved audit
  evidence, unchanged report stdout, safe stderr summaries and complete
  execution/cleanup/evidence exit selection.
- Add passive bounded text/JSON task explanation with correlated recorded
  outcomes, conservative legacy/incomplete conclusions and payload-free codes.
- Add fixed offline and explicitly qualified Linux live image-check project
  initialization with embedded assets, exclusive private files and retained
  partial setup on failure.
- Add static project diagnosis with bounded safe text/JSON findings, shared
  task/input/authority checks and local identity observations. Diagnosis never
  executes a task or contacts Docker; live readiness remains unknown.

### Fixed

- Update the pinned TLS dependency to include upstream security fixes.

## [1.4.0]

### Added

- Add static `task list` and typed task inspection with escaped text and closed
  JSON output, plus `plan --format digest` for an explicitly persisted plan.
- Add `execute --require-true` with mandatory `--receipt-out` for Bool-returning
  tasks. After cleanup and evidence persistence, true exits 0, false exits 1,
  operational or evidence failure exits 2, and requested cancellation exits 130.
  Ordinary execution retains its existing exit policy.
- Add `std::docker::Image`, pure `decode_image`, and controlled `inspect_image`
  for one explicitly bound local Linux Docker target. The fixed profile requires
  a single-image manifest Descriptor matching the full observed image ID;
  indexes, manifest lists and descriptorless responses refuse. Saved data uses
  the same bounded decoder on Linux and macOS.
- Add a reusable image check policy and saved/live task references with explicit
  full image ID, platform and revision expectations, native Bool assessment,
  escaped reports, exclusive evidence and offline package qualification.

### Changed

- Write v4 project check, plan, journal and audit artifacts and v2 execution
  receipts, recording target bindings, selected outcome policy, assessment and
  cancellation reason. Legacy closed readers remain available; existing
  artifacts are not automatically rewritten or replayed.

### Validation

- Give the successful native partial-write test 30 seconds of scheduling
  allowance while preserving its partial-count checks and the separate
  50-millisecond deliberate cancellation tests.

### Fixed

- Reduce macOS standard-stream transport delays when the datagram queue is full,
  preserving operation deadlines, cancellation and transfer accounting.

## [1.3.0]

### Added

- Add bounded `std::io::read_stdin`, byte `write_stdout`/`write_stderr` and
  String `print`/`println`/`eprint`/`eprintln`. Native source and terminal
  sessions bind distinct endpoints; controlled actions require declared
  `stdin.read`, `stdout.write`, and `stderr.write` effects and separate grants.
  Reads fail without returning truncated values; partial/uncertain transfers
  remain consumed and are never automatically replayed.
- Add exclusive `--receipt-out` execution receipts for stream-output tasks,
  carrying safe outcomes and cumulative progress separately from data channels.
  I/O tasks share Random's metadata-only v3 evidence and host byte budget.
- Add self-contained processor and CI job-check references with strict JSON,
  successful acquisition before launch, explicit domain policy and distinct
  source/controlled exit mapping, plus both-host fixture archive qualification.
- Add bounded `std::random::int`, `float`, and `bytes` under explicit
  `entropy.system` authority. Ordinary native CLI and interactive calls use an
  owned same-image entropy worker; controlled tasks require declared effects
  and selected environment grants. Pure functions, callbacks and imported
  initializers refuse entropy, including calls that draw no bytes.
- Add metadata-only v3 check, plan, journal and audit artifacts for tasks that
  declare entropy or standard streams. Routine evidence retains progress and outcomes, omitting
  sampled values, derived payloads and their digests for the whole affected run.
  Existing tasks continue to use v2 artifacts.

### Fixed

- Preserve punctuation inside command words when formatting action bodies.

## [1.2.0]

### Added

- Add pure `std::math` scalar operations: homogeneous Int/Float `abs`, `min`,
  `max`, and `clamp`, plus Float `floor`, `ceil`, `round`, and `sqrt`.
  Calls select complete argument tuples, preserve finite Float and positive
  zero, and report checked overflow and invalid domains as operation Errors.
  Include ordinary, interactive, and controlled numeric report examples.
- Add opt-in `opaal check --format json SOURCE` diagnostics with a versioned
  schema, UTF-8 byte ranges, related locations, notes, and classified outcomes.
- Add bounded `std::string`, `std::list`, and `std::record` operations for
  text transformation, callback-driven collection processing, selection,
  ordering, and structural record updates.
- Make pure `std::data` operations available in ordinary source and add
  strict JSON decoding with shared resource and cancellation limits.
- Add a reusable CI job report with ordinary, interactive, and controlled
  filesystem examples, plus Linux and macOS candidate archive qualification.

### Changed

- Canonicalize named function and action declarations with separate body braces,
  preserving comments, documentation and effect semicolons. Existing same-line
  declarations remain valid; CLI check/write and editor formatting share one
  style. Piped interactive input now continues incomplete declarations.
- Avoid repeated defining-source parsing in warmed function and callback calls,
  preserving live action permission checks and existing capsule bytes.
- Support local module imports in CLI interactive sessions while retaining
  module and type identities across cells.

## [1.1.0]

### Security

- Source that used `^program` and relied on 1.0's unconditional refusal can
  now start a real foreground process. Children inherit the session
  environment, possibly including credentials, and can perform opaque effects
  under the OS user's authority. This route has no sandbox, accepted-plan
  authority, audit, output redaction, or rollback. Review scripts before
  running them under 1.1.0.

### Changed

- Permit explicit foreground `^program` execution in standalone scripts and
  interactive sessions on qualified Linux x86_64 and macOS arm64 hosts. The
  CLI captures a native cwd and bounded native environment snapshot before
  evaluation. It uses direct argv and `PATH` resolution, existing pipeline and
  `Status` semantics, and owned foreground
  process-group cleanup. Unrelated host effects and background jobs remain
  refused.

## [1.0.0]

### Changed

- Let an editor select exactly one project through an absolute manifest URI at
  language-server initialization, reuse bounded project analysis for saved
  modules, keep open source as editor-local overlays, and leave omitted or
  outside-project documents in explicit standalone mode.
- Add validating deterministic `plan inspect` and `audit inspect` views,
  closed redacted filesystem/process/HTTP/clock/secret-reveal descriptors on
  every effect boundary, and v2 journal/audit schemas whose audits bind the
  independently validated complete-line prefix.
- Make every supported accepted project plan executable: distinguish lexical
  `--input` from digest-bound `--input-file`, support zero or one run-local
  secret while refusing larger cardinality before acceptance, derive execution
  authority and tools from the plan, generate omitted run IDs, and replace v1
  check/plan artifacts with closed v2 schemas.
- Use one predictable value language: bare names for reads, assignment, and
  calls; final-expression block values; `{expression}` interpolation;
  `...{expression}` list spread; and explicit `^literal` external heads.
- Add canonical project check and expiring plan artifacts, exact request-local
  acceptance, stale-revalidated task execution, exclusive hash-chained run
  journals with paired secret-reveal evidence, and read-only complete or
  incomplete audit artifacts while ordinary source remains non-operational;
  process-bearing accepted execution uses retained executable descriptors on
  Linux and is explicitly unsupported on macOS.
- Add maintained bounded data, path, filesystem, time, version, integrity,
  URL, HTTP/TLS, and locked Git/Cargo process APIs with deterministic fakes,
  exact resource ceilings, a one-use typed secret-header sink, explicit child
  environments, and POSIX no-follow/cancellation cleanup.
- Add typed actions with explicit effect declarations, exported project tasks,
  strict project/authority/tool-lock documents, non-executing task inspection,
  and explicit project checks.
- Carry a concrete action identity across analysis, help, and editor queries,
  carry project, task, and environment identities through project checks and
  downstream metadata, and expose project-qualified tool identities through
  manifest and task inspection.
- Add one explicit fail-closed embedding context for exact authority verdicts,
  cancellation and deadlines, secret redaction, and owned-resource cleanup
  while keeping OPAAL source pure-only.
- Treat every UTF-8 `.opaal` module as ordinary directive-free OPAAL source.
- Use one parser, syntax tree, module identity, formatter, runtime, and semantic
  query model across file, interactive, embedding, and editor frontends.
- Key command-namespace compatibility metadata to the installed OPAAL
  toolchain major while retaining independent protocol and result schemas.
- Keep the pure source boundary, structured outcomes, deterministic
  resource ceilings, module aliases, nominal types, operations, and streams.

### Removed

- Remove dollar-prefixed references, braced dollar expansion, command
  substitution, dynamic external-command forms, and unknown-name process
  fallback without a compatibility mode.
- Remove all alternate source-selection, conversion, and compatibility paths
  from the shipped product tree.
- Remove obsolete package, binary, feature, fixture, fuzz, and documentation
  surfaces that were outside the current OPAAL product.

### Validation

- Add a permanent non-publishing release-readiness project and independent
  qualification harness covering secret-free execution, many-secret refusal,
  deterministic plan/audit views, incomplete evidence, full Linux Git/Cargo/TLS
  execution, explicit macOS process refusal, and synthetic-secret absence.
- Add permanent source-product and release-candidate validators.
- Preserve stable `required` and `security-required` workflow aggregates,
  public-boundary checks, benchmark validation, and five-target fuzz smoke.

The first stable release includes tagged source and Linux x86_64 and macOS
arm64 archives containing the CLI and language server. Crates are not published.
