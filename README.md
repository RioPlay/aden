# Aden: A Dense Referential Context Compiler

**Make intelligence cheaper. Make understanding reusable. Make reasoning verifiable.**

Aden helps people and AI agents find the code, documentation and decisions that matter to a change. It builds a graph of their relationships so the next person can follow the evidence without repeating the investigation.

Our [engineering philosophy](docs/philosophy.adoc) starts with a question. What work can we safely avoid doing in the first place?
Protect user data and work first. Keep permissions narrow, dependencies few and expensive capabilities opt-in.

## The Problem

Large language models are capable of sophisticated reasoning, but they are constrained by a finite context window. When an AI agent is dropped into a codebase of 100,000+ lines, it faces the same problem a human faces: **information overload**. The agent does not know which 10 files out of 500 are relevant to the task at hand. It does not know that changing `Database::connect()` will break `QueueWorker::drain()`. It has no mental map of the system.

## What Aden Does

Aden compiles source code, documentation, notes, and plans into a **knowledge graph** where:

- Extracted symbols and anchored decisions become **nodes**
- Detected relationships such as calls and explicit references become **typed edges**
- You can ask questions like "what depends on this function?" or "what is the blast radius of changing this module?"

```
Source and documents → Knowledge graph → Evidence for people and agents
```

## Where Aden Fits

Start with the least work that answers the question.

| Question | Starting point |
|----------|----------------|
| What does this line say? | Open the file or use `aden read` without indexing. |
| Where does this text occur? | Use `rg` for literals or `aden grep` for enclosing symbols where available. |
| Who might depend on this function? | Resolve the symbol and inspect incoming `Calls` with `query --backlinks`. |
| What should a collaborator read? | Use `asm` to select connected evidence within a budget. |

A current graph can still miss a caller or confuse two names. Check the binding
in source and use language tools and tests before a consequential change.

## Quick Start

Download the prebuilt archive for your platform, verify its checksum, and
extract it. From the extracted directory, run `./install.sh` on macOS or Linux,
or `.\install.ps1` in Windows PowerShell. The installer prints the destination
and leaves `PATH` as it is. To verify the copy you just installed, run
`--version` using its full path. Put that directory on `PATH` before running
the examples by command name.
See [GitHub Releases](https://github.com/RioPlay/aden/releases) and
[Releasing and prebuilt binaries](docs/releasing.adoc).

Create a scratch repository to see what would be affected by changing a function.

```sh
mkdir aden-demo
cd aden-demo
git init
```

Save this code as `orders.py` in that directory.

```python
def normalize_total(total):
    return max(0, total)

def checkout(total):
    return normalize_total(total)
```

Run the four commands in order. With automatic refresh enabled, the first
builds the graph.

```sh
aden tree --human --symbols .
aden grep --human normalize_total
aden understand --human normalize_total
aden query --human --backlinks normalize_total --edge-type Calls --depth 1
```

The tree lists `normalize_total` on lines 1–2 and `checkout` on lines 4–5.
Search finds the definition and the call on line 5. `understand` shows the
definition, source, and relationships together. The last command shows
`orders.py: checkout` under `Used by / potentially affected (incoming)`.

Use `--backlinks` when you’re planning a change to a symbol. For an existing
unstaged diff to tracked files, use `aden impact-diff --human` from the
repository root. To try diff analysis in this scratch project, stage
`orders.py` with `git add orders.py` and run `aden impact-diff --staged --human`.
Both functions appear as touched. `query --dependencies` (also available
as `--impact`) follows outgoing dependencies.

Graph commands refresh the per-user index as needed. A read can return a
lagging snapshot while a refresh runs. Use `--require-fresh` when you need a
current graph or an explicit failure. See [Getting Started](docs/getting-started.adoc).

### Optional setup

To expose the navigation tools to an AI client, see the
[AI Integration Guide](docs/ai-integration.adoc).

Contributors building from Aden’s checkout need Rust 1.90 or newer. Run
`./install.sh` on macOS or Linux or `.\install.ps1` in Windows PowerShell.
The Windows source installer uses `-Force` to replace existing binaries and
`-Uninstall` to remove them.

Both source installers stage and smoke-check the `aden`/`aden-mcp` pair before
replacement and restore the previous pair if installation fails. Set
`ADEN_INSTALL_DIR` (or pass `-InstallDir` on PowerShell) for a custom location.

## Hybrid (dense) search — optional

By default `search` and `ask` use BM25 lexical ranking. The optional `dense`
feature fuses **local semantic embeddings** with BM25 via Reciprocal Rank Fusion.
Embedding retrieval runs offline after the model is installed.

```bash
# Download the embedding model into ~/.cache/aden-models (about 127 MB).
scripts/fetch-bge-model.sh

# Build aden with hybrid search enabled
cargo build -p aden-cli --features dense
```

For offline setup, set `ADEN_BGE_MODEL_DIR` to a directory containing
`model.onnx` and `tokenizer.json` from BAAI/bge-small-en-v1.5. The
[Getting Started guide](docs/getting-started.adoc) includes a Cargo-based
setup for Windows PowerShell.

### Dual-substrate levers (opt-in)

Two retrieval levers route by what the text is: a corpus-derived **PPMI rerank** for
code (MRR 0.216 → 0.289) and grounded **OEWN synonym expansion** for prose (R@1
1/42 → 41/42; end-to-end 0/15 → 15/15). Auto-gating is **off by default** (net-neutral to
negative on natural multi-word queries over external repos); opt in with `ADEN_LEXICON_ON`
(routed by query shape + corpus substrate), or force a single lever with `ADEN_LEXICON_EXPAND` /
`ADEN_PPMI_RERANK`. Once opted in, `ADEN_LEXICON_OFF` force-disables. Grounded and corpus-gated,
so it no-ops where it would not help. See [`docs/retrieval-levers.adoc`](docs/retrieval-levers.adoc).

## Core Commands

CLI reads are JSON-first because Aden is primarily consumed by agents and LLM
tooling. Use `--human` when you want clean terminal prose or tables; the legacy
`--json` flag remains accepted for compatibility.

```bash
aden read README.md --start-line 1 --end-line 5 --human
aden ask "How does authentication work?"          # versioned JSON envelope
aden ask --human "How does authentication work?"  # clean context for a person
```

| Command | Purpose |
|---------|---------|
| `aden read` | Read a known file and line range directly, without building an index |
| `aden tree --symbols` | Bounded symbol and line-range map; scope to a subtree when truncated |
| `aden grep` | Text matches with enclosing symbols where available |
| `aden locate` | Resolve names to canonical anchors and source ranges |
| `aden understand` | Definition, incoming references, outgoing dependencies, and bounded context |
| `aden ask` | Heuristic context retrieval for one bounded question |
| `aden query` | Explicit backlinks, impact, and graph traversal |
| `aden asm` | Bounded context around a unique symbol name or canonical anchor |
| `aden impact-diff` | Map a Git diff to touched symbols and incoming dependents |

`aden --help` shows this focused product surface. Existing setup, governance,
visualization, and generic wrapper commands remain available through the
categorized `aden commands` compatibility catalog. Prefer native project test,
lint, audit, and CI tools.

## Why AsciiDoc?

- **Human-readable** — open any `.adoc` file and understand it
- **Machine-parseable** — regular grammar, no complex toolchains
- **Version-control-friendly** — diffs cleanly in Git
- **Referential by default** — the `<<anchor>>` syntax builds the graph naturally

## Supported Languages

`aden gen` discovers eligible files by project scope and language support.
It can index Markdown and AsciiDoc alongside code. Coverage depends on
project exclusions, file types, and the grammars in the build.

- **Deep extraction** (call graph, signatures, doc comments): Rust, Python, Go,
  TypeScript/JavaScript, Java, C#, C, Ruby, PHP, Kotlin.
- **Generic extraction** (symbols and structure) requires a mapped extension
  and an available grammar. The default build bundles a selected set. See
  the [language coverage guide](docs/user-guide.adoc#language-coverage).

Bundled grammars work offline. Default builds omit the optional runtime
grammar downloader.

## Performance

Early self-run benchmarks measured 0.915 micro-F1 on a hand-authored 79-edge
fixture and 10.8× less estimated context on eight Aden repository questions
against a baseline that opened up to five whole files. Hybrid retrieval
improved recall at rank 20 on all seven measured corpora. At rank one it
improved four and tied three. See the [benchmark methods](docs/benchmarks.adoc)
and [companion workflow validation](docs/roadmap-validation.adoc) for the
workloads and remaining gaps.

## Documentation

- [Getting Started](docs/getting-started.adoc) — 10-minute intro
- [CLI Reference](docs/commands.adoc) — Command syntax, output, and exit behavior
- [Philosophy](docs/philosophy.adoc) — Why Aden exists and what it solves
- [Architecture](docs/architecture.adoc) — Technical deep-dive
- [AI Integration](docs/ai-integration.adoc) — Using Aden with AI agents
- [User Guide](docs/user-guide.adoc) — Daily workflow reference

## Acknowledgments

Aden's entire premise — that documentation can be a **plain-text, regular,
referential, scriptable language** rather than prose locked in a binary format —
rests on the people who invented and stewarded AsciiDoc:

- **Stuart Rackham**, who created AsciiDoc in 2002. The original insight — that a
  document could be readable text with a regular grammar, cross-references
  (`<<anchor>>`), includes, attributes, and conditionals — is exactly what lets
  Aden treat docs as a queryable graph instead of opaque files. That idea is
  load-bearing for this whole project.
- **Dan Allen** and the **Asciidoctor** project (with the **AsciiDoc Working
  Group** at the Eclipse Foundation), who carried AsciiDoc forward into a
  maintained processor and a real language specification.

Aden also stands on the shoulders of the wider open-source Rust ecosystem and
the **many authors, maintainers, and contributors** behind the projects it
builds on. Several are load-bearing:

*Parsing & search*

- **Max Brunsfeld**, the **tree-sitter** project, and the numerous per-language
  grammar authors (bundled via `tree-sitter-language-pack`) whose work makes
  symbol and call extraction possible across 300+ languages.
- **Andrew Gallant (BurntSushi)** and contributors — the `regex` (with
  `aho-corasick`/`memchr`) and `walkdir` crates behind Aden's structure-aware
  `grep`, lint, and file discovery.

*Storage, graph & data*

- **SQLite** (via `rusqlite`, WAL-mode graph storage) and `lz4_flex`
  (blob compression), **petgraph** (graph data structures), and the **serde**
  community (**David Tolnay** and contributors) — with `postcard`,
  `serde_json`, `serde_yaml`, `toml`, `blake3`, `fnv`, and `uuid`.

*CLI, async & protocol*

- the **clap**, **rayon**, **Tokio**, and **tower-lsp** teams; **ctrlc**,
  **notify**, **ureq**, **dirs**, **chrono**; **anyhow**/**thiserror**
  (David Tolnay and contributors); and **rmcp** — the Model Context Protocol
  SDK from **Anthropic** and the MCP community.

These names are illustrative, not exhaustive, and many of these projects have
multiple owners. The **complete and authoritative attribution for every one of
Aden's 350+ direct and transitive dependencies — each with its license — lives
in `NOTICE.md`** (regenerate with `aden licenses`). If you maintain a project
Aden depends on and feel under-credited, that is an oversight we want to
correct — please open an issue and we will fix it.

### Third-party reference material

The `research/` tree contains documentation that Aden *parses and queries*, not
code it compiles or links — e.g. a secure-coding knowledge base summarizing
OWASP and MITRE CWE guidance. This material is under its own third-party
licenses: OWASP material under CC BY-SA 4.0 and CC BY 3.0; MITRE CWE content
under the MITRE CWE Terms of Use (a separate, non-Creative-Commons instrument).
Content is kept segregated from Aden's AGPL-3.0 source and never embedded in
any binary. Full citations, required notices, and trademark/non-endorsement
statements are in `research/secure-coding/SOURCES.md` and `research/README.md`.
"OWASP" is a trademark of the OWASP Foundation; "CWE" is a trademark of MITRE
Corporation. Their use here is nominative and implies no affiliation or
endorsement by the OWASP Foundation or MITRE Corporation.

## The Name

**A Dense Referential Context Compiler** — Every token is load-bearing. Every edge is typed. Every anchor resolves.

---

*Aden is designed for the future of software development: hybrid teams of humans and AI agents working together.*
