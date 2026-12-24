<!-- Copyright (c) 2026 RioPlay <rioplay@rioplay.dev> -->
<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->

# Changelog

All notable changes to aden are documented here. Format follows
[Keep a Changelog](https://keepachangelog.com/); this project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- Stop reporting a call through a Python, Go, JavaScript, or TypeScript parameter as a call to a same-named function. Existing indexes rebuild on the next graph refresh. Local variables that shadow a function are still not tracked.

## [0.5.1]

### Added

- Batch up to 16 literal source ranges in one CLI or MCP read. Essential MCP grep and query can exclude tests.
- CLI and MCP graph reads can report an active index job. Exploratory reads can return the previous published snapshot with a lagging receipt. Strict reads report when current evidence is unavailable.

### Fixed and improved

- Avoid stack overflows in deep TypeScript inputs and report affected callers in impact diffs. Static caller coverage is partial and can miss real call sites or infer false links.
- Keep generation alive through startup lock contention and avoid redundant work when refreshing or checking unchanged sources.
- Reduce peak memory during snapshot writes and read source spans for matching files during searches against a lagging snapshot.

### Upgrading directly from 0.4.x

- The derived graph index rebuilds in SQLite on the next generation or graph refresh. The browser viewer is opt-in at build time. See the 0.5.0 migration notes below.

### Changed

- **Direct `file` + `start_line` on relationship items (`aden understand`, `aden query`)** — `node_to_json` now surfaces `file` and `start_line` from in-memory `source_span` metadata directly on `backlinks` and `impact` items, letting agents jump straight to `read`/edit without an extra `locate` or `grep` call.
- **Deduplicated pre-refresh source fingerprinting (`aden-cli`)** — When an optimistic read already observed staleness via `source_fingerprint`, `ensure_fresh_with_policy` skips the duplicate pre-refresh full-tree hash pass while preserving post-refresh dirty re-arm and final receipt verification.

## [0.5.0] - 2026-12-06

### Breaking / Migration Notes

- **Browser viewer moved behind opt-in `--features view` (`aden-cli`)** — Default builds no longer include `aden view` or `aden timeline` (saving ~1.87 MB of embedded HTML/JS in shipped binaries). Users who want the standalone offline browser viewer can build with `cargo build --features view` (`aden viz` Mermaid/DOT/JSON remains in core).
- **SQLite WAL store format (`aden-store`)** — Replaces the legacy `fjall` store backend with SQLite WAL (`ADNS\x01`). Existing `v0.4.x` derived stores automatically rebuild on the next `aden gen` / read refresh (ADR-009) without touching source files or git-tracked overlays.

### Added

- **MCP budget enforcement & `--exclude-tests` parity (`aden-cli`, `aden-mcp`)** — Added `aden query --exclude-tests` with MCP parity, exposed `grep` `limit` on the Essential MCP surface, and enforced serialized hard-cap receipts (`enforce_mcp_hard_cap`) with actionable `next_actions` recovery hints.
- **Automatic store housekeeping & enhanced `aden store prune` (`aden-cli`)** — Post-`gen` housekeeping now sweeps orphaned project directories, unreadable legacy `fjall` (`FJL\x02`/`FJL\x03`) stores, and abandoned empty `no_meta` shells at most once every 24h (`housekeeping.stamp`, `ADEN_SKIP_HOUSEKEEPING` opt-out) with grace windows, active-lock checks, and symlink/junction refusal; `aden store prune` adds `--orphans-only`, `--stale-days <DAYS>`, and `--json` while `aden store list` surfaces store format tags (`[sqlite]`, `[legacy:FJL3]`, `[empty]`).

### Changed

- **Opt-in lightweight browser viewer (`aden-cli`)** — Removed `view` from `default` features so shipped CLI binaries carry zero embedded HTML/JS, and collapsed the opt-in `--features view` surface to the single standalone ~39 KB offline relationship browser (`view-simple.html`), retiring the 1.56 MB 2D/3D force-graph JS bundles and multi-viewer templates (`aden viz` Mermaid/DOT/JSON stays in core).
- **Read-path, SQLite WAL, and parser performance pass (`aden-store`, `aden-graph`, `aden-parse`, `aden-index`, `aden-cli`)** — Added strict read-only SQLite opens with revision-pinned WAL read snapshots (`open_read_only_pinned_revision`), reusable LZ4 blob scratch buffers, prepared bulk upserts, deferred cold-load index creation, covering span/edge-direction indexes, and a single lazy auxiliary WAL reader; streamed graph snapshots directly from canonical blobs (`try_prepare_raw`) and switched `locate`, `grep`, and `tree` to selective store-span reads; reused thread-local Tree-sitter parsers with per-session root caching (`ParseSessionCache`), switched `aden-index` to zero-allocation streaming tokenization with lazy snippets, and enabled `strip = "symbols"` for release binaries.
- **SQLite WAL storage backend & consolidated ERD (`aden-store`, `aden gen`)** — Replaced the embedded `fjall` LSM-tree backend with `rusqlite` (`0.43`, bundled SQLite 3 in WAL mode) + pure-Rust `lz4_flex` Postcard blob compression and a normalized 7-table schema (`files`, `nodes`, `node_bodies`, `bases`, `edges`, `symbol_exact`, `meta`, `ADNS\x01` format marker). Canonical merge bases are now reconstructed lazily with copy-on-write preservation (zero eager rows in `bases`), enabling lock-free concurrent multi-process reads, sub-millisecond cold opens, dramatically smaller on-disk stores, and automatic ADR-009 rebuild from prior `fjall` stores.
- **Lean CI workflows (`.github/workflows/ci.yml`, `.github/workflows/quality.yml`)** — Consolidated Linux workspace verification into `Build shipped binaries`, narrowed cross-OS runners (`macos-15`, `windows-2025`) to OS/path/process contracts, gated `rustup` stable and unchanged `editors/vscode` checks off redundant PR runs, enabled PR concurrency cancellation, and switched `cargo-deny` to a SHA-256-verified prebuilt release archive.

### Fixed

- **Rust call-edge accuracy (`aden-parse`, `aden gen`)** — Expand module-scoped `use path as Alias` bindings in emitted edge targets (`collect_use_aliases`/`expand_use_aliases`), resolve cross-crate `::`-qualified calls scoped to the leading crate while rejecting same-name decoys, normalize balanced generic parameters (`Boxed<T>::new` / `Boxed::<i32>::new`), and prevent static external type calls (`Vec::new`, `HashSet::new`) from linking to unrelated same-file methods.
- **Credential scanning (`aden-core`, `aden gen`)** — Require realistic secret token formats in content filtering, ignore common TypeScript identifiers and placeholder literals, and log the triggering rule name and 1-based line number when skipping a file.
- **TypeScript call linking (`aden-parse`, `aden gen`)** — Scope imported TypeScript and CommonJS call targets to matching resolved source files and modules, and classify unresolvable package and builtin calls as `Unresolved` instead of polymorphic drops.
- **Structural diagnostics (`aden-diagnose`, `aden diagnose`)** — Emit `CouplingHotspot`, `GodHub`, and `DuplicateModule` info findings from the indexed code graph, and suppress plain Markdown/text `OrphanDocument` noise when `.aden/` is not configured.
- **Bounded communities & `ask` ranking (`aden-cli`, `aden-mcp`)** — Sort `aden communities` largest-first with `--top` (alias for `--limit`), `--summary`, and `--max-members` (with MCP parity), and recognize inline `::tests::` / `#tests::` Rust test anchors during `aden ask` symbol ranking.

## [0.4.4]

### Added

- Graph analysis limits separate semantic coverage from freshness and result
  completeness, with persisted extractor scope and macro provenance.
- Opt-in project mappings discover logical C APIs declared by source macros,
  preserving original spans without running project code or inferring ABI names.
- A sampled Cargo storage guard enforces one target, monitors output growth and
  free-space reserve, rejects redirects and incompatible build configurations,
  and stops builds on monitoring failure.
- Preview-first `aden store clean` with cache/graph scopes, explicit `--apply`,
  writer and generation exclusion, redirect refusal, and portable-store support.
- Background graph generation with status, wait, and cancellation tools, and
  typed recovery when a required current graph is still being built.
- File-only project browsing, typed continuations for bounded evidence, and
  resident read sessions for the MCP tool paths that can reuse a snapshot.
- **Deterministic source reads** — CLI and MCP `read` return bounded literal
  UTF-8 evidence, source hashes, and hash-pinned byte continuations without
  loading or generating a graph. Enforce project boundaries and exclusions.
- **Explicit traversal controls and diagnostics** — bounded MCP directions,
  depth and edge types, plus opt-in read/generation stage tracing and repeatable
  source, graph-query, and cold-generation benchmark harnesses.
- **Antigravity MCP installer support** — `aden mcp install --platform antigravity`
  registers Aden in the shared `~/.gemini/config/mcp_config.json`, or in
  `.agents/mcp_config.json` with `--scope project`. Includes list/uninstall,
  dry runs, named profiles, lifecycle tests, and setup/compatibility guidance.

### Changed

- Reduce allocations when assembling LLM context by borrowing unchanged lines
  and formatting only the callee names included in the output.
- Reuse source metadata per parsed input instead of reopening and hashing each
  file for every symbol. Rebuild older caches with exact-input source hashes.
- Persist sorted parse batches before admitting more files, preserving global
  linking, overlay baselines and recovery journals without truncating inputs.
- Stream stored documents into the existing v1 snapshot format instead of
  loading a second complete document map during publication.
- Fuse complete hybrid retrieval rankings before constructing snippets and owned
  results, preserving result order, fuzzy contributions and snippet precedence.
- Build the LSP graph once per request and release document locks before IO.
- Reuse current snapshots and prepared symbol lookups, and avoid redundant
  database writes on an unchanged generation run.
- Build the configured static parser grammars from verified source inputs and
  remove extraction scratch files after compiling them. Repeat-build CI checks
  verify that Cargo can reuse the parser output.
- Build the core CLI and standalone MCP with the same locked RMCP 3.11.0 SDK.
  Release checks exercise both MCP entry points from the installed archive.
- Move heuristic `ask` to the Standard MCP surface. Enable Standard or Full
  for an MCP client that uses `ask`. The direct CLI command stays available.
- Bind generation cache reuse to the bytes actually parsed, including equal-size
  edits with preserved modification times. Migrate old generation state once.
- Reduce repeated root derivation and format-check database opens while
  retaining independent pre/post source observations and checkout isolation.
- Reduce repeated viewer search work with stable rank buckets, bounded result
  selection, reusable 2D search candidates, and cached relationship ordering.
  Preserve result order, full symbol coverage, and navigation state.
- Accelerate read, `query`, `asm`, `ask`, `grep`, `check`, and source
  fingerprinting with revision-verified snapshot reads, shared `ask` graph
  sessions, lazy incoming adjacency, parallel file hashing and doc checking,
  scoped root caching, and zero-copy symbol span indexing.
- Polish the Simple, 2D, and 3D graph viewers with refined typography and
  frosted label pills, pooled 3D additive halos, responsive topbar layout, and
  cleaner visual hierarchy without sacrificing frame rate.
- Update Rust 1.90-compatible dependencies in `Cargo.lock` (including
  `url 2.5.9`, resolving `RUSTSEC-2026-0592`) and eliminate all strict Clippy
  warnings across the workspace and `aden-lsp`.

### Fixed

- Resolve bare relative filenames through the current project directory during
  generation, and reconcile interrupted owners before certifying a whole root.
- Treat C parameter and local callback bindings as indirect calls across lexical
  scopes, preserving genuine direct calls and declaration-order visibility.
- Deduplicate identical include metadata from one source file during structured
  assembly without altering source listings, hydration, or other files.
- Distinguish C function declarations from object and function-pointer
  declarations, preserve pointer-returning functions and annotated prototypes,
  and avoid direct call edges through known global object bindings.
- Index functions, types and methods inside inline Rust modules with distinct
  scoped identities, source ranges and lexical relationships. Include inline
  test functions in test-to-code relationships and rebuild older graph caches.
- Extract calls inside common Rust assertion macros while preserving lexical
  closure bindings and source positions, with bounded parsing and conservative
  fallback for unsupported macros or syntax.
- Traverse generic syntax trees and declarator chains without recursive calls.
- Preserve editor PATH lookup, wait for workspace trust, and report server
  startup failures with recovery actions.
- Support current Cargo test artifact layouts alongside older layouts.
- Export MCP tool schemas without root-level composition keywords so OpenCode
  model gateways accept them; retain runtime validation of required selectors.
- Preserve both original binaries on failed Windows and Unix upgrades, and
  retain recovery files if the installer cannot restore a backup.
- Confine source hydration during assembly and indexed passage retrieval to
  verified, permitted source under the selected project.
- Reject source-read byte limits that cannot fit the next UTF-8 character,
  preventing nonadvancing continuation loops.
- Reject invalid `ready` targets before generation and root discovery.
- Retry transient Windows writer-lock creation errors within the original
  acquisition deadline; persistent permission failures still return errors.
- Preserve bounded Cargo assertion output from both streams in CI failures.
- Show an accessible recovery message and 2D export alternatives when WebGL
  cannot initialize, instead of leaving a blank 3D viewer.
- Run source-read, freshness-coherence, path-isolation, and tracing regressions
  in every platform CI job.

### Security

- Backport RMCP's optional Chrono support. The CLI and standalone MCP use
  Jiff through the same SDK build and remove unmaintained Chrono from the
  locked dependency graph.
- Configure standalone MCP startup settings before creating Tokio worker threads.
- Refresh compatible dependencies while preserving Rust 1.90 support; see the
  dependency security record and release readiness gates for scope and limits.
- Update locked dependencies to patch rustls TLS issues and distrusted certificate
  handling, Tokio I/O safety, and zstd memory safety and cross-stream data leaks.
  Replace the yanked `chacha20` and `spin` versions with non-yanked releases.
- Bound risk-evidence source reads before decoding and reject oversized or
  nonregular files before reading their contents.
- Escape 3D legend labels and neighbor IDs in HTML attributes and event arguments
  so repository-controlled quotes remain literal data.

## [0.4.3] - 2026-09-27

This patch makes Aden's default agent path smaller, source-backed, and safe to
continue across a changing repository while preserving the established CLI
machine contract.

### Added

- **Versioned compact `understand` output** — MCP defaults to `compact-v2`,
  retaining freshness and graph revision receipts while removing redundant
  healthy-state metadata. Direct CLI JSON remains on the compatible `full`
  profile unless callers opt in.
- **Verified source-first assembly** — `asm` spends available context budget on
  hash-verified source spans for the seed and nearby symbols, omitting changed
  or out-of-project files instead of pairing stale coordinates with current code.
- **Revision-bound search cursors** — truncated JSON search pages provide typed
  continuation actions whose cursors bind the query, filters, semantics setting,
  offset, and graph revision.

### Changed

- **Universal MCP response ceiling** — every response is capped at 64 KiB after
  execution receipts are attached. Collections and long text are trimmed on
  safe boundaries while trust receipts and exact retained counts remain intact.
- **Faster freshness waits** — readers poll the writer lock while refresh is in
  flight instead of repeatedly hashing the entire working tree.

### Fixed

- **Cross-platform writer liveness** — Windows and Unix lock holders are checked
  through the operating system, live writers are never stolen solely because of
  age, and status distinguishes active, stale, malformed, unreadable, and
  missing lock states.
- **Actionable permission failures** — store permission errors return immediately
  instead of being mislabeled as lock contention and retried for minutes.
- **Lossless capped pagination** — when the MCP ceiling trims a result page, Aden
  removes the invalidated cursor and continuation action so unseen results are
  never skipped.

## [0.4.2] - 2026-09-26

This patch makes code context easier to inspect, copy, and follow in the CLI,
MCP tools, and graph viewers while keeping responses bounded and explicit about
their source and freshness.

### Added
- **Verified source in `understand`** — include the indexed symbol's source with
  hash verification, completeness and clipping metadata, and explicit reasons
  when current source cannot safely be returned. Human output escapes terminal
  controls; JSON preserves the exact source.
- **Runnable navigation actions** — CLI and MCP responses provide structured
  next steps with tool arguments, reasons, and quoted CLI commands for ambiguous,
  missing, and truncated results.
- **Copy context in graph viewers** — simple and 2D views copy bounded source,
  directed relationships, and export provenance. Simple view supports Shift+Y;
  a selectable, accessible dialog handles unavailable clipboard access.

### Fixed
- **Bounded search output** — matching lines use UTF-8-safe, match-centered
  previews with original byte offsets, and JSON responses have a 64 KiB ceiling
  with truthful truncation metadata. Invalid scopes fail explicitly instead of
  silently searching the project root; file scopes retain project anchors.
- **Clear relationship direction** — distinguish incoming references from
  outgoing dependencies while preserving existing machine-readable fields.
- **Useful tree continuations** — suggest narrower scopes containing code
  symbols instead of empty configuration or documentation subtrees.
- **Safe context handoffs** — rebuild MCP navigation actions from trusted scope,
  escape literal search recovery, label static viewer freshness, and prevent
  manual-copy dialog overflow.
- **Upstream gauntlet coverage** — validate bounded file maps and require
  scoped drilldown to named source spans on large repositories.

## [0.4.1] - 2026-09-19

This patch makes Aden safer to upgrade and cheaper for LLM day-to-day use:
one CLI binary can be the MCP server, Windows path spelling no longer splits
a repo across two stores, and default `tree`/`ask`/`ready` stay JSON and bounded.

### Added
- **Versioned agent-usage evaluation** — opt-in neutral handoffs, recorded
  protocol/source/binary identities, correlated observer telemetry, and isolated
  source-review fixtures. Legacy retrieval benchmarks remain unchanged.
- **Repeated small-model validation** — 15 baseline and eight follow-up sessions
  with frozen evidence and independent review. Bounded coding, ambiguity, and
  stale-source cases passed; precise explanations and broad security conclusions
  still require review. These samples do not establish general model reliability.
- **`aden mcp stdio`** — the CLI binary can be the MCP server. `aden mcp
  install` now writes `command: aden`, `args: [mcp, stdio, …]` so hosts launch
  the same binary you just installed instead of a locked sibling `aden-mcp.exe`.
  Standalone `aden-mcp` still works when `--binary` points at it.
- **`aden mcp install --platform grok`** — writes `[mcp_servers.aden]` to
  `~/.grok/config.toml` (or project `.grok/config.toml`) so Grok launches
  `aden mcp stdio`.

### Fixed
- **Public provenance in CI** — recognize explicitly labelled JSON commit and
  SHA-256 fields without exempting credential fields or provider-token patterns.
- **Dependency audit coverage** — audit every workspace crate and optional
  feature, update `rustls` to 0.23.45 for
  [RUSTSEC-2026-0285](https://rustsec.org/advisories/RUSTSEC-2026-0285), and check maintained
  dependency attribution against the lockfile while preserving legal notices.
- **Windows vendored-asset integrity** — preserve the original JavaScript bundle
  bytes on checkout so embedded viewer assets match their recorded checksums.
- **MCP handoff examples** — direct known-symbol navigation is explicit and
  startup examples are replayed through the live MCP/CLI contract tests.
- **Sanitizer documentation** — distinguishes the 4000-byte prefix limit from
  the appended marker and preserves the actual interior-blank-line behavior.
- **Release hygiene** — ignore generated graph/release/Python state, include
  Python scripts in the source-license header gate, and publish portable pilot
  report paths without changing the original frozen evidence hashes.
- **`aden locate <symbol>` shorthand** — a bare positional symbol now behaves
  like `--symbol <symbol>` instead of clap's "unexpected argument" dump; with
  `-s`/`-c` present, a single positional is still the DIR as before.
- **Scheme-stripped anchor spellings resolve** — `asm`/`query`/`understand`
  accept `proj/path#symbol` (the canonical anchor minus the `aden://module/`
  or `aden://doc/` scheme) instead of `anchor_not_found` with an unhelpful
  recovery. Resolution is exact: the scheme-prefixed form must exist.
- **`ask` command questions route to handlers** — queries naming a CLI
  command (e.g. "How does mcp install work?") route to its `cmd_*`/`run_*`
  handler symbol instead of a prose mention; definition questions with no
  matching symbol fail small (`result_state: "empty"` + `locate` recovery)
  instead of returning an unrelated document.
- **Case-insensitive definition lookups** — `Where is Flask defined?` matches
  a production symbol `#Flask` for a depth-0 definition answer.
- **Plain `cargo build`/`cargo test` covers the workspace** —
  `default-members` mirrors the CI gate (all crates except `aden-lsp`); the
  root package only hosts benches (`cargo bench -p aden`).
- **Windows path separators in graph keys** — `source_file` attributes, gen
  cache keys, heal GC live-sets, and span maps used by `tree`/`grep` now
  normalize to `/`, so nested files no longer lose symbols or get over-pruned
  when the store and discovery used different separators.
- **MCP child env on Windows** — the allowlist after `env_clear` is
  case-insensitive, so host `Path`/`SystemRoot`/`USERPROFILE`/AppData vars are
  preserved and shelled-out `aden` no longer fails with empty stderr.
- **MCP empty-stderr failures name the exit code** — when the aden child dies
  before printing (typical Windows `0xC0000135` / `STATUS_DLL_NOT_FOUND` after
  a stripped environment), the MCP envelope includes the exit code instead of
  a bare "no error output".
- **Project identity ignores Windows path spelling** — `project_key` hashes a
  separator-and-case-normalized root, so `git`'s `C:/…` and `canonicalize`'s
  `\\?\C:\…` no longer open two stores for the same repository.
- **Receiver calls no longer steal unique foreign methods** — `hasher.finalize()`
  no longer becomes a `Calls` edge to the only stored `finalize` in the repo
  (`Index::finalize`). `ask`/`asm` on a pinned symbol stay in that crate
  instead of dragging in an unrelated module. Bumps gen logic to 11 so existing
  stores re-link.
- **Default `tree` is the symbol outline JSON** — the graphical directory tree
  was ignoring the global "JSON is the default" contract, so agents that
  invoked `aden tree` (or a CLI child without `--symbols`) got box-drawing
  art. `--human` keeps the old view.
- **Default `ready` is a JSON envelope** — the pre-commit gate always printed
  ANSI PASS/FAIL lines, even when `--json` was the advertised default. `--human`
  keeps the progress view.
- **`ask` no longer pads a good answer with callers** — "what is X?" / "how
  does X work?" now take the depth-zero definition path when X looks like a
  symbol, and leftover budget no longer pulls in callers just to look fuller.
  A pinned `--from` also skips that padding.
- **`asm`/`understand` no longer climb `mod-*` hubs** — following PartOf to a
  synthetic crate node used to fan out every sibling into the assembly.
- **Default `tree` outline is 12 KiB / 768 symbols** — whole-repo first calls
  stay a map; `--unlimited` or a subtree is the escape. `understand` walks
  depth 2 instead of 3.
- **MCP user config discovery** — Amp, OpenCode, and Zed user-scope paths also
  consider `%APPDATA%` in addition to XDG `~/.config`.
- **Stale MCP director fails named** — a locked old `aden-mcp` that shells out
  to a newer CLI now returns `director_stale` (`restart onto aden mcp stdio`)
  instead of `command_failed` / empty stderr. Agents should not retry that
  transport.
- **`grep` rejects regex-shaped literals** — `foo|bar`, `.*`, and escapes
  without `--regex` / `regex=true` error with `needs_regex` instead of
  returning zero hits.
- **`tree` returns a file map when names will not fit** — a first whole-repo
  call lists `path (N)` instead of dumping hundreds of symbol names.
  Subtrees still get the name+line outline.
- **`check` names extra paths** — `aden check a.adoc b.adoc` is
  `invalid_args` ("one directory"), not a clap usage dump.

### Changed
- **Product gauntlet is Rust** — Lean CI runs
  `cargo test -p aden-cli --test low_friction_gauntlet` and
  `cargo test -p aden-mcp --test mcp_live_gauntlet` instead of Python scripts
  (scripts remain for offline experiments only).
- **Cross-OS product matrix** — Lean CI platform jobs (Ubuntu, macOS, Windows)
  run the CLI gauntlet, `cli_tests`, live MCP gauntlet, and regression-lock
  check — not only path/MCP unit contracts.
- **Regression lock is Rust** — `cargo test -p aden-cli --test regression_lock`
  replaces `scripts/verify_regression_lock.py` in Lean and Quality CI. The
  checker normalizes CRLF→LF before hashing so Windows working trees match the
  LF-canonical lock (and `.gitattributes` pins those datasets to `eol=lf`).

## [0.4.0] - 2026-08-06

This feature release makes Aden faster and more predictable on large repositories,
reduces recurring agent context, and hardens installation and release portability
across Linux, macOS, and Windows.

### Changed
- **Transactional source installers** — Unix and PowerShell contributor installs
  stage and smoke-check `aden` plus `aden-mcp` before replacing either binary,
  restore the previous pair on failure, honor custom Cargo/install directories,
  and handle paths containing spaces. PowerShell now also supports `-Uninstall`
  and is exercised under both PowerShell 7 and Windows PowerShell 5.1 in CI.
- **Portable release parsing** — default binaries statically link their selected
  tree-sitter grammars instead of resolving `.so`, `.dylib`, or `.dll` files from
  the CI build directory. Release consumption now indexes real Rust and Go source
  fixtures after installation on every supported operating system.
- **Low-friction agent context** — `asm` now advertises its actual JSON wire
  default, honors an explicit `--format llm`, and keeps full freshness/revision
  receipts in normal strict CLI and MCP responses without requiring callers to
  repeat budget arguments. Tiny explicit budgets retain the bounded minimal
  receipt fallback.
- **Bounded `ask` contract** — recognizable repository-wide audits, exhaustive
  lists, rankings, and remaining-work questions now return compact
  `needs_narrowing` guidance instead of spending context on one misleading
  anchor. Accepted responses expose `question_fit` and `routing_confidence`.
  Context remains at the declared budget unless `--expand` is explicit. Exact
  definition questions now prefer the named production symbol over a method or
  same-named test fixture and use a depth-zero definition path instead of
  graph-wide thin-result escalation. This is verified against Flask and a
  66,000-symbol Linux subset.
- **Token-lean LLM surface** — `tree --symbols` emits an exact code-symbol and
  line-range outline without source bodies or prose headings. It now honors
  subtree paths and bounds normal output to 4,096 symbols / 96 KiB with explicit
  truncation counts and recovery guidance; `--unlimited` remains opt-in. The
  default MCP registry exposes this map while hiding expert tuning knobs;
  compact schemas and startup guidance cut recurring transport context
  substantially. A read-only upstream gauntlet now exercises Python, Go, Rust,
  TypeScript, Uno, and Linux repositories without changing their working trees.
- **Large-repository read performance** — selective anchor resolution, source
  spans, and neighborhood assembly now project directly from fjall and retain
  the read snapshot as a writer-contention fallback. Normal `ask` no longer runs
  whole-project community detection unless `--expand` is explicit. On the
  66,639-symbol Linux subset, a conceptual release-mode `ask` fell from over
  180 seconds (timed out) / ~704 MiB to ~4.1 seconds / ~290 MiB. A dedicated
  source-span partition reduced a warm symbol map from ~454 MiB / 1.34 seconds
  to ~145 MiB / 0.83 seconds, while edge-target projections prevent conceptual
  routing from constructing a full graph merely to rank documentation. Borrowed
  snapshot serialization also removed a full docs+edges clone, reducing cold
  Linux indexing peak from ~1.68 GiB to ~1.32 GiB in release mode. Existing
  per-project stores rebuild once automatically to populate the new projection;
  pinned/shared stores retain a compatible read-only fallback. The storage
  layer moves to fjall/lsm-tree 3.1.8 after these changes passed the external
  corpus.
- **Focused command discovery** — normal `aden --help` shows the navigation and
  impact-analysis product rather than every governance and generic-wrapper
  command. `aden commands` categorizes the still-callable compatibility surface
  and directs developers toward native test/lint/audit tooling.
- **Zero-footprint defaults** — `aden init`, `aden new`, and `--project` no longer
  create `.aden`, `.agent`, `.adenignore`, or project metadata by default.
  Per-user indexing remains automatic; legacy governance/templates require the
  explicit `aden init --templates` opt-in.
- **Cross-platform viewer paths** — viewer payloads keep native filesystem paths
  separate from percent-encoded editor URI paths, so Windows commands and file
  access retain `C:\\...`/UNC semantics while editor links use URL separators.
  Sibling-view and custom-editor values are also URI/JavaScript encoded.

## [0.3.1] - 2026-07-15

This patch release adds Amp MCP installer support and hardens MCP execution
limits and deadlines.

### Added
- **Amp MCP installer support** — `aden mcp install --platform amp` writes the
  `amp.mcpServers` entry used by Amp's global or workspace settings, with
  `--scope user|project` and matching uninstall/list detection.
- **MCP execution tier hardening** — hidden Standard/Full tools now require
  explicit surface opt-in; each server admits at most two CLI children and
  applies 30s/60s/120s cost-class deadlines instead of queueing unbounded work.

## [0.3.0] - 2026-07-10

This release makes successful CLI reads JSON-first, adds explicit `--human`
rendering, improves deterministic context retrieval and prose support, and
hardens graph freshness and lookup performance. See
`docs/migrations/0.3.0.adoc` before upgrading terminal-output consumers.

### Added
- **Read snapshot for concurrent graph loads** (2026-07-03) — ADR-011: `gen`
  publishes `graph.snapshot` (Postcard docs + edges) beside the per-user store;
  `try_load` reads the snapshot when fresh, avoiding fjall `Locked` errors under
  multi-agent workloads. See `docs/adr-011-read-snapshot.adoc`.
- **Writer queue UX** (2026-07-03) — ADR-011 Phase 2: `gen` waits up to 10m on
  `store.lock` with holder `pid`/age notes; `Storage::new_with_retry` retries fjall
  `Locked` opens while readers finish; `aden status` shows active writer + snapshot.
- **Query-aware gather-then-select assembly** (2026-07-03) — `AssemblyOptions.relevance_select`
  (gated, default off) gathers the reachable neighborhood then selects to budget by
  blended relevance and structural proximity. `aden asm --select` activates it when relevance
  is available; an off-topic safety gate (`relevance_confidence`) falls back to the
  structural walk when cross-query calibration is low. MCP `asm` tool accepts `select`.
- **Rust type→method containment** (2026-07-03) — impl methods emit `member_of` edges,
  stored reversed as `Type —Contains→ method`, so Rust type hubs reach their impl-block
  methods in assembly and blast-radius traversal.
- **`understand` duplicate-symbol alternates** (2026-07-03) — when a bare symbol name
  resolves to one anchor but others share the same `#symbol` suffix, `understand` surfaces
  them in text (`## Other definitions`) and JSON (`alternates`).
- **Batch fjall doc ingest** (2026-07-03) — `gen` commits each file's slimmed documents
  and base snapshots in one atomic `put_documents_bulk` batch (fewer journal appends;
  doc and base never diverge on crash).
- **MCP stale-index JSON signaling** (2026-07-03) — read-tool JSON envelopes now
  include `index_stale` (and `stale_hint` when true) so agents detect graph
  staleness without parsing shell `NOTE:` lines. Applied to `grep`, `search`,
  `list`, `locate`, `understand`, `query`, `impact-diff`, and `communities`.
  Bare-array JSON outputs are wrapped as `{"index_stale": …, "items": …}`.

### Changed
- **JSON-first CLI reads** (2026-07-10) — read commands now emit structured JSON
  by default for agent/LLM consumers; `--human` explicitly selects clean terminal
  prose or tables, while `--json` remains a compatibility flag. `ask` and `asm`
  now return versioned JSON envelopes, and `--strict` caps the complete serialized
  envelope. Mutating `heal --propose/--fix/--gc` paths retain their established
  execution output so selecting a renderer can never skip the requested action.
- **Docs synced with ADR-011 read snapshot** (2026-07-03) — `architecture.adoc`,
  `commands.adoc`, `ai-integration.adoc`, `adr-010`, `AGENTS.md`, and `SECURITY.md`
  document `graph.snapshot`, writer-queue UX, and `aden status` diagnostics.
- **Docs synced with assembly + indexer state** (2026-07-03) — `commands.adoc`,
  `ai-integration.adoc`, `architecture.adoc`, and `index.adoc` updated for `asm --select`,
  `understand` alternates, kitoken (not HuggingFace `tokenizers`), and `ADEN_LEXICON_ON`
  opt-in gating. ADR-010 context reflects Phase 1 indexer extraction as shipped.
- **MCP freshness docs aligned with Phase 2A** (2026-07-03) — ADR-010,
  `ai-integration.adoc`, `AGENTS.md`, and `SECURITY.md` now document that
  `ADEN_SKIP_AUTO_GEN` is scoped to read tools only (write tools refresh without
  skip). `ISSUES.md` marks doc-heading orphan linkage as fixed (Phase 5).

- **Structural remediation (Phases 0–6)** (2026-07-02) — ADR-010 strangler indexer
  (`crates/aden-cli/src/indexer/{link,merge,fresh,gen}.rs`); `generate.rs` thinned
  to a re-export shell. MCP `ADEN_SKIP_AUTO_GEN` scoped to read tools; check/heal/
  status JSON summaries for agents; advisory policy wiring (`policy_violations[]`);
  PR-0 `store_directory_equivalence` gate; doc-heading `Contains`/`PartOf` edges;
  `make install-hooks` + `install.sh` pre-commit prompt; MCP golden-path CI step.
- **AsciiDoc indexing hygiene** (2026-07-01) — preprocessor moved to `aden-parse`
  (`asciidoc_preprocess.rs`) and wired into the active gen path (`include::`,
  `ifdef`/`ifndef`, `leveloffset`, tagged includes). Shared-attribute shallow
  scan, `[#id]` block anchors, file-level `xref:` refs, and `[[id]]`+heading
  dedup land in extraction. Fragment-only glossaries (`[[id]]Term::` on every
  line, Hugo frontmatter) now emit `aden://term/` nodes and `DefinesTerm` edges.
  `check` strips monospace/passthrough spans before path-link scanning so
  illustrative `` `xref:file.adoc#frag` `` examples do not false-flag.
  `GEN_LOGIC_VERSION` bumped **4 → 5** (one-time regen required).
- **Dual-substrate retrieval levers, opt-in** (2026-06-19): `search`/`ask` can route by
  detected text, using a corpus-derived PPMI rerank for code and grounded OEWN synonym
  expansion for prose. Auto-gating remains off by default after follow-up testing found
  regressions on external repositories; enable it with `ADEN_LEXICON_ON`, disable it with
  `ADEN_LEXICON_OFF`, or force a single lever with `ADEN_LEXICON_EXPAND` /
  `ADEN_PPMI_RERANK`. Both levers are grounded and corpus-gated, so they no-op where they
  would not help. ConceptNet is excluded (CC-BY-SA). The MCP server
  inherits the levers via the CLI subprocess. See `docs/retrieval-levers.adoc`.
- **Query-aware assembly + MMR context selection** (2026-06-16) — `ask` now
  spends its token budget on *distinct, query-relevant* context. The assembly
  frontier is ordered by query relevance (the hybrid BM25+dense scores that
  already route the seed), and near-duplicate neighbors are pruned via MMR
  (lexical token-Jaccard, τ=0.8) before they consume budget — freeing it for
  diverse context. Both are deterministic (no per-query LLM), preserving aden's
  model-invariance. Motivated by a cross-corpus measurement: the 4096 default
  captures only ~25% of a richly-connected symbol's neighborhood (90% recall
  knee >8192), so *selection beats a bigger budget*; an MMR headroom probe found
  τ=0.8 reshapes 42–100% of rich hubs. Also lands the
  `aden-graph::personalized_pagerank` (PPR) primitive — available but not yet
  wired into `ask`, held pending a multi-hop assembly eval — and `#[ignore]d`
  measurement harnesses (`budget_sweep`, `assembly_ab`, `mmr_headroom`).
- **Viewer 3D: galaxies, bubble enclosures & grade punch** (2026-06-10) —
  group-gravity now works in all three axes, condensing each module into its
  own colored star cluster; each cluster is wrapped in a *bubble enclosure*
  (`e`) — a translucent, faintly-breathing membrane sphere sized to its
  members (cloned from live meshes, raycast-transparent so it never steals a
  click), recomputed as the layout drifts. Every orb gains an *aura*: a
  cloned, enlarged, translucent shell glowing in its own color that follows
  silhouette and breathing. The aurora/OLED grade was mixed too dark in 3D —
  link opacity 0.28→0.5 and ambient dim 0.42→0.6 (trails 0.85) so the wisps
  actually shimmer. The letterbox tour bars are REMOVED (full-frame tours;
  the resize wasn't worth the cinema).
- **Viewer 3D: never-lost guardrails + living matter** (2026-06-10) —
  *Guardrails*: the layout's bounding sphere (recomputed as physics cools)
  now clamps max zoom-out, the orbit pivot glides back inside the graph when
  a pan releases outside it, and an off-screen watchdog re-fits after ~2s of
  the graph being out of frame or behind the camera ("recentred — you
  drifted off the graph") — you can wander, you can't stay lost. *Living
  matter*: the sealed bundle hides THREE, but live scene objects don't —
  node materials gain emissive self-glow (orbs are lit from within on the
  true-black field), silhouettes are sculpted per kind by mutating mesh
  scales (docs flatten into tablets, Terms stretch into crystals, code stays
  spherical — matching the 2D shape grammar), scene lighting is rebalanced
  for more modelling, and the focused orb breathes (slow 6% swell, restored
  on blur, off under reduced motion).
- **Viewer: verbosity presets, OLED grade & aurora wisps** (2026-06-10) —
  *Verbosity presets (`v`, persisted per browser)*: one key cycles three ways
  of working — `focus` (still and quiet: no autopilot/streams/idle spin/flyby
  cards, minimal render in 2D), `map` (calm structure: envelopes + cards,
  nothing moves on its own — 2D default), `live` (the show: streams, idle
  orbit, auto-tour on open — 3D default). The 3D opening auto-tour now only
  fires in `live`. *OLED grade*: true-black backgrounds in both views (the
  void disappears on OLED; every photon is data) with the palette pushed to
  maximum chroma. *Aurora wisps*: links curve gently (2D 0.18 / 3D 0.25) and
  their ambient color is the blended hue of their two endpoints, so
  connection fields shimmer in gradients across regions instead of reading
  as straight gray wires; the edge-TYPE color still appears on attended
  links where it's information. *Fix*: letterbox bars no longer swallow the
  top chrome — header, search, status pill and hint ride the bars in and
  out with the same easing.
- **Viewer: flyby code cards + the cosmos grade** (2026-06-10) — the
  "stay in touch with the code" layer. *Flyby cards (3D)*: the exporter now
  embeds each node's real first lines (read from its stored span at export
  time; first sentence for docs/terms; capped at 1,500 nodes so kernel-scale
  exports stay lean), and a glass card floats beside whatever orb the camera
  is attending to — focus, list preview, every hop of a travel ride, every
  tour stop — showing the actual code as you pass. *Color grade*: dimming is
  now hue-preserving (colors darken, never gray out) and 3D links carry
  their source module's color — the web reads as colored circuitry; trails
  brighten in the same hue. *Cosmos*: a twinkling CSS starfield sits behind
  both views (3D renderer clears transparent), and in 2D every module gets a
  slowly-breathing nebula field behind its cluster that flares when a stream
  enters it. *Tour cinema*: letterbox bars during tours; travel rides gained
  a speed ramp (accelerate through the middle hops), alternating subtle
  dutch roll, and a decaying landing impulse on arrival. All motion remains
  off under `prefers-reduced-motion`.
- **Viewer: envelopes, streams & cinematic camera** (2026-06-10) — the
  containment + motion layer. *Module envelopes (2D, `e`)*: a group-gravity
  force pulls each module's symbols into a coherent cluster and a soft
  smoothed-hull membrane is drawn around it, labelled with the module name and
  aggregate mass ("aden-cli · 12.4k loc") — the "big idea" orb whose size
  EMERGES from its contents instead of being styled. *Ambient streams (both,
  `b` in 3D)*: signals walk 3–6 hop paths emitting particles; every crossed
  link joins a slow-fading trail (long-standing connections) and arrival
  occasionally triggers a section pulse — a synchronized burst across that
  module's internal links (2D: the envelope itself glows). *Cinematic camera
  (3D)*: all programmatic moves route through one tween-aware core; between
  moves a slight off-axis drift (three slow sines, amplitude scaled to camera
  distance) makes every shot breathe; the neighbour-list glance cam stands
  behind your current node looking down the synapse at whatever each
  connection points at, and search-travel is now a mach-speed chase cam that
  barrels hop-by-hop down the shortest path, strobing each crossed synapse,
  with only the destination getting the full focus treatment. Everything
  yields instantly to drag/click/search and stays still under
  `prefers-reduced-motion`.
- **Viewer: living-graph pass** (2026-06-10) — the eye-candy-with-purpose
  layer, both dimensions. *Content-mass sizing*: orbs scale with what's
  actually inside — real lines of code per symbol (`loc`, from stored spans),
  word counts for docs/terms (`words`), symbol counts for community spheres,
  connectivity only as fallback; mass shows in tooltips and panels. *Vivid
  generative palette*: golden-angle hue stepping replaces the fixed pastel
  set — maximally distinct, saturated colors for any number of groups.
  *Neighbour-walk strobe*: scrolling/arrow-walking the connection list keeps
  your current node anchored, expands the hovered neighbour's own ring, and
  fires a particle volley along the connecting edge — the correlation is
  drawn, not implied. 3D additions: *tour mode* (`t`, and auto after the
  opening full-graph sweep) — an ambient autopilot that wanders connections,
  leaps to new areas by pulling back first, dwells a random beat, and keeps
  peripheral synapses firing around you; any drag/click/search snaps control
  back instantly. *Thought-travel*: with a node focused, picking a search
  result hops the camera along the SHORTEST PATH edge-by-edge with synapse
  strobes — you watch how two thoughts connect instead of teleporting.
  Ember-drift particles run only on attended links; everything respects
  `prefers-reduced-motion` (no autopilot, no particles, jump cuts).
- **`aden view --3d` — the orbital view** (2026-06-10) — a slow-rotating 3D
  spatial picture of the project (vendored `3d-force-graph` v1.80.0, MIT,
  bundles three.js; pinned + sha256'd like the 2D library; fully offline).
  Deliberately split-purpose: 3D is for orientation and wonder (orbit, focus
  glide, keyboard walk), 2D stays the analytical view (lenses, replay,
  filters); `--3d --replay` is rejected with that explanation. Auto-rotation
  pauses the moment you drag, never starts under `prefers-reduced-motion`.
- **Viewer: pivot lenses + salience-first rendering** (2026-06-10) — the
  blast/reach/connectivity buttons no longer rebuild the graph (which
  restarted the force simulation at full energy — the "aggressive bounce");
  they are now a pure FILTER over the current view: every node keeps its
  position, the camera glides to the surviving subset, a dismissible pill
  (top centre, ✕/Esc) names the active lens, and the depth slider dials it
  live. New keys: `x`/`r`/`c` apply the lenses to the focused node, `m`
  toggles minimal render (no glow/pulse painting — the cheap clean mode),
  Esc escalates one layer per press (help → menu → lens → focus). Rendering
  now follows attention the way recall does — you don't see every connection
  your brain makes, only the ones about what you're attending to: ambient
  links are quiet (and structural/advisory types Contains/PartOf/
  AssociatedWith/Mentions start off in views >150 nodes; chips re-enable),
  while a hovered/focused node always reveals its FULL edge set regardless of
  filters; arrows and labels appear only on the focused neighborhood.
  Physics calmed globally (pre-settled warmup, heavier damping) so nothing
  explodes on load; stray background clicks no longer yank the camera
  (double-click/`f` re-fits); `prefers-reduced-motion` disables pulse/spin
  animation and makes camera moves jump cuts; always-on chrome trimmed (kind
  legend lives in the `?` overlay, controls dim until hovered).
- **Guided installer walkthrough** (2026-06-10) — `install.sh` rewritten around
  three principles: every step states what it changes, where, and why before
  acting; every edit to a user-owned file (shell profile, MCP configs,
  AGENTS.md) asks first — the old script appended to the shell profile
  unprompted; and the end-state is undoable, with a per-item undo line in the
  final summary plus a guided `--uninstall` mode (which unregisters MCP before
  removing the binary it needs). New coverage: MCP registration is now part of
  install (shows `aden mcp list`, registers detected platforms on confirm) and
  `--dense` offers the bge model fetch inline. Modes: interactive walkthrough
  (default), `--yes` (defaults, no prompts — but never guesses a repo for
  AGENTS.md), `--minimal` (binaries+PATH only), and non-TTY runs (curl/CI)
  perform only self-contained steps and print instructions for the rest.
  `INSTALL_DIR`/`PROJECT_ROOT`/`ADEN_DENSE` env overrides unchanged.
- **Wave 3 typed edges — `Supersedes`, `Justifies`, `AssociatedWith`** (2026-06-10)
  — the episodic layer: the graph starts recording *story* (what replaced what,
  why code exists, what changes together), not just structure. Same ADR-007
  emitter+consumer+eval policy, eval-first (`wave3_edges.rs`, 7 evals).
  `Supersedes`: a prose cross-reference on a line with supersede language becomes
  a directed NEW→OLD edge — both phrasings converge ("Superseded by <<new>>" in
  the old doc, "supersedes <<old>>" in the new one); parsers fill a
  `doc_supersedes` attribute (`by:`/`of:` direction prefix), resolution stays
  doc-side and format-neutral. `Justifies`: an ADR's unambiguous mention of a
  symbol co-emits ADR→code Justifies alongside Mentions (the
  Tests-alongside-Calls reclassification pattern) — "why is this here" becomes a
  one-hop traversal. `AssociatedWith`: module-level git co-change (last 1000
  non-merge commits, >20-file bulk commits skipped, ≥3 co-changes) emits
  bidirectional Hebbian association edges between file-level nodes (synthesized
  on demand, same pattern as `mod-*` hubs) — "what else usually changes with
  this" now answers the forgotten-file class of review miss; deliberately NOT in
  `impact_edge_types` (advisory association must never inflate a blast radius).
  Census on aden's own repo: AssociatedWith 284, Justifies 53, Supersedes 5
  (including the real ADR-003↔ADR-005 supersession) — live edge types 12 → 15.
  `GEN_LOGIC_VERSION` 3 → 4.
- **`aden viz/view --scope <subdir>` + `--resolution γ`** (2026-06-10) — the
  kernel-scale escape hatches. `--scope net/` restricts slices and community
  detection to the subtree's SUBGRAPH (detection runs on the scoped graph, not
  post-filtered whole-project clusters); an unmatched scope is an error, not an
  empty diagram. `--resolution` exposes the Louvain γ that already threaded
  through `detect_communities` (higher = finer clusters; 2.0–5.0 useful on very
  large graphs). Declared on the MCP `viz` tool (flag-parity test enforced).
- **Directory-based module naming for manifest-less languages** (2026-06-10) —
  `infer_project_name` gains layered fallbacks: language manifest (unchanged) →
  top-level directory under the VCS root (`mm/page_alloc.c` → `mm`,
  `net/core/sock.c` → `net`) → the file's own directory → `unknown`. Fixes the
  Linux-kernel failure where every one of 1.19M anchors collapsed into a single
  `aden://module/unknown/…` group, making community labels and module colors
  meaningless for C/Makefile trees.
- **ADR node typing for flat layouts** — `detect_node_type` now recognizes
  `docs/adr-001.adoc`-style file stems (and `.md` ADRs), not just `/adr/`
  directories; `validate_typed_edges` no longer classifies the decision edges
  (`Justifies`/`Supersedes`/`Amends`/`Verifies`) as code edges forbidden to ADR
  nodes — they are exactly what ADR nodes exist to emit.
- **Term nodes + `DefinesTerm` edges** (2026-06-10) — glossaries become graph
  citizens, completing Wave 2. Glossary entries (AsciiDoc `Name:: def` description
  lists — including the `[[anchor]]Name::` multi-line idiom — and Markdown
  `- **Term**: def` bullets) become `aden://term/<project>/<slug>` nodes
  (`NodeType::Term`) with section→term `DefinesTerm` edges. Gated to
  glossary-titled sections/documents so ordinary description lists stay prose. A
  term's definition links to the code it names through the existing
  unambiguous-only Mentions channel. Census: 14 Term nodes on aden's own repo —
  12 live edge types; `ask "what is reciprocal rank fusion"` on the research KB
  returns the glossary definition verbatim.
- **Wave 2 typed edges — `Mentions`, `Demonstrates`** (2026-06-10) — two new live
  edge types under the same ADR-007 emitter+consumer+eval policy. `Mentions`:
  unmarked prose that names a symbol in backticks gets a doc→code edge, deliberately
  weaker than `Documents` so intentional contracts stay undiluted; extraction is
  per-format (markdown + asciidoc fill a `doc_mentions` attribute, fence-aware like
  `doc_refs`), resolution is format-neutral and links only names ≥4 chars resolving
  to exactly ONE code anchor. `Demonstrates`: a doc code listing that references a
  symbol links listing→code, turning `code_block_*` anchors from orphan noise into
  "show me a working example of X" answers — a new language-neutral call-token scan
  feeds the existing `symbol_references` attribute. Consumers: `ask` traverses both
  (Demonstrates on usage/explain intents; a symbol's demonstrating listings fold
  into assembly alongside its callers), `query --edge-type mentions|demonstrates`.
  Census on aden's own repo: Mentions 172, Demonstrates 12 — live edge types 9 → 11.
  Term nodes + `DefinesTerm` (the glossary half of the roadmap item) are deferred.
- **`aden viz --mode reach`** (2026-06-10) — the outgoing dependencies view (what
  the anchor relies on), matching `query --impact` semantics, split out of the old
  mislabeled `blast` (see Fixed).
- **`aden view --editor auto`** (2026-06-10, new default) — "open in editor" links
  now probe PATH for code/codium/cursor/zed/idea and emit a URI scheme that actually
  has a handler on the machine. The hardcoded `vscode://` default went nowhere on
  VSCodium/Cursor/Zed-only machines (the OS silently drops a click on an
  unregistered scheme). Explicit `--editor` values are unchanged.
- **Wave 1 typed edges — `Tests`, `Implements`, `Mutates`** — three new live edge
  types (each requires an emitter, a consumer, and an eval gate before activation —
  the ADR-007 policy applied). Census on aden's own repo: Tests 138, Implements 75,
  Mutates 16, deterministic across regens. `impact-diff` gains an always-on
  `affected_tests` section (`--json affected_tests` array): test-source anchors with
  `Tests` edges into the touched symbols or their blast radius, so you see which test
  files cover the changed code before you push. `Implements` blast radius now reaches
  implementor methods — previously a trait's blast radius was silently truncated at
  the trait level without descending into its `impl` blocks.
- **Prose graph references — `RelatesTo` edges (ADR-006)** — cross-document
  `<<anchor>>`, `xref:file#fragment`, and markdown `[text](#heading)` references
  become bidirectional `RelatesTo` edges on `gen`. The design makes prose a
  first-class graph citizen: edges derived from refs the author explicitly wrote, not
  inferred mentions — so check's false-positive rate on real docs drops to zero. On
  the aden docs repo itself, this went from 58 unresolved refs → 0. `query --backlinks`
  now reaches prose nodes; `GEN_LOGIC_VERSION` bumped to 3 so mtime-skipped docs
  re-emit their refs on upgrade.
- **`aden ask --explain`** — routing transparency flag: prints the top anchor
  candidates with scores and token patterns, the tiebreak decision, intent
  classification, overview signal, and any fallback swap. Useful for diagnosing
  why a question routes where it does and for writing eval harness assertions.
- **`ask` conceptual routing** — broad questions ("What is Aden?", philosophy,
  architecture, getting started) now route to curated prose/entry-doc anchors via
  `RelatesTo`/`Documents` in-degree rather than implementation symbols. Root causes
  were AnchorPattern collapsing every `#`-anchor to `Symbol`, a token-split on
  non-alphanumerics fragmenting multi-word doc anchors, and a bare-token fallback
  hijacking correctly-chosen doc anchors to hubs. Golden-set accuracy 5/10 → 10/10;
  byte-identical output on the three narrow-scoped controls.
- **`ask` density/immediacy** — `ask` was routing correctly but assembling almost
  nothing: a 4115-token budget could return 22 tokens (0.5% density). Three-layer fix:
  (F1) render fixes — signature tables get a fallback name, leading docstrings and
  signature tables are exempt from intent block-filters, callee tables capped at 12
  so hubs don't burn budget on scaffolding; (F2) budget-aware source-span hydration
  packs included nodes with their actual source lines when budget allows (source hash
  verified; stale store → a note, never stale source), callers fold in as a depth-1
  frontier; (F3) three-rung escalation ladder for underfull anchors (re-render without
  intent filter → fold callers → depth +1) fires *before* community broadening, which
  now ranks members by BM25 query-relevance instead of degree. Eval gates: mean
  density ≥ 0.50, per-query floor ≥ 0.15, immediacy ≥ 12/15, budget-honesty 15/15,
  anchor-hit ≥ 12/15.
- **MCP ↔ CLI parity** — `viz` tool added to MCP surface; reverse parity tests
  ensure every CLI capability has an MCP counterpart and vice versa, so the two
  surfaces can't silently diverge.
- **ADR-005** (`docs/adr-005-footprint-opt-in-tracking.adoc`) — accepted via PR #18.
  Decides: only `.aden/` at the project root (folds `.agent/`, `.adenignore`);
  `.aden/config.toml` as the single config file; opt-in tracking (`git.track = false`
  by default, via a generated `.aden/.gitignore` that never edits the repo-root
  `.gitignore`). Resolves the ADR-003/AGENTS.md contradiction: "`.aden/` is ignored"
  is now the default truth; "intent travels with the repo" is the opt-in. Implementation
  unblocked by acceptance.
- **ADR-006** (`docs/adr-006-prose-graph-references.adoc`) — design record for
  prose as a first-class graph citizen (the RelatesTo edge work above).
- **ADR-007** (`docs/adr-007-typed-edge-model.adoc`) — typed-edge activation
  policy: an edge type is real only when it has an emitter, a consumer, and an eval
  gate. Documents the wave-1 activation and the blast-radius = transitive-dependents
  decision.

### Changed
- **Impact/intent filters no longer name emitter-less edge types** (2026-06-10) —
  `Constrains` and `Invokes` were removed from `impact_edge_types` and every ask
  intent edge set (ADR-007 §1: a filter naming a type with zero live edges filters
  nothing while reading like coverage). Behaviorally a no-op today; the enum
  variants and `--edge-type` parser entries remain, to be re-added to filters WITH
  an emitter. `query --impact` and `understand` now use the one shared set —
  `understand`'s local copy had silently drifted (missing `Implements`/`Mutates`,
  truncating its impact view at trait boundaries `query --impact` crossed).
- **`extract_code_references` deduplicated** (2026-06-10) — the markdown and
  asciidoc parsers each carried a byte-identical 116-line copy; now one shared
  implementation in `aden-parse::extractor`.

### Fixed
- **viz/view positional trap** (2026-06-10) — a directory path in the ANCHOR slot
  (`aden viz <path> --mode graph`, `aden view .`) now errors with guidance instead
  of silently visualizing the current working directory (the modes that ignore
  ANCHOR made the misplaced path invisible). Regression test included.
- **`viz --mode blast` traversed the wrong direction** (2026-06-10) — it claimed to
  mirror `impact-diff` but BFS'd outgoing edges, showing the anchor's *dependencies*
  under a *blast radius* label — the same inversion fixed in impact-diff (ADR-007
  §2), one surface over. `blast` now walks incoming impact edges (the dependents at
  risk if the anchor changes); rendered edges keep their stored caller→callee
  orientation in every mode. The impact edge SET is now defined once
  (`util::impact_edge_types`) and shared by impact-diff and viz so the two cannot
  drift again. Regression evals in `tests/viz_direction.rs`; `aden view`'s blast
  lens inherits the fix (it reuses the same slices).
- **Graph bridge silently dropped edges of unlisted types** (2026-06-10) — the
  store load path enumerated edge types from a local hand-written list, so edges of
  any newer type were written to the store but never loaded into the graph (Wave
  2's Mentions/Demonstrates surfaced this; it is exactly the drift class ADR-007 §1
  warns about). `EdgeType::ALL` is now the single canonical variant list and the
  bridge uses it.
- **`impact-diff` blast radius direction** — the blast radius was traversing
  *dependencies* (what the changed code calls out to) instead of *dependents* (what
  calls the changed code). This is a correctness bug in a shipped feature: "what
  breaks if I change this" is the reverse direction. Traversal now walks incoming
  edges via the impact-edge set, matching `query --impact` semantics.
- **`ask` honesty gate** — the ambiguous-match alternates loop appended separator
  (`"\n\n---\n\n"`) and header (`"// alternate (ambiguous match): …"`) overhead to
  the assembled body without charging those bytes against the effective budget, so
  multi-alternate responses could silently exceed `effective_budget` and fail the
  honesty check. Replaced the static `per_alt` slice with per-iteration remaining
  that pre-subtracts separator+header cost before each `assemble_seed` call; breaks
  early when fewer than 32 tokens remain.
- **`ask` test-anchor self-suppression** — `is_test_anchor` falsely fired on
  `#is_test_anchor` because the bare `"test_"` marker matched the symbol-name
  fragment. Narrowed to `"/test_"` (path-component form) so detection only fires on
  path segments (e.g. `/tests/`, `test_utils.py`), not symbol names after `#`.

### Legal
- **CLA v1.0** (`CLA.md`) — Contributor License Agreement adversarially reviewed
  (§5 covenant-not-condition confirmed). `CONTRIBUTING.md` and `LICENSE` aligned.

---

## [0.2.0] — 2026-06-09

The interactive graph + reproducible-retrieval release. New features, no breaking
CLI changes. Tag `v0.2.0` to trigger the release build (`release.yml`).

### Added
- **`aden viz`** — export a graph slice as a text diagram (Mermaid / Graphviz DOT /
  AsciiDoc / JSON). Modes: `blast`, `connectivity`, `communities`, and `graph` (the
  whole-graph view model: per-node `{anchor,label,group,community,kind,degree,file,line}`
  + every typed edge). `--full` emits the graph uncapped.
- **`aden view`** — interactive, **offline** browser graph (self-contained HTML, no
  CDN/network): community drill-down, full **git-history replay**, level-of-detail
  scaling, search, density/depth controls, edge-type filters, subsystem colouring,
  open-in-editor (`vscode://`-style), and a **synapse mode** (`b`) that animates the
  graph like a neural net. On by default (the `view` feature); disable with
  `--no-default-features`.
- **M6 benchmark infrastructure** — `scripts/gen_queries.py` (commit→single-file query
  authoring), `scripts/bench.py` (multi-corpus runner emitting a comparable JSON +
  markdown report), and a 5-repo / 5-language real-corpus eval (Go, Rust, C#, Python,
  TypeScript) showing **hybrid ≥ BM25 on every repo**.

### Changed
- **`EdgeType::Contains`** — split containment off `Documents`. `Documents` now means
  *only* prose→code; module/project containment is `Contains` (+ the `PartOf` inverse).
  Frees the code↔prose signal that was 2:1 buried under containment mirrors.
- `aden view --max` (replay history depth) defaults to `0` (entire history).
- Vendored `*.min.js` / `*.min.css` are no longer indexed (removed a synthetic
  `mod-unknown` mega-hub from the self-graph).

### Fixed
- **Reproducible retrieval** — `aden gen`/`search` are now deterministic run-to-run.
  Five root causes fixed: a wall-clock `:last-verified:` timestamp in the indexed
  text, two `HashMap`-iteration orders (`collect_store_entries`, `ingest` dedup), the
  parallel store-write anchor-collision race, and `emit_document` attribute order.
- `detect_communities` determinism (canonical node order before Louvain).
- **`aden view` density slider during replay** — the `idVisible()` reveal gate was
  short-circuiting the density filter in `growMode`; density now composes with the
  reveal gate so the slider is live during replay (bypassed only at 100%).
- **`aden view` panel pointer-event leak** — clicking or hovering the side panel was
  selecting nodes beneath it. `#panel` now has `z-index 8`; an `overUI` flag
  (set on `pointerenter`/`leave` of panel, controls, search, replay bar, filter,
  and action buttons) guards all `onNodeHover`/`onClick` paths.

### Security
- `aden view` hardened against `<script>` injection — target-codebase data inlined
  into the page is escaped (`</`→`<\/`) so a symbol/doc containing `</script>` cannot
  break out when viewing an untrusted repo.
- `mcp serve --http` no longer advertises POST endpoints it doesn't implement; it is a
  health/discovery server, with tool access over the supported stdio transport.

### Legal
- Reproduced the full **force-graph MIT** copyright + permission notice in `NOTICE.md`
  (the bundle is vendored into the binary). Added source-repo license attribution for
  the benchmark corpus.

---

_Earlier history (hybrid retrieval, community detection, `impact-diff`, the eval
harness, parser upgrades) predates this changelog — see `~/Projects/aden-devlog`._
