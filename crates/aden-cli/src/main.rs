// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

mod commands;
mod indexer;
mod mcp;
mod read_trace;
mod read_worker;
mod time_util;
mod types;
mod util;

use crate::commands::complete::cmd_complete;
use crate::commands::query::AsmOptions;
use crate::util::find_project_root;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueHint};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "aden",
    version = env!("CARGO_PKG_VERSION"),
    // `--version` prints the source offer required by AGPL-3.0 §13: any
    // network-accessible instance (e.g. `aden mcp`) must offer its Corresponding
    // Source. `-V` still prints the bare version.
    long_version = concat!(
        env!("CARGO_PKG_VERSION"),
        "\nLicense: AGPL-3.0-or-later",
        "\nSource:  https://github.com/RioPlay/aden",
        "\nThis is free software with ABSOLUTELY NO WARRANTY. The Corresponding",
        "\nSource for any network-accessible instance is the repository above,",
        "\nas required by AGPL-3.0 section 13."
    ),
    about = "Aden — A Dense Referential Context Compiler",
    after_help = "Use `aden commands` to see optional compatibility and project-governance commands."
)]
struct Cli {
    #[arg(
        short = 'u',
        long,
        global = true,
        help = "Request all results where supported; source reads keep byte and file caps"
    )]
    unlimited: bool,
    #[arg(
        short,
        long,
        global = true,
        help = "Output JSON where supported (compatibility flag; JSON is the default)"
    )]
    json: bool,
    #[arg(
        long,
        global = true,
        conflicts_with = "json",
        help = "Render clean human-readable terminal output instead of JSON"
    )]
    human: bool,
    #[arg(short, long, global = true, help = "Verbose output")]
    verbose: bool,
    #[arg(
        long,
        global = true,
        help = "Require an authoritative current graph; wait briefly or fail actionably"
    )]
    require_fresh: bool,
    #[arg(
        short = 'p',
        long,
        global = true,
        value_name = "PATH",
        help = "Aden project path (overrides CWD for this run)"
    )]
    project: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Index a project without adding project files; legacy templates are opt-in
    #[command(hide = true)]
    Init {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        /// Scaffold the legacy .agent/.aden governance templates. Most projects
        /// do not need these; normal indexing and MCP use are zero-footprint.
        #[arg(long)]
        templates: bool,
        /// Also scaffold secure-coding reference stubs (CWE Top 25 + OWASP SCP
        /// index, with citations) into .agent/secure-coding-refs/
        #[arg(long)]
        with_secure_refs: bool,
        /// Seed a short, append-only aden usage block into the repo-root
        /// AGENTS.md so AI agents use aden by default (ADR-004). Idempotent;
        /// only ever touches its own marked block. Remove the block to opt out.
        #[arg(long)]
        agents_md: bool,
    },
    /// Seed/refresh the append-only aden usage block in a repo-root AGENTS.md,
    /// without the full `init` scaffolding (ADR-004). Idempotent; only ever
    /// touches its own marked block. Remove the block to opt out.
    #[command(hide = true)]
    AgentsMd {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Create a minimal language project; Aden state stays outside the project tree
    #[command(hide = true)]
    New {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long, value_name = "LANG", default_value = "rust")]
        lang: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Explain the focused core and list opt-in compatibility commands
    #[command(name = "commands")]
    Catalog,
    /// Author an intent overlay for a symbol: durable [human]/[agent] notes that
    /// survive `aden gen` and are delivered to readers (asm/ask).
    #[command(hide = true)]
    Overlay {
        #[arg(value_name = "ANCHOR", help = "Anchor or bare symbol name to annotate")]
        anchor: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Create a kickoff document for a new initiative (interactive or from a brief)
    #[command(hide = true)]
    Kickoff {
        #[arg(long, value_name = "NAME")]
        name: String,
        #[arg(long, help = "Interactive wizard mode")]
        interactive: bool,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Workflow engine: instantiate templates with substitutions and chain documents
    #[command(hide = true)]
    Workflow {
        #[arg(
            value_name = "TEMPLATE",
            help = "Template to instantiate: kickoff, design, spec, task, adr"
        )]
        template: String,
        #[arg(long, value_name = "FILE", help = "Source document to derive from")]
        from: Option<String>,
        #[arg(long, value_name = "FILE", help = "Output path")]
        out: Option<PathBuf>,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Recompile the whole project into the per-user project store (see `aden store
    /// path`) from scratch: clears the gen/graph caches first, then regenerates. The
    /// full-rebuild counterpart to the incremental `aden gen .` (not a transparent
    /// alias — it always re-stores all).
    #[command(hide = true)]
    Regen {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Compile source into the per-user project store (see `aden store path`). A
    /// directory indexes the whole project; a single file re-indexes just that file.
    /// Store-first: `gen` writes only to that store, never to the working tree.
    #[command(hide = true)]
    Gen {
        #[arg(value_name = "PATH", value_hint = ValueHint::AnyPath)]
        paths: Vec<PathBuf>,
        #[arg(
            short = 'a',
            long,
            help = "Compatibility flag; directory paths are auto-discovered by default"
        )]
        auto: bool,
        #[arg(short = 'q', long, help = "Suppress per-file output (summary only)")]
        quiet: bool,
        #[arg(
            short = 'P',
            long,
            help = "Dry-run: reconcile and write conflict proposals without changing the store"
        )]
        propose: bool,
        #[arg(
            short = 'f',
            long,
            help = "Bypass the merge gate and overwrite the store (may clobber [human]/[agent] overlay collisions)"
        )]
        force_regen: bool,
        /// Run an independently owned generation job and return its status.
        #[arg(long, conflicts_with_all = ["propose", "force_regen"])]
        background: bool,
    },
    /// Inspect or cancel independently running graph generation.
    Jobs {
        #[command(subcommand)]
        action: JobAction,
    },
    #[command(name = "__gen-worker", hide = true)]
    GenerationWorker {
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        job_id: String,
    },
    /// Verify all <<refs>> resolve to existing [[anchors]]
    #[command(hide = true)]
    Check {
        #[arg(
            value_name = "DIR",
            default_value = ".",
            num_args = 1..=8,
            value_hint = ValueHint::AnyPath
        )]
        paths: Vec<PathBuf>,
        #[arg(
            long,
            value_name = "SEVERITY",
            default_value = "Warn",
            help = "Minimum severity to fail: Suggest, Warn, Forbid"
        )]
        severity: String,
        #[arg(
            short = 'm',
            long,
            value_name = "N",
            help = "Cap issues in summary output (MCP default: 20)"
        )]
        max_issues: Option<usize>,
    },
    /// Complete incomplete contracts by filling in required documentation
    #[command(hide = true)]
    Complete {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::AnyPath)]
        path: PathBuf,
        #[arg(
            short = 'n',
            long,
            help = "Dry-run mode (don't actually complete)",
            default_value = "false"
        )]
        dry_run: bool,
        #[arg(
            short = 'M',
            long,
            value_name = "MODEL",
            help = "LLM model to use (e.g., ollama:llama3)"
        )]
        model: Option<String>,
    },
    /// Lint source files using fast, language-agnostic line-based heuristics
    #[command(hide = true)]
    Lint {
        #[arg(value_name = "PATH", default_value = ".", value_hint = ValueHint::AnyPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "SEVERITY",
            default_value = "Warn",
            help = "Minimum severity to report: Suggest, Warn, Error"
        )]
        severity: String,
        #[arg(short = 'f', long, help = "Fix issues where possible")]
        fix: bool,
        #[arg(
            long,
            help = "Flag potentially dead code (symbols with no incoming graph edges)"
        )]
        dead_code: bool,
        #[arg(long, help = "Include public API / entry points in dead-code analysis")]
        include_public: bool,
    },
    /// Discover and run tests across all languages
    #[command(hide = true)]
    Test {
        #[arg(value_name = "PATH", default_value = ".", value_hint = ValueHint::AnyPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "SCOPE",
            help = "Test scope: unit, integration, all"
        )]
        scope: Option<String>,
        #[arg(long, help = "Run only these tests (filter)")]
        filter: Option<String>,
        #[arg(long, help = "Don't run tests, only list them")]
        list: bool,
    },
    /// Assemble a context prompt from the knowledge graph
    Asm {
        #[arg(short = 'f', long, value_name = "ANCHOR")]
        from: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        // Default matches the library's AssemblyOptions default (max_depth 2):
        // a focused neighborhood beats a whole-crate dump on the first call.
        // Raise --depth for wider context; the token budget still caps output.
        #[arg(short = 'd', long, value_name = "N", default_value = "2")]
        depth: usize,
        #[arg(short = 'b', long, value_name = "TOKENS", default_value = "8192")]
        budget: usize,
        #[arg(short = 'e', long, value_name = "TYPES")]
        edge_types: Option<String>,
        #[arg(short = 'o', long, value_name = "FILE")]
        out: Option<PathBuf>,
        #[arg(
            short = 'F',
            long,
            value_name = "FORMAT",
            default_value = "json",
            help = "Output format: json (default versioned envelope), adg (bare array), llm (stripped prose), aden (raw AsciiDoc); --human changes the default json format to llm"
        )]
        format: String,
        #[arg(long, help = "Silent mode: skip intro, output only context")]
        silent: bool,
        #[arg(long, help = "Auto mode: adjust budget based on relevance scores")]
        auto: bool,
        #[arg(
            short = 's',
            long,
            help = "Strict mode: never exceed budget (disable auto-boost)"
        )]
        strict: bool,
        #[arg(long, help = "Inspect: show what would be included without outputting")]
        inspect: bool,
        #[arg(
            long,
            help = "Query-aware selection: gather the neighborhood, then select to budget by relevance to --from (opt-in; wins at tight budgets, signal from BM25)"
        )]
        select: bool,
        #[arg(
            long,
            value_name = "TAG",
            help = "Include only content with this tag (can repeat)"
        )]
        include_tag: Vec<String>,
        #[arg(
            long,
            value_name = "TAG",
            help = "Exclude content with this tag (can repeat)"
        )]
        exclude_tag: Vec<String>,
        #[arg(
            long,
            value_name = "ATTR",
            help = "Set attribute for conditional processing (can repeat)"
        )]
        set_attr: Vec<String>,
    },
    /// Query the knowledge graph and emit JSON
    Query {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::AnyPath)]
        path: PathBuf,
        #[arg(short = 'f', long, value_name = "ANCHOR")]
        from: Option<String>,
        #[arg(short = 'e', long, value_name = "TYPE")]
        edge_type: Option<String>,
        #[arg(short = 'd', long, value_name = "N", default_value = "3")]
        depth: usize,
        #[arg(
            short = 'b',
            long,
            value_name = "ANCHOR",
            help = "Incoming references: used by / potentially affected"
        )]
        backlinks: Option<String>,
        #[arg(
            short = 'i',
            long,
            visible_alias = "dependencies",
            value_name = "ANCHOR",
            help = "Outgoing dependencies: what this symbol depends on"
        )]
        impact: Option<String>,
        #[arg(
            long,
            value_name = "N",
            default_value = "1000",
            help = "Maximum results to return (bounds large responses)"
        )]
        max_results: usize,
        #[arg(
            short = 'F',
            long,
            value_name = "FORMAT",
            default_value = "json",
            help = "Output format: json, table"
        )]
        format: String,
        #[arg(long, help = "Exclude test/spec nodes from traversal results")]
        exclude_tests: bool,
    },
    /// Execute an Aden Query (.adq) script
    #[command(hide = true)]
    QueryAdq {
        #[arg(
            value_name = "SCRIPT",
            help = "ADQ script: node(anchor), incoming(anchor), outgoing(anchor), where anchor:term"
        )]
        script: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Ask one bounded question about a symbol, file, subsystem, or relationship
    #[command(
        long_about = "Ask one bounded question about a named symbol, file, subsystem, or relationship.\n\nGood fits:\n  aden ask \"Where is session authentication enforced?\"\n  aden ask \"How does parse_config validate input?\"\n  aden ask \"What calls MergeProposal::apply?\"\n\nAden deliberately refuses repo-wide audits, exhaustive lists, rankings, and remaining-work questions instead of routing them to one misleading anchor. Use grep/locate/query for those, or pin a known anchor with --from.\n\nThe default JSON response reports question_fit and routing_confidence. Omit --budget normally; use --strict only when an exact transport cap is required."
    )]
    Ask {
        #[arg(value_name = "QUESTION")]
        question: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(short = 'f', long, value_name = "ANCHOR")]
        from: Option<String>,
        #[arg(short = 'b', long, value_name = "TOKENS", default_value = "4096")]
        budget: usize,
        #[arg(
            long,
            value_name = "MODEL",
            help = "LLM model: ollama:<name>, openai:<name>, or auto"
        )]
        model: Option<String>,
        #[arg(
            short = 'i',
            long,
            value_name = "INTENT",
            help = "Override intent classification: debug, usage, explain, refactor, impact, list, compare, count, general"
        )]
        intent: Option<String>,
        #[arg(
            short = 'd',
            long,
            value_name = "N",
            help = "Override the intent's traversal depth"
        )]
        depth: Option<usize>,
        #[arg(
            short = 'e',
            long,
            value_name = "TYPES",
            help = "Override the intent's edge types (comma-separated)"
        )]
        edge_types: Option<String>,
        #[arg(
            long,
            help = "Opt in to relevance-based context expansion beyond --budget (up to 32k tokens)"
        )]
        expand: bool,
        #[arg(
            short = 's',
            long,
            help = "Cap the complete serialized response at --budget; overrides --expand"
        )]
        strict: bool,
        #[arg(
            short = 'x',
            long,
            help = "Explain routing: top candidates with scores/patterns, the tiebreak decision, intent, overview signal, and any fallback swap"
        )]
        explain: bool,
    },
    /// Search the knowledge graph for documents matching a query
    #[command(hide = true)]
    Search {
        #[arg(value_name = "QUERY")]
        query: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "N",
            default_value = "50",
            help = "Limit number of results"
        )]
        limit: usize,
        #[arg(
            long,
            value_name = "N",
            default_value = "0",
            conflicts_with = "cursor",
            help = "Offset for pagination"
        )]
        offset: usize,
        #[arg(
            long,
            value_name = "CURSOR",
            conflicts_with = "offset",
            help = "Continue a prior JSON search on the same graph revision"
        )]
        cursor: Option<String>,
        #[arg(
            long,
            value_name = "TYPE",
            help = "Filter by document type: module, adr, plan, use-case"
        )]
        doc_type: Option<String>,
        #[arg(long, help = "Also include semantic relationship results")]
        semantics: bool,
    },
    /// List all anchors and contracts in the knowledge graph (alias: ls)
    #[command(alias = "ls", hide = true)]
    List {
        #[arg(
            long,
            value_name = "PATTERN",
            help = "Filter by pattern (e.g., 'mod-aden-*')"
        )]
        filter: Option<String>,
        #[arg(long, help = "Show only semantic concept nodes")]
        semantics: bool,
        #[arg(
            long,
            value_name = "N",
            default_value = "50",
            help = "Limit number of results"
        )]
        limit: usize,
        #[arg(
            long,
            value_name = "N",
            default_value = "0",
            help = "Offset for pagination"
        )]
        offset: usize,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Read an explicit source range without indexing or semantic routing
    #[command(
        long_about = "Read literal source without indexing or semantic routing. --unlimited requests all remaining lines, while the 8192-byte excerpt and 16 MiB file caps still apply. An explicit --end-line remains the requested boundary. Use JSON output for hash-pinned byte continuations when an excerpt is clipped.",
        after_help = "Print the first five lines in your terminal:\n  aden read README.md --start-line 1 --end-line 5 --human"
    )]
    Read {
        #[arg(
            value_name = "FILE",
            help = "File relative to DIR, the exact read boundary (omit when using --ranges)"
        )]
        file: Option<PathBuf>,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "SPEC",
            help = "Read multiple file[:start[-end]] ranges in one call (repeatable, up to 16)"
        )]
        ranges: Vec<String>,
        #[arg(long, default_value = "1", help = "First line, 1-based and inclusive")]
        start_line: usize,
        #[arg(
            long,
            help = "Last line, inclusive (default: next 200 lines; --unlimited reads to EOF)"
        )]
        end_line: Option<usize>,
        #[arg(
            long,
            default_value = "8192",
            help = "Maximum excerpt bytes (1..=8192 single, 1..=16384 batch)"
        )]
        max_bytes: usize,
        #[arg(
            long,
            help = "Require the literal-byte source hash from an earlier read"
        )]
        expected_hash: Option<String>,
        #[arg(
            long,
            requires = "expected_hash",
            conflicts_with = "start_line",
            help = "Continue at next_byte from an earlier read (requires expected-hash; preserve end-line)"
        )]
        start_byte: Option<usize>,
    },
    /// Inspect authored relationships between source passages
    Findings {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "FILE",
            help = "Match either end by project-relative path"
        )]
        file: Option<String>,
        #[arg(
            long,
            requires = "file",
            help = "Match an inclusive line at either end"
        )]
        line: Option<usize>,
        #[arg(
            long,
            help = "Fail on no matches, source drift, or authored contradictions"
        )]
        check: bool,
    },
    /// Search content and tag each hit with its enclosing symbol
    Grep {
        #[arg(
            value_name = "PATTERN",
            help = "Text (or regex with --regex) to search for"
        )]
        pattern: String,
        #[arg(short = 'r', long, help = "Treat PATTERN as a regular expression")]
        regex: bool,
        #[arg(short = 'i', long, help = "Case-insensitive match")]
        ignore_case: bool,
        #[arg(
            short = 's',
            long,
            help = "Only report matches that fall inside a known symbol"
        )]
        symbol_only: bool,
        #[arg(
            long,
            help = "Exclude test/spec files and inline test modules from results"
        )]
        exclude_tests: bool,
        #[arg(
            short = 'n',
            long,
            value_name = "N",
            default_value = "100",
            help = "Limit number of results"
        )]
        limit: usize,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Detect functional communities (clusters of densely-connected symbols)
    #[command(hide = true)]
    Communities {
        #[arg(
            long,
            value_name = "N",
            default_value = "2",
            help = "Only show communities with at least N members (1 includes singletons)"
        )]
        min_size: usize,
        #[arg(
            long,
            visible_alias = "top",
            value_name = "N",
            default_value = "30",
            help = "Limit number of communities shown"
        )]
        limit: usize,
        #[arg(
            long,
            value_name = "G",
            default_value = "1.0",
            help = "Resolution (>1.0 = more, smaller clusters; 1.0 = standard modularity)"
        )]
        resolution: f64,
        #[arg(
            long,
            help = "Omit full member lists in JSON and return a short sample_members preview instead"
        )]
        summary: bool,
        #[arg(
            long,
            value_name = "N",
            default_value = "50",
            help = "Maximum members returned per community in JSON (0 = unlimited)"
        )]
        max_members: usize,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Export a graph slice as a text diagram (Mermaid/DOT/JSON) for docs, PRs, or CI.
    #[command(hide = true)]
    Viz {
        #[arg(
            value_name = "ANCHOR",
            help = "Symbol to center blast/reach/connectivity on (name or full aden:// anchor; omit for --mode communities)"
        )]
        anchor: Option<String>,
        #[arg(
            long,
            value_name = "MODE",
            default_value = "blast",
            help = "View: blast (dependents at risk if the anchor changes) | reach (dependencies it relies on) | connectivity (both directions) | communities (clusters)"
        )]
        mode: String,
        #[arg(
            long,
            value_name = "N",
            default_value = "2",
            help = "Max hops to include (blast/connectivity)"
        )]
        depth: usize,
        #[arg(
            long,
            value_name = "FMT",
            default_value = "mermaid",
            help = "Output format: mermaid | dot | asciidoc | json (or use -j for json)"
        )]
        format: String,
        #[arg(
            long,
            help = "For --mode graph: emit the WHOLE graph (no importance cap)"
        )]
        full: bool,
        #[arg(
            long,
            value_name = "SUBDIR",
            help = "Restrict to sources under this project-relative path (e.g. net/ on the kernel) — slices and community detection run on the subtree's subgraph"
        )]
        scope: Option<String>,
        #[arg(
            long,
            value_name = "GAMMA",
            default_value = "1.0",
            help = "Community-detection resolution γ (higher = finer clusters; try 2.0–5.0 on very large graphs)"
        )]
        resolution: f64,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Browse graph relationships offline in a lightweight static HTML page (opt-in `view` feature).
    #[cfg(feature = "view")]
    #[command(hide = true)]
    View {
        #[arg(
            value_name = "ANCHOR",
            help = "Symbol to center on (name or full aden:// anchor; omit for --mode communities)"
        )]
        anchor: Option<String>,
        #[arg(
            long,
            value_name = "MODE",
            default_value = "blast",
            help = "View: blast (downstream impact) | connectivity (both directions) | communities"
        )]
        mode: String,
        #[arg(
            long,
            value_name = "N",
            default_value = "2",
            help = "Max hops to include (blast/connectivity)"
        )]
        depth: usize,
        #[arg(long = "no-open", help = "Write the HTML but do not open a browser")]
        no_open: bool,
        #[arg(
            long,
            value_name = "ED",
            default_value = "auto",
            help = "Editor for 'open in editor' links: auto (detect installed) | vscode | cursor | vscodium | zed | idea | <uri-template with {file}/{line}>"
        )]
        editor: String,
        #[arg(
            long,
            value_name = "FILE",
            value_hint = ValueHint::FilePath,
            help = "Output HTML path (default: a temp file named after the project)"
        )]
        out: Option<PathBuf>,
        #[arg(
            long,
            value_name = "SUBDIR",
            help = "Restrict to sources under this project-relative path — the viewer shows the subtree's subgraph"
        )]
        scope: Option<String>,
        #[arg(
            long,
            value_name = "GAMMA",
            default_value = "1.0",
            help = "Community-detection resolution γ (higher = finer clusters on very large graphs)"
        )]
        resolution: f64,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Map a git diff to the symbols it touches and report the blast radius
    ImpactDiff {
        #[arg(
            long,
            value_name = "REV",
            help = "Diff against this git ref (e.g. HEAD~1, main) instead of the working tree"
        )]
        since: Option<String>,
        #[arg(long, help = "Analyze staged changes (git diff --cached)")]
        staged: bool,
        #[arg(
            long,
            value_name = "MANIFEST",
            value_hint = ValueHint::FilePath,
            help = "Gate the diff against a scope manifest; exit 0 in-scope, 1 scope-escape, 2 blast-leak"
        )]
        scope: Option<PathBuf>,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Emit a task's scope manifest (read-only): seeds -> expanded anchors, the
    /// file mandate, and the context budget. Consumed by `impact-diff --scope`.
    ///
    /// With `--agents`, splits the task into disjoint sub-scopes, writes one
    /// manifest per sub-scope under `.aden/agents/`, and emits the partition
    /// index to stdout (tab-separated: id, role, manifest-path, depends_on).
    #[command(hide = true)]
    Scope {
        #[arg(value_name = "NAME", help = "Task name; labels the scope")]
        name: String,
        #[arg(
            long = "seed",
            value_name = "SYMBOL",
            help = "Seed symbol or anchor for the task (repeatable)"
        )]
        seeds: Vec<String>,
        #[arg(
            long,
            value_name = "TOKENS",
            default_value_t = 8192,
            help = "Context token budget for assembly"
        )]
        budget: u64,
        #[arg(
            long,
            help = "Split into disjoint sub-scopes; emit partition index to stdout"
        )]
        agents: bool,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Get or set runtime configuration in .aden/config.toml
    #[command(hide = true)]
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Resolve a symbol or caller query to canonical anchors and source ranges
    Locate {
        /// Symbol to locate (bare positional; equivalent to --symbol). A bare
        /// `aden locate <named-project>` invocation cannot mean "list DIR" —
        //  DIR alone without a symbol was never a valid invocation, so the
        //  first positional is always the symbol.
        #[arg(
            value_name = "SYMBOL",
            help = "Find definition of this symbol (equivalent to --symbol)"
        )]
        symbol_pos: Option<String>,
        #[arg(
            short = 's',
            long,
            value_name = "SYMBOL",
            help = "Find definition of this symbol"
        )]
        symbol: Option<String>,
        #[arg(
            short = 'c',
            long,
            value_name = "SYMBOL",
            help = "List definitions of direct callers of this symbol"
        )]
        caller_of: Option<String>,
        #[arg(short = 'F', long, value_name = "FORMAT", default_value = "plain")]
        format: String,
        #[arg(
            short = 'C',
            long,
            value_name = "N",
            help = "Include N lines of context around symbol"
        )]
        show_context: Option<usize>,
        #[arg(
            short = 'n',
            long,
            value_name = "N",
            default_value = "50",
            help = "Limit number of results"
        )]
        limit: usize,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Show project health status at a glance
    Status {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Render an index-aware source tree; --symbols adds names and line ranges
    Tree {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            short = 'd',
            long,
            value_name = "N",
            default_value_t = 4,
            help = "Maximum directory depth"
        )]
        depth: usize,
        #[arg(
            long,
            help = "Emit a bounded outline with exact symbol names and line ranges (scope DIR for large repos; MCP default: true)"
        )]
        symbols: bool,
        #[arg(
            long,
            conflicts_with = "symbols",
            help = "List all discovered project files, including prose and configuration"
        )]
        files: bool,
        #[arg(
            long,
            value_name = "N",
            default_value_t = 0,
            help = "Show nested symbols in the graphical tree to this lexical depth (0 hides symbols)"
        )]
        symbol_depth: usize,
    },
    /// Run gen + check + heal in sequence to sync everything
    #[command(hide = true)]
    Sync {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            help = "Also garbage-collect deleted symbols/files from the store (destructive)"
        )]
        gc: bool,
        #[arg(
            long,
            conflicts_with = "gc",
            help = "Deprecated compatibility alias; sync no longer garbage-collects by default"
        )]
        no_gc: bool,
    },
    /// Watch source files for changes and auto-regenerate contracts
    #[command(hide = true)]
    Watch {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            help = "Also sync graph in real-time (contracts + graph stay current)"
        )]
        graph_sync: bool,
        #[arg(long, help = "Restore graph from cache on startup for faster sync")]
        restore: bool,
        #[arg(long, help = "Unified sync: run gen + check + heal on each change")]
        sync: bool,
    },
    /// Self-healing documentation engine: scan for drift, propose patches, apply reviewed changes
    #[command(hide = true)]
    Heal {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(long, help = "Generate patch proposals for review")]
        propose: bool,
        #[arg(
            long,
            help = "Auto-fix high-confidence drift: rewrites SignatureMismatch in the store and legacy on-disk StaleHash. Store-resident StaleHash and MissingContract are reported and deferred to `aden gen`"
        )]
        fix: bool,
        #[arg(
            long,
            help = "Garbage collect orphaned contracts (contracts without matching source)"
        )]
        gc: bool,
        #[arg(
            long,
            value_name = "REF",
            help = "Limit scan to files changed since git ref"
        )]
        since: Option<String>,
        #[arg(long, value_name = "ID", help = "Apply a specific proposal by ID")]
        apply: Option<String>,
        #[arg(
            long,
            value_name = "DIR",
            help = "Watch directory and auto-heal on changes"
        )]
        watch: Option<PathBuf>,
        #[arg(
            long,
            value_name = "N",
            help = "Cap drift issues in summary/json output (MCP default: 20)"
        )]
        max_issues: Option<usize>,
    },
    /// Local static checks with per-step outcomes and explicit coverage limits
    #[command(hide = true)]
    Ready {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            help = "Explicitly enable lint repairs and supported store-backed drift repairs"
        )]
        fix: bool,
    },
    /// One-shot symbol comprehension: definition, backlinks, impact, and assembled context
    Understand {
        /// Symbol name to understand
        symbol: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        /// Token budget for the assembled context block
        #[arg(short = 'b', long, value_name = "TOKENS", default_value = "4000")]
        budget: usize,
        /// Machine-output shape. `full` preserves the established contract;
        /// `compact-v2` removes redundant healthy-state bookkeeping.
        #[arg(
            long,
            value_enum,
            default_value_t = commands::OutputProfile::Full,
            help = "Machine-output shape; MCP default: compact-v2"
        )]
        profile: commands::OutputProfile,
    },
    /// Run all local CI gates before committing (check, heal, test, secret-scan)
    #[command(hide = true)]
    CiCheck {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Diagnose the environment: tool versions, repo health, signing keys
    #[command(hide = true)]
    Doctor {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Semantic review: validate low-confidence proposals with token budgeting
    #[command(hide = true)]
    Review {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::AnyPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "REF",
            help = "Review only files changed since git ref"
        )]
        since: Option<String>,
        #[arg(long, value_name = "TOKENS", default_value = "2048")]
        budget: usize,
    },
    /// Atomic session lock: append entry to .agent/session.adoc
    #[command(hide = true)]
    Session {
        #[arg(long, value_name = "ID")]
        agent_id: String,
        #[arg(long, value_name = "DESC")]
        task: String,
        #[arg(long, value_name = "FILES")]
        files: Option<String>,
        #[arg(long, value_name = "STATUS")]
        status: Option<String>,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Generate third-party accreditation report (Cargo, npm, PyPI, Go)
    #[command(hide = true)]
    Licenses {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "FILE",
            help = "Write output to file instead of stdout"
        )]
        out: Option<PathBuf>,
        #[arg(
            long,
            help = "Resolve licenses (local install first, registry fallback) and group by license"
        )]
        full: bool,
    },
    /// Multi-repository workspace management
    #[command(hide = true)]
    Federation {
        #[command(subcommand)]
        action: FederationAction,
    },
    /// OWASP-aligned security audit: scan source for vulnerabilities
    #[command(hide = true)]
    Audit {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(
            long,
            value_name = "LANG",
            help = "Filter to a specific language (rust, python, go, ts, php). Default: auto-detect all"
        )]
        lang: Option<String>,
        #[arg(
            long,
            value_name = "FORMAT",
            default_value = "text",
            help = "Output format: text, json, adoc"
        )]
        format: String,
        #[arg(long, help = "Exit non-zero on any finding (default: warnings only)")]
        strict: bool,
    },
    /// MCP (Model Context Protocol) integration management
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Manage per-user, per-project graph stores (ADR-003)
    #[command(hide = true)]
    Store {
        #[command(subcommand)]
        action: StoreAction,
    },
    /// Emergency override: downgrade global Forbid to Warn, auto-expires
    #[command(hide = true)]
    Emergency {
        #[arg(
            long,
            value_name = "REASON",
            help = "Justification for emergency override"
        )]
        reason: String,
        #[arg(
            long,
            value_name = "TTL",
            default_value = "24h",
            help = "Time-to-live: 1h, 24h, 7d"
        )]
        ttl: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// AI assistant: describe what you want to do, get the right aden command
    #[command(hide = true)]
    Suggest {
        #[arg(
            value_name = "INTENT",
            help = "What you want to do (e.g., 'generate docs for my code', 'find how X works')"
        )]
        intent: String,
    },
    /// Deterministic diagnostic scanner for knowledge graphs
    #[command(hide = true)]
    Diagnose {
        // Positional DIR for consistency with check/lint/audit/doctor (previously
        // the lone command that required `--path`). `aden diagnose .` now works.
        #[arg(
            value_name = "DIR",
            default_value = ".",
            value_hint = ValueHint::DirPath,
            help = "Directory to scan"
        )]
        path: PathBuf,
        #[arg(
            long,
            value_name = "FORMAT",
            default_value = "text",
            help = "Output format: text, json"
        )]
        format: String,
    },
    /// Time-travel file viewer: bake every historical version of a file into
    /// a self-contained HTML page with client-side comparison.
    #[cfg(feature = "view")]
    #[command(hide = true)]
    Timeline {
        /// File path, repo-relative path, or aden:// anchor URI
        #[arg(value_name = "PATH")]
        path_arg: String,
        /// Oldest ref to include (git ref or hash)
        #[arg(long, value_name = "REF")]
        from: Option<String>,
        /// Newest ref to include (git ref or hash)
        #[arg(long, value_name = "REF")]
        to: Option<String>,
        /// Show a single version at this ref
        #[arg(long, value_name = "REF")]
        at: Option<String>,
        /// Max versions to bake (default: 60; 0 = all)
        #[arg(long, value_name = "N", default_value = "60")]
        max: usize,
        /// Output HTML path (default: temp file)
        #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        out: Option<PathBuf>,
        /// Write the HTML but do not open a browser
        #[arg(long = "no-open")]
        no_open: bool,
    },
    /// Manage the local embedding model for dense (hybrid) retrieval
    #[cfg(feature = "model-fetch")]
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },
}

#[cfg(feature = "model-fetch")]
#[derive(Subcommand)]
enum ModelAction {
    /// Download + checksum-verify the bge embedding model into the model cache
    Fetch {
        /// Re-download even if a verified copy is already present
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Install aden MCP into supported AI platforms
    Install {
        #[arg(
            long,
            value_name = "PLATFORM",
            help = "Target platform: amp, antigravity, opencode, claude, cursor, codex, zed, windsurf, grok"
        )]
        platform: Option<String>,
        #[arg(long, value_name = "PATH", help = "Path to aden or aden-mcp binary")]
        binary: Option<PathBuf>,
        #[arg(long, value_name = "PATH", help = "Project directory to serve")]
        project: Option<PathBuf>,
        #[arg(
            long,
            value_name = "SCOPE",
            help = "Install scope: user (global) or project (local). Default: user"
        )]
        scope: Option<String>,
        #[arg(
            long,
            value_name = "LEVEL",
            help = "Tool surface to bake into the config: essential (default), standard, or full"
        )]
        surface: Option<String>,
        #[arg(
            long,
            value_name = "PRESET",
            help = "Workflow preset: explore, verify, or admin. Sets default name and surface"
        )]
        preset: Option<String>,
        #[arg(
            long,
            value_name = "NAME",
            help = "MCP server name to write in client config (default: aden)"
        )]
        name: Option<String>,
        #[arg(long, help = "Install for all platforms, not just detected ones")]
        all: bool,
        #[arg(long, help = "Show what would be done without writing files")]
        dry_run: bool,
    },
    /// Remove aden MCP from supported AI platforms
    Uninstall {
        #[arg(long, value_name = "PLATFORM", help = "Target platform")]
        platform: Option<String>,
        #[arg(
            long,
            value_name = "PATH",
            help = "Project directory whose local config should be updated"
        )]
        project: Option<PathBuf>,
        #[arg(
            long,
            value_name = "SCOPE",
            help = "Uninstall scope: user (global) or project (local). Default: user"
        )]
        scope: Option<String>,
        #[arg(
            long,
            value_name = "NAME",
            help = "MCP server name to remove from client config (default: aden)"
        )]
        name: Option<String>,
        #[arg(
            long,
            value_name = "PRESET",
            help = "Workflow preset whose server name should be removed: explore, verify, or admin"
        )]
        preset: Option<String>,
        #[arg(long, help = "Remove from all supported platforms")]
        all: bool,
        #[arg(long, help = "Show what would be done without writing files")]
        dry_run: bool,
    },
    /// List supported platforms and their status
    List {
        #[arg(
            long,
            value_name = "NAME",
            help = "MCP server name to look for in client config (default: aden)"
        )]
        name: Option<String>,
        #[arg(
            long,
            value_name = "PRESET",
            help = "Workflow preset whose server name should be checked: explore, verify, or admin"
        )]
        preset: Option<String>,
    },
    /// Start HTTP server for CI/agent integration
    Serve {
        #[arg(long, value_name = "PORT", default_value = "3030")]
        port: u16,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Speak MCP JSON-RPC on stdio from this `aden` binary (no aden-mcp sibling)
    Stdio {
        #[arg(
            long,
            value_name = "LEVEL",
            help = "Tool surface: essential, standard, or full"
        )]
        surface: Option<String>,
        #[arg(value_name = "DIR", value_hint = ValueHint::DirPath)]
        project: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum JobAction {
    /// Show the latest generation job, including completed or interrupted work.
    Status {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Request cooperative cancellation of this exact job.
    Cancel {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(long)]
        job_id: String,
    },
}

#[derive(Subcommand)]
enum StoreAction {
    /// Preview removal of this project's generated graph and caches. Intent is preserved.
    Clean {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(long, default_value = "all", value_parser = ["cache", "graph", "all"])]
        scope: String,
        /// Delete the previewed generated data. Without this flag nothing is removed.
        #[arg(long)]
        apply: bool,
    },
    /// Select project-local portable storage or an external cache base.
    Configure {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
        #[arg(long, group = "storage_choice")]
        portable: bool,
        #[arg(long, group = "storage_choice", value_hint = ValueHint::DirPath)]
        data_dir: Option<PathBuf>,
        #[arg(long, group = "storage_choice")]
        reset: bool,
    },
    /// Print the resolved store path for the current project
    Path {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// List all per-user project stores and their real roots
    List,
    /// Remove orphaned project stores, unreadable legacy Fjall stores, and empty shells
    Prune {
        #[arg(long, help = "Show what would be removed without deleting")]
        dry_run: bool,
        #[arg(long, help = "Only prune stores whose project root no longer exists")]
        orphans_only: bool,
        #[arg(
            long,
            value_name = "DAYS",
            help = "Also evict dormant SQLite stores untouched for at least DAYS"
        )]
        stale_days: Option<u64>,
    },
    /// Move a legacy in-tree store (.aden/store) to the central location
    Migrate {
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print a config value by dotted key (e.g. heal.window)
    Get {
        #[arg(value_name = "KEY")]
        key: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
    /// Set a config value in .aden/config.toml
    Set {
        #[arg(value_name = "KEY")]
        key: String,
        #[arg(value_name = "VALUE")]
        value: String,
        #[arg(value_name = "DIR", default_value = ".", value_hint = ValueHint::DirPath)]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum FederationAction {
    /// List repositories in the workspace
    List,
    /// Add a repository to the workspace
    Add {
        #[arg(value_name = "PATH")]
        path: PathBuf,
        #[arg(long, value_name = "NAME", help = "Friendly name for the repository")]
        name: Option<String>,
    },
    /// Remove a repository from the workspace
    Remove {
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Show workspace configuration
    Config,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Run all CLI work on a worker thread with a large stack. The OS main-thread
    // stack is ~1 MB on Windows (vs ~8 MB on Linux/macOS), which is too small for
    // clap-derive's monolithic command-tree build (the 44-variant `Commands`
    // enum) at `Cli::parse()` and for the uncapped tree-sitter AST walkers in
    // aden-parse on deeply nested sources. A 64 MB stack clears both on every
    // platform. The thread is named "main" so panic/overflow diagnostics still
    // read `thread 'main'`, and errors are printed here (Display, unquoted) to
    // match the formatting the runtime's `Termination` impl would otherwise give
    // the original `Box<dyn Error>` (which isn't `Send`, so it can't cross join).
    let child = std::thread::Builder::new()
        .name("main".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(
            || match std::panic::catch_unwind(std::panic::AssertUnwindSafe(real_main)) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    print_command_error(e.as_ref());
                    std::process::exit(1);
                }
                Err(payload) if is_broken_pipe_panic(&payload) => {}
                Err(payload) => std::panic::resume_unwind(payload),
            },
        )
        .expect("failed to spawn aden worker thread");
    match child.join() {
        Ok(()) => Ok(()),
        Err(_) => std::process::exit(101), // worker thread panicked (already reported)
    }
}

fn print_command_error(error: &(dyn std::error::Error + 'static)) {
    eprintln!("{}", command_error_text(error));
}

fn command_error_text(error: &(dyn std::error::Error + 'static)) -> String {
    if std::env::var("ADEN_MCP_MACHINE_ERRORS").as_deref() == Ok("1") {
        if let Some(resolution) = error.downcast_ref::<commands::query::SymbolResolutionError>() {
            return resolution.machine_json().to_string();
        }
        if let Some(agent) = error.downcast_ref::<commands::AgentCliError>() {
            return agent.machine_json().to_string();
        }
    }
    format!("Error: {error}")
}

fn print_generation_job(
    job: Option<indexer::generation_job::JobStatus>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        println!("{}", serde_json::to_string_pretty(&job)?);
    } else if let Some(job) = job {
        println!("Generation {}: {} ({})", job.job_id, job.state, job.phase);
        println!("Files: {} / {}", job.completed_files, job.total_files);
        println!("Project: {}", job.root.display());
        if let Some(error) = job.error {
            println!("Detail: {error}");
        }
    } else {
        println!("No generation job recorded for this project.");
    }
    Ok(())
}

fn validate_storage_arguments(matches: &clap::ArgMatches) -> std::io::Result<()> {
    for name in ["path", "paths"] {
        if let Ok(Some(paths)) = matches.try_get_many::<PathBuf>(name) {
            for path in paths {
                let start = if path.is_file() {
                    path.parent().unwrap_or(path)
                } else {
                    path.as_path()
                };
                aden_paths::try_project_dir(&aden_paths::resolve_root(start))?;
            }
        }
    }
    if let Some((_, child)) = matches.subcommand() {
        validate_storage_arguments(child)?;
    }
    Ok(())
}

fn remove_rebuildable(
    path: &std::path::Path,
    project_data: &std::path::Path,
) -> std::io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if path == project_data
        || metadata.file_type().is_symlink()
        || !aden_paths::is_under(project_data, path)
    {
        return Err(std::io::Error::other(
            "Refusing an aliased or out-of-scope rebuild reset",
        ));
    }
    if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else if metadata.is_file() {
        std::fs::remove_file(path)
    } else {
        Err(std::io::Error::other("Unsupported rebuild artifact type"))
    }
}

/// Old `aden-mcp` shells out to this CLI without declaring its version.
/// Fail named so an agent stops retrying a stale locked director.
fn reject_stale_mcp_director() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("ADEN_MCP_MACHINE_ERRORS").as_deref() != Ok("1") {
        return Ok(());
    }
    let ours = env!("CARGO_PKG_VERSION");
    match std::env::var("ADEN_MCP_VERSION") {
        Ok(theirs) if theirs == ours => Ok(()),
        Ok(theirs) => Err(Box::new(commands::AgentCliError::new(
            "director_stale",
            format!("MCP director is {theirs}, this aden is {ours}"),
            "restart the host so it launches `aden mcp stdio` (same binary you just installed)",
        ))),
        Err(_) => Err(Box::new(commands::AgentCliError::new(
            "director_stale",
            "MCP director did not declare ADEN_MCP_VERSION (stale aden-mcp)",
            "restart the host onto `aden mcp stdio`; do not retry this transport",
        ))),
    }
}

fn is_broken_pipe_panic(payload: &Box<dyn std::any::Any + Send>) -> bool {
    payload
        .downcast_ref::<&str>()
        .is_some_and(|message| message.contains("failed printing to stdout: Broken pipe"))
        || payload
            .downcast_ref::<String>()
            .is_some_and(|message| message.contains("failed printing to stdout: Broken pipe"))
}

fn build_long_version() -> &'static str {
    let revision = option_env!("ADEN_BUILD_REVISION").unwrap_or("dev");
    let state = option_env!("ADEN_BUILD_STATE").unwrap_or("source-tree");
    let mut features = Vec::new();
    if cfg!(feature = "dense") {
        features.push("dense");
    }
    if cfg!(feature = "model-fetch") {
        features.push("model-fetch");
    }
    if cfg!(feature = "view") {
        features.push("view");
    }
    if features.is_empty() {
        features.push("standard");
    }
    Box::leak(
        format!(
            "{}\nBuild:   {} ({})\nFeatures: {}\nFormats: snapshot-v{}, index-layout-v{}, gen-logic-v{}, symbol-lexicon-v{}\nLicense: AGPL-3.0-or-later\nSource:  https://github.com/RioPlay/aden\nThis is free software with ABSOLUTELY NO WARRANTY. The Corresponding\nSource for any network-accessible instance is the repository above,\nas required by AGPL-3.0 section 13.",
            env!("CARGO_PKG_VERSION"),
            revision,
            state,
            features.join(","),
            aden_graph::snapshot::SNAPSHOT_VERSION,
            indexer::fresh::INDEX_LAYOUT_VERSION,
            types::GEN_LOGIC_VERSION,
            aden_store::SYMBOL_LEXICON_VERSION
        )
        .into_boxed_str(),
    )
}

fn real_main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__read-worker")) {
        return read_worker::serve();
    }
    real_main_from(std::env::args_os(), false)
}

fn real_main_from(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    resident: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let read_trace = read_trace::Request::start();
    let command = Cli::command();
    let matches = if resident {
        command.try_get_matches_from(args)?
    } else {
        command
            .long_version(build_long_version())
            .get_matches_from(args)
    };
    let cli = Cli::from_arg_matches(&matches)?;
    if resident {
        read_worker::validate_command(&cli)?;
    }
    read_trace.select_command(matches.subcommand_name());
    if uses_read_root_scope(&cli.command) {
        aden_paths::with_read_root_scope(|| execute_cli(cli, matches, read_trace))
    } else {
        execute_cli(cli, matches, read_trace)
    }
}

fn uses_read_root_scope(command: &Commands) -> bool {
    match command {
        Commands::Read { .. }
        | Commands::Findings { .. }
        | Commands::Understand { .. }
        | Commands::Locate { .. }
        | Commands::Query { .. }
        | Commands::Grep { .. }
        | Commands::Tree { .. }
        | Commands::Asm { .. }
        | Commands::Ask { .. }
        | Commands::Search { .. }
        | Commands::Status { .. }
        | Commands::List { .. }
        | Commands::Check { .. }
        | Commands::Diagnose { .. }
        | Commands::ImpactDiff { .. }
        | Commands::Communities { .. }
        | Commands::Scope { .. }
        | Commands::Viz { .. }
        | Commands::Lint { .. }
        | Commands::Audit { .. }
        | Commands::Ready { .. }
        | Commands::Gen { .. }
        | Commands::Regen { .. }
        | Commands::GenerationWorker { .. }
        | Commands::Heal { .. } => true,
        #[cfg(feature = "view")]
        Commands::Timeline { .. } => true,
        _ => false,
    }
}

fn execute_cli(
    cli: Cli,
    matches: clap::ArgMatches,
    read_trace: read_trace::Request,
) -> Result<(), Box<dyn std::error::Error>> {
    let quiet = !cli.verbose;
    crate::util::quiet::set_quiet(quiet);
    let _unlimited = cli.unlimited;
    let machine_json = cli.json || !cli.human;
    indexer::fresh::set_require_fresh(cli.require_fresh, !machine_json);
    if !matches!(
        cli.command,
        Commands::Mcp {
            action: McpAction::Stdio { .. }
        }
    ) {
        reject_stale_mcp_director()?;
    }

    // ADR-003 §6: store *creation* is explicitly authorized when -p/--project
    // was given or the command is `init`. Reads never consult this flag.
    util::set_creation_explicit(
        cli.project.is_some() || matches!(cli.command, Commands::Init { .. }),
    );

    if let Some(ref project_path) = cli.project {
        if project_path.exists() && project_path.is_dir() {
            std::env::set_current_dir(project_path)?;
            eprintln!("Switched to aden project: {}", project_path.display());
        } else {
            eprintln!(
                "Warning: Project path does not exist: {}",
                project_path.display()
            );
        }
    }

    // A configuration repair/reset must remain reachable when the old file is
    // invalid. Other CLI paths report storage errors before infallible library
    // path helpers are reached.
    if !matches!(
        &cli.command,
        Commands::Store {
            action: StoreAction::Configure { .. }
        }
    ) {
        aden_paths::try_project_dir(&aden_paths::resolve_root(&std::env::current_dir()?))?;
        validate_storage_arguments(&matches)?;
    }

    let result = match cli.command {
        Commands::Init {
            path,
            templates,
            with_secure_refs,
            agents_md,
        } => commands::cmd_init(&path, templates, with_secure_refs, agents_md),
        Commands::AgentsMd { path } => commands::cmd_agents_md(&path),
        Commands::Regen { path } => {
            let root = find_project_root(&path);
            {
                let _guard = indexer::generation_job::configuration_guard(&root)?;
                let project = aden_paths::try_project_dir(&root)?;
                // Invalidate certification before resetting payloads. Coordination
                // inodes and job history must survive the reset.
                remove_rebuildable(&project.join("freshness.json"), &project)?;
                if std::env::var_os("ADEN_STORE").is_none() {
                    remove_rebuildable(&aden_paths::store_dir(&root), &project)?;
                } else {
                    eprintln!(
                        "NOTE: ADEN_STORE is shared; its database is preserved during regen."
                    );
                }
                for target in [
                    aden_paths::cache_dir(&root),
                    aden_paths::gen_cache_file(&root),
                    aden_paths::scan_cache_file(&root),
                    aden_paths::graph_snapshot_file(&root),
                    aden_paths::embeddings_cache_file(&root),
                ] {
                    remove_rebuildable(&target, &project)?;
                }
                indexer::generation_job::clear_recovery(&root)?;
            }
            commands::cmd_gen(&path, true)
        }
        Commands::Gen {
            paths,
            auto,
            quiet,
            propose,
            force_regen,
            background,
        } => {
            // `--auto` deliberately selects the project directory when no PATH
            // is supplied; every explicit PATH is processed rather than silently
            // discarding all but the first one.
            let effective_paths = if paths.is_empty() {
                vec![std::path::PathBuf::from(".")]
            } else {
                paths
            };
            let _auto_discover = auto;
            if background {
                if effective_paths.len() != 1 || effective_paths[0].is_file() {
                    return Err(
                        "Background generation requires exactly one project directory".into(),
                    );
                }
                let job = indexer::generation_job::start(&effective_paths[0])?;
                return print_generation_job(Some(job), machine_json);
            }
            for path in effective_paths {
                commands::cmd_gen_opts(&path, quiet, propose, force_regen)?;
            }
            Ok(())
        }
        Commands::Jobs { action } => {
            let job = match action {
                JobAction::Status { path } => indexer::generation_job::status(&path)?,
                JobAction::Cancel { path, job_id } => {
                    Some(indexer::generation_job::cancel(&path, &job_id)?)
                }
            };
            print_generation_job(job, machine_json)
        }
        Commands::GenerationWorker { path, job_id } => {
            indexer::generation_job::run_worker(&path, &job_id)
        }
        Commands::Check {
            paths,
            severity,
            max_issues,
        } => {
            if paths.len() != 1 {
                return Err(Box::new(commands::AgentCliError::new(
                    "invalid_args",
                    format!(
                        "check takes one directory; you passed {} paths",
                        paths.len()
                    ),
                    "run `aden check .` or pass a single project directory",
                )));
            }
            commands::cmd_check(&paths[0], &severity, machine_json, max_issues)
        }
        Commands::Complete {
            path,
            dry_run,
            model,
        } => cmd_complete(&path, dry_run, model.as_deref()),
        Commands::Lint {
            path,
            severity,
            fix,
            dead_code,
            include_public,
        } => commands::cmd_lint(
            &path,
            &severity,
            fix,
            machine_json,
            dead_code,
            include_public,
            false,
        ),
        Commands::Ready { path, fix } => commands::cmd_ready(&path, fix, machine_json),
        Commands::Understand {
            symbol,
            path,
            budget,
            profile,
        } => commands::cmd_understand(
            &symbol,
            &path,
            budget,
            machine_json,
            profile.is_compact() && quiet,
        ),
        Commands::Test {
            path,
            scope,
            filter,
            list,
        } => commands::cmd_test(
            &path,
            scope.as_deref(),
            filter.as_deref(),
            list,
            machine_json,
        ),
        Commands::Asm {
            from,
            depth,
            budget,
            edge_types,
            out,
            path,
            format: asm_format,
            silent,
            auto,
            strict,
            inspect,
            select,
            include_tag,
            exclude_tag,
            set_attr,
        } => {
            let types = edge_types
                .map(|s| util::parse_edge_types_validated(&s))
                .transpose()?
                .unwrap_or_default();
            let effective_format = if cli.human && asm_format == "json" {
                "llm".to_string()
            } else {
                // Explicit --format values always win. In particular,
                // `--format llm` must not be rewritten to JSON merely because
                // JSON is the global default for other agent-facing reads.
                asm_format
            };
            let (effective_budget, effective_auto) = (budget, auto);
            commands::cmd_asm(AsmOptions {
                path,
                from,
                depth,
                budget: effective_budget,
                edge_types: types,
                out,
                format: effective_format,
                silent,
                auto: effective_auto,
                strict,
                inspect,
                select,
                include_tags: include_tag,
                exclude_tags: exclude_tag,
                attributes: set_attr,
            })
        }
        Commands::Query {
            from,
            edge_type,
            depth,
            backlinks,
            impact,
            max_results,
            format,
            exclude_tests,
            path,
        } => commands::cmd_query(commands::QueryOptions {
            path: &path,
            from: from.as_deref(),
            edge_type: edge_type.as_deref(),
            depth,
            backlinks: backlinks.as_deref(),
            impact: impact.as_deref(),
            format: if cli.human && format == "json" {
                "table"
            } else {
                &format
            },
            max_results: Some(max_results),
            exclude_tests,
        }),
        Commands::QueryAdq { script, path } => commands::cmd_query_adq(&path, &script),
        Commands::Ask {
            question,
            from,
            budget,
            model,
            path,
            intent,
            depth,
            edge_types,
            expand,
            strict,
            explain,
        } => {
            let intent_override = intent.map(|s| s.parse()).transpose()?;
            let edge_types_override = edge_types
                .map(|s| util::parse_edge_types_validated(&s))
                .transpose()?;
            commands::cmd_ask(
                &path,
                &question,
                from.as_deref(),
                budget,
                model.as_deref(),
                intent_override,
                depth,
                edge_types_override,
                expand,
                strict,
                explain,
                machine_json,
            )
        }
        Commands::Search {
            query,
            path,
            limit,
            offset,
            cursor,
            doc_type,
            semantics,
        } => {
            let effective_limit = if cli.unlimited { usize::MAX } else { limit };
            commands::cmd_search(commands::SearchOptions {
                path: &path,
                query: &query,
                limit: effective_limit,
                offset,
                cursor: cursor.as_deref(),
                doc_type: doc_type.as_deref(),
                include_semantics: semantics,
                json: machine_json,
            })
        }
        Commands::List {
            filter,
            semantics,
            limit,
            offset,
            path,
        } => {
            let effective_limit = if cli.unlimited { usize::MAX } else { limit };
            commands::cmd_list(
                &path,
                filter.as_deref(),
                cli.verbose,
                effective_limit,
                offset,
                semantics,
                machine_json,
            )
        }
        Commands::Read {
            file,
            path,
            ranges,
            start_line,
            end_line,
            max_bytes,
            expected_hash,
            start_byte,
        } => {
            if !ranges.is_empty() {
                let dir = match file {
                    Some(pos) if path == std::path::Path::new(".") && pos.is_dir() => pos,
                    None => path,
                    Some(_) => {
                        return Err(commands::AgentCliError::new(
                            "invalid_read_range",
                            "Pass either FILE or --ranges, not both",
                            "Omit FILE when using --ranges, or pass a single FILE without --ranges.",
                        )
                        .into());
                    }
                };
                commands::cmd_read_batch(&ranges, &dir, max_bytes, machine_json)
            } else if let Some(file) = file {
                commands::cmd_read(
                    &file,
                    &path,
                    commands::read::ReadOptions {
                        start_line,
                        end_line,
                        all_lines: cli.unlimited,
                        max_bytes,
                        expected_hash,
                        start_byte,
                    },
                    machine_json,
                )
            } else {
                Err(commands::AgentCliError::new(
                    "invalid_read_range",
                    "read requires FILE or --ranges",
                    "Provide a project-relative FILE or one or more --ranges file[:start[-end]] specs.",
                )
                .into())
            }
        }
        Commands::Findings {
            path,
            file,
            line,
            check,
        } => commands::findings::cmd_findings(&path, file.as_deref(), line, check, machine_json),
        Commands::Grep {
            pattern,
            regex,
            ignore_case,
            symbol_only,
            exclude_tests,
            limit,
            path,
        } => {
            let effective_limit = if cli.unlimited { usize::MAX } else { limit };
            commands::cmd_grep(
                &pattern,
                &path,
                commands::grep::GrepOptions {
                    regex,
                    ignore_case,
                    symbol_only,
                    exclude_tests,
                    limit: effective_limit,
                    json: machine_json,
                },
            )
        }
        Commands::Communities {
            min_size,
            limit,
            resolution,
            summary,
            max_members,
            path,
        } => {
            let effective_limit = if cli.unlimited { usize::MAX } else { limit };
            let effective_max_members = if cli.unlimited { 0 } else { max_members };
            commands::cmd_communities(
                &path,
                min_size,
                effective_limit,
                resolution,
                summary,
                effective_max_members,
                machine_json,
            )
        }
        Commands::ImpactDiff {
            since,
            staged,
            scope,
            path,
        } => commands::cmd_impact_diff(
            &path,
            since.as_deref(),
            staged,
            machine_json,
            scope.as_deref(),
        ),
        Commands::Scope {
            name,
            seeds,
            budget,
            agents,
            path,
        } => {
            if agents {
                commands::cmd_scope_agents(&path, &name, &seeds, budget)
            } else {
                commands::cmd_scope(&path, &name, &seeds, budget, machine_json)
            }
        }
        Commands::Config { action } => match action {
            ConfigAction::Get { key, path } => {
                commands::cmd_config_get(&find_project_root(&path), &key)
            }
            ConfigAction::Set { key, value, path } => {
                commands::cmd_config_set(&find_project_root(&path), &key, &value)
            }
        },
        Commands::Viz {
            anchor,
            mode,
            depth,
            format,
            full,
            scope,
            resolution,
            path,
        } => commands::cmd_viz(
            &path,
            anchor.as_deref(),
            depth,
            &format,
            &mode,
            machine_json,
            full,
            scope.as_deref(),
            resolution,
        ),
        #[cfg(feature = "view")]
        Commands::View {
            anchor,
            mode,
            depth,
            no_open,
            out,
            scope,
            resolution,
            path,
            editor,
        } => commands::cmd_view(
            &path,
            anchor.as_deref(),
            &mode,
            depth,
            !no_open,
            out.as_deref(),
            &editor,
            scope.as_deref(),
            resolution,
        ),
        Commands::Locate {
            symbol_pos,
            symbol,
            caller_of,
            format,
            show_context,
            path,
            limit,
        } => {
            let effective_limit = if cli.unlimited { usize::MAX } else { limit };
            // Precedence: `locate SYM [DIR]` (no flags) reads the first
            // positional as the symbol; with -s/-c the first positional is
            // the DIR. Giving both would be ambiguous — error instead of guessing.
            let (symbol, path) = if let Some(pos) = symbol_pos {
                if symbol.is_none() && caller_of.is_none() {
                    (Some(pos), path)
                } else if path == std::path::Path::new(".") {
                    (symbol, PathBuf::from(pos))
                } else {
                    return Err("locate: DIR given both as the first positional and as the second positional — keep only one".into());
                }
            } else {
                (symbol, path)
            };
            commands::cmd_locate(
                &path,
                symbol.as_deref(),
                caller_of.as_deref(),
                &format,
                effective_limit,
                show_context,
                machine_json,
            )
        }
        Commands::Status { path } => commands::cmd_status(&path, machine_json),
        Commands::Tree {
            path,
            depth,
            symbols,
            files,
            symbol_depth,
        } => commands::cmd_tree(
            &path,
            depth,
            symbol_depth,
            symbols,
            files,
            cli.unlimited,
            machine_json,
        ),
        Commands::Sync { path, gc, no_gc } => {
            commands::cmd_sync(&path, gc && !no_gc, cli.unlimited)
        }
        Commands::Watch {
            path,
            graph_sync,
            restore,
            sync,
        } => {
            #[cfg(feature = "watch")]
            {
                commands::cmd_watch(&path, graph_sync, restore, sync)
            }
            #[cfg(not(feature = "watch"))]
            {
                let _ = (path, graph_sync, restore, sync);
                Err("watch feature is not enabled in this build".into())
            }
        }
        Commands::Heal {
            path,
            propose,
            fix,
            gc,
            since,
            apply,
            watch,
            max_issues,
        } => {
            if let Some(id) = apply {
                commands::cmd_heal_apply(&path, &id)
            } else if let Some(watch_path) = watch {
                #[cfg(feature = "watch")]
                {
                    commands::cmd_heal_watch(&watch_path)
                }
                #[cfg(not(feature = "watch"))]
                {
                    let _ = watch_path;
                    Err("watch feature is not enabled in this build".into())
                }
            } else if let Some(ref git_ref) = since {
                commands::cmd_heal_scan_since(&path, propose, git_ref)
            } else {
                commands::cmd_heal_scan(
                    &path,
                    propose,
                    fix,
                    gc,
                    cli.unlimited,
                    machine_json && !propose && !gc && (!fix || cli.json),
                    max_issues,
                )
            }
        }
        Commands::CiCheck { path } => commands::cmd_ci_check(&path, machine_json),
        Commands::Doctor { path } => commands::cmd_doctor(&path, machine_json),
        Commands::Review {
            path,
            budget,
            since,
        } => {
            if let Some(ref git_ref) = since {
                commands::cmd_review_since(&path, budget, git_ref)
            } else {
                commands::cmd_review(&path, budget)
            }
        }
        Commands::Session {
            agent_id,
            task,
            files,
            status,
            path,
        } => commands::cmd_session(
            &path,
            &agent_id,
            &task,
            files.as_deref(),
            status.as_deref().unwrap_or("in_progress"),
        ),
        Commands::Licenses { path, out, full } => {
            commands::cmd_licenses(&path, out.as_deref(), full, machine_json)
        }
        Commands::Federation { action } => commands::cmd_federation(&action),
        Commands::Audit {
            path,
            lang,
            format,
            strict,
        } => commands::cmd_audit(&path, lang.as_deref(), &format, strict, machine_json),
        Commands::New { name, lang, path } => commands::cmd_new(&name, &lang, &path),
        Commands::Catalog => {
            println!(
                "Core navigation:
  read, tree --symbols, grep, locate, understand, ask, query, asm, impact-diff, findings

Project integration:
  init, new, gen, jobs, check, status, doctor, mcp, store

Optional Aden methodology (hidden from normal help):
  agents-md, overlay, kickoff, workflow, complete, heal, review, session, federation, emergency

Advanced graph/visualization compatibility:
  regen, query-adq, search, list, communities, viz, scope, config, sync, watch, suggest, diagnose"
            );
            if cfg!(feature = "view") {
                println!("  view, timeline");
            } else {
                println!("  view and timeline require a build with --features view");
            }
            println!(
                "
Prefer native project tools over Aden wrappers:
  lint, test, audit, ready, ci-check, licenses

Run `aden help <command>` for details."
            );
            Ok(())
        }
        Commands::Overlay { anchor, path } => commands::overlay::cmd_overlay(&path, &anchor),
        Commands::Kickoff {
            name,
            interactive,
            path,
        } => commands::cmd_kickoff(&name, interactive, &path),
        Commands::Workflow {
            template,
            from,
            out,
            path,
        } => commands::cmd_workflow(&template, from.as_deref(), out.as_deref(), &path),
        Commands::Mcp { action } => match action {
            McpAction::Install {
                platform,
                binary,
                project,
                scope,
                surface,
                preset,
                name,
                all,
                dry_run,
            } => {
                let platforms = platform.map_or_else(Vec::new, |p| vec![p]);
                mcp::run_install(
                    &platforms,
                    binary.as_deref(),
                    project.as_deref(),
                    scope.as_deref(),
                    surface.as_deref(),
                    preset.as_deref(),
                    name.as_deref(),
                    all,
                    dry_run,
                )
            }
            McpAction::Uninstall {
                platform,
                project,
                scope,
                name,
                preset,
                all,
                dry_run,
            } => {
                let platforms = platform.map_or_else(Vec::new, |p| vec![p]);
                mcp::run_uninstall(
                    &platforms,
                    project.as_deref(),
                    scope.as_deref(),
                    preset.as_deref(),
                    name.as_deref(),
                    all,
                    dry_run,
                )
            }
            McpAction::List { name, preset } => mcp::run_list(preset.as_deref(), name.as_deref()),
            McpAction::Serve { port, path } => mcp::run_http_server(&path, port),
            McpAction::Stdio { surface, project } => mcp::run_stdio(surface.as_deref(), project),
        },
        Commands::Store { action } => match action {
            StoreAction::Clean { path, scope, apply } => {
                commands::store::cmd_store_clean(&path, &scope, apply, machine_json)
            }
            StoreAction::Configure {
                path,
                portable,
                data_dir,
                reset,
            } => {
                if usize::from(portable) + usize::from(data_dir.is_some()) + usize::from(reset) != 1
                {
                    return Err(
                        "Choose exactly one of --portable, --data-dir PATH, or --reset".into(),
                    );
                }
                if !path.is_dir() {
                    return Err(
                        "Storage configuration requires an existing project directory".into(),
                    );
                }
                let root = aden_paths::resolve_root(&path);
                // Hold both the launch gate and existing writer exclusion while
                // selecting a different layout. A malformed old policy has no
                // trusted resolved store; configuration repair remains possible.
                let _configuration_guard = if aden_paths::try_project_dir(&root).is_ok() {
                    Some(indexer::generation_job::configuration_guard(&root)?)
                } else {
                    None
                };
                let config = (!reset).then_some(aden_paths::StorageConfig { portable, data_dir });
                aden_paths::write_storage_config(&root, config.as_ref())?;
                let directory = aden_paths::try_project_dir(&root)?;
                if machine_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "schema_version": 1,
                            "project": root,
                            "configuration": aden_paths::storage_config_file(&root),
                            "project_data": directory,
                            "store": aden_paths::store_dir(&root),
                            "data_moved": false,
                            "reset": reset,
                            "environment_override": std::env::var_os("ADEN_DATA_DIR").is_some()
                                || std::env::var_os("ADEN_STORE").is_some()
                        })
                    );
                } else {
                    println!("Project storage: {}", directory.display());
                    println!("Existing data was not moved or deleted.");
                    if std::env::var_os("ADEN_DATA_DIR").is_some()
                        || std::env::var_os("ADEN_STORE").is_some()
                    {
                        println!("An environment override takes precedence over project settings.");
                    }
                }
                Ok(())
            }
            StoreAction::Path { path } => commands::cmd_store_path(&path),
            StoreAction::List => commands::cmd_store_list(),
            StoreAction::Prune {
                dry_run,
                orphans_only,
                stale_days,
            } => commands::cmd_store_prune(dry_run, orphans_only, stale_days, machine_json),
            StoreAction::Migrate { path } => commands::cmd_store_migrate(&path),
        },
        Commands::Emergency { reason, ttl, path } => commands::cmd_emergency(&path, &reason, &ttl),
        Commands::Suggest { intent } => commands::cmd_suggest(&intent),
        Commands::Diagnose { path, format } => {
            let effective_format = if machine_json && format == "text" {
                "json".to_string()
            } else {
                format
            };
            commands::cmd_diagnose(&path, &effective_format)
        }
        #[cfg(feature = "view")]
        Commands::Timeline {
            path_arg,
            from,
            to,
            at,
            max,
            out,
            no_open,
        } => commands::cmd_timeline(
            &path_arg,
            from.as_deref(),
            to.as_deref(),
            at.as_deref(),
            max,
            out.as_deref(),
            !no_open,
        ),
        #[cfg(feature = "model-fetch")]
        Commands::Model { action } => match action {
            ModelAction::Fetch { force } => commands::cmd_model_fetch(force),
        },
    };
    if result.is_ok() {
        read_trace.success(matches.subcommand_name());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subcommands_do_not_shadow_global_shorthands() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let u_short = Cli::try_parse_from(["aden", "understand", "cmd_read", "-j"])
                    .expect("understand -j must parse");
                assert!(u_short.json && !u_short.human);

                let u_long = Cli::try_parse_from(["aden", "understand", "cmd_read", "--json"])
                    .expect("understand --json must parse");
                assert!(u_long.json && !u_long.human);

                let u_prefix = Cli::try_parse_from(["aden", "-j", "understand", "cmd_read"])
                    .expect("-j understand must parse");
                assert!(u_prefix.json && !u_prefix.human);

                let u_human = Cli::try_parse_from(["aden", "understand", "cmd_read", "--human"])
                    .expect("understand --human must parse");
                assert!(!u_human.json && u_human.human);

                assert!(
                    Cli::try_parse_from(["aden", "understand", "cmd_read", "-j", "--human"])
                        .is_err(),
                    "-j and --human must conflict on understand"
                );

                let lint_short =
                    Cli::try_parse_from(["aden", "lint", "-j"]).expect("lint -j must parse");
                assert!(lint_short.json);

                let list_flags = Cli::try_parse_from(["aden", "list", "-v", "-u"])
                    .expect("list -v -u must parse");
                assert!(list_flags.verbose && list_flags.unlimited);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
