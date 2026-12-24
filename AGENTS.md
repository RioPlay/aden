# Agent Manifest: Aden

> **For AI agents** (Claude, Codex, Cursor, OpenCode, etc.) working on this repository.
> Use the **aden MCP tools** to understand and navigate the code — not raw
> `grep`/`find`/`cat`-walking. When an Aden text hit includes an enclosing symbol,
> use the returned canonical anchor to follow it into the graph.

## Graph freshness (shell and MCP)

Graph lookups can start a refresh when the working tree changes. Use
`read` for file bytes without indexing. Shell and MCP both report graph
freshness in their receipts.

**Freshness contract:** Explore tools may answer from the last snapshot while a refresh
runs and label `freshness` / `index_stale` in JSON. Blast-radius tools (`understand`,
`impact-diff`) wait briefly for an in-flight refresh. Silent gen never queues behind a
writer for minutes — it fail-opens so agents are not frozen. Escape hatch:
`ADEN_SKIP_AUTO_GEN=1` disables lookup-triggered refreshes. Explicit
`gen` still updates the index. See `docs/ai-integration.adoc`.

**Workspace:** Aden MCP uses the client's roots or workspace environment.
If the workspace has several candidate repositories, pass the intended
repository as the tool's `path` argument.

**Concurrent reads:** `gen` publishes `graph.snapshot` (ADR-011) so multiple readers
load the snapshot instead of opening the live SQLite store. Writers single-flight on `store.lock`;
`aden status` shows the active holder and snapshot path.

> **Subagents:** MCP instructions are not inherited automatically — tell spawned agents
> to use aden tools first; they do **not** need a separate freshness protocol.

## Which tool, when

| Goal | Tool |
| --- | --- |
| Read a known file and line range | `read <file> --start-line <n> --end-line <n>` |
| Text search with enclosing symbols where available | `grep "pattern"` |
| Route a bounded question heuristically | `ask "how does X work?"` |
| Keyword retrieval of relevant context | `search "keywords"` |
| Resolve a definition | `locate --symbol <name>` |
| Find direct callers | `query --backlinks <name-or-anchor> --edge-type Calls --depth 1` |
| Assemble token-budgeted context around a unique name or anchor | `asm --from <name-or-anchor>` |
| Blast radius — what references this (before a refactor) | `query --backlinks <name-or-anchor>` |
| Outgoing dependencies | `query --impact <name-or-anchor>` |
| Walk the graph N hops | `query --from <name-or-anchor> --depth 2` |

**Canonical flow:** use `read` for a known source range; use `understand`, `asm`
or `query` for a known unique symbol; use `grep`/`locate` for discovery or disambiguation.
Exact anchors remain available for precision, and ambiguous names return candidates.

Group independent questions that share a revision and access scope. On an
existing authorized MCP connection, batch known ranges with `read` and
`ranges` (up to 16). Check each result for clipping and coverage. Reuse
verified excerpts only while still visible and current. After edits, refresh
affected evidence. Use fresh context for unrelated work or changed access.

`ask` is optional heuristic routing. MCP callers must enable Standard or Full;
Essential excludes it. This surface rule also applies to older generated guidance
below. Verify source and routing separately when opting in.

## Validate, heal, test

- `check . --severity Forbid` — validate `<<anchor>>` refs (fails only on critical)
- `heal` — detect drift and resync contracts with the code
- `diagnose` — deterministic knowledge-graph diagnostics
- `lint .` — lint all languages
- `test .` — run tests
- `ready .` — fast pre-commit gate (gen + lint + check + heal drift + audit; aden-only, no external tools)
- `ci-check .` — full CI gate before push (adds external tools on top of `ready`)

## Conventions

- **Never hand-edit the knowledge graph** — rebuild with `gen`
- **Never commit `.aden/`** — build artifact, in `.gitignore`
- **Never ignore test failures**
- Plain `cargo build` / `cargo test` at the root cover every crate **except**
  `aden-lsp` (use `-p aden-lsp`). The root package only hosts `benches/` —
  run them with `cargo bench -p aden`.
- This repo uses **AsciiDoc** (`.adoc`): `[[anchors]]` precede titles, `<<anchor>>`
  cross-references must resolve. Run `check . --severity Forbid` after editing `.adoc`.

> Running aden from the shell instead of the MCP tools? Prefix each command with `aden`
> (e.g. `aden grep "pattern"`). `path` defaults to the project directory.

<!-- BEGIN aden:guidance (managed by `aden init` — edit outside this block) -->
## Using aden

Choose the smallest retrieval that supplies the evidence you need. Use `read`
for a known file/range, `grep` for literal/regex discovery, and graph tools for
explicit symbols and relationships. Use native Git/build/test tools for history
and verification. Tell subagents which checkout and evidence scope to use.

**Graph reads auto-refresh.** Tools (`ask`, `search`, `grep`,
`locate`, `query`, `asm`) auto-reindex any file changed since the last run. You do
**not** need `gen` before a session or after your own edits — only after large
*external* changes (cloning, a big merge, generated code).
`read` observes file bytes without indexing and makes no graph-freshness claim.

| Goal | Tool |
| --- | --- |
| Known file and inclusive line range | `read <file> --start-line <n> --end-line <n>` |
| Structure-aware search (returns enclosing symbol = anchor) | `grep "pattern"` |
| Optional heuristic discovery when the target is unknown | `ask "how does X work?"` |
| Find a symbol's definition + call sites | `locate --symbol <name>` |
| Token-budgeted context around a unique symbol or anchor | `asm --from <name-or-anchor>` |
| Blast radius — what references this | `query --backlinks <name-or-anchor>` |
| Blast radius — downstream reach | `query --impact <name-or-anchor>` |

Unique natural symbol names work directly in `asm` and `query`. Exact anchors
remain available for repeated names; ambiguity returns sorted candidates and
Aden never guesses from fuzzy/substring suggestions.

**Flow:** retrieve known source with `read`; resolve explicit symbols with
`locate`, `understand`, `asm`, or `query`; use `grep` for discovery. `ask` is an
optional conceptual route: verify its selected anchors. Missing, clipped, or
incomplete results do not establish absence. Validate graph references with
`check . --severity Forbid`; resync drift with `heal`.

Over MCP, `ask` requires the Standard or Full surface. Essential excludes it;
use `grep`/`locate` for discovery and explicit source or graph tools for evidence.

See `.agent/aden-guide.adoc` for the full reference.
<!-- END aden:guidance -->
