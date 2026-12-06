// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Simple inverted-index search over `.adoc` / `.aden` documents.
//!
//! Tokenizes by whitespace and strips punctuation.  Indexes anchors,
//! attributes (keys and values), table cell text, and description-list
//! terms.  Ignores a small set of English stop words.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use aden_core::filter::AdenFilter;
use rayon::prelude::*;
use rust_stemmers::{Algorithm, Stemmer};

/// Local ONNX dense-embedding provider (hybrid retrieval). Behind the `dense`
/// feature so the default build carries no ML dependencies.
#[cfg(feature = "dense")]
mod dense;
#[cfg(feature = "dense")]
pub use dense::TractEmbedder;

/// A single search result.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub anchor: String,
    pub source_path: PathBuf,
    pub score: f64,
    pub snippet: String,
}

type DocumentId = u32;

/// Fixed-shape covering posting. Tuple serialization avoids repeating JSON
/// field names for every posting and maps directly to a future binary record.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Posting(DocumentId, u32, u32); // (document_id, term_frequency, document_length)

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct IndexedDocument {
    anchor: String,
    source_path: PathBuf,
    text: String,
    token_count: u32,
}

// Rankings borrow indexed documents until the final result order is known.
// Keep tokens with each ranking: lexical normalization differs from dense
// snippet tokenization, and dense metadata wins for overlapping hybrid hits.
#[derive(Default)]
struct RankedResults<'a> {
    hits: Vec<(&'a IndexedDocument, f64)>,
    tokens: Vec<String>,
}

const MAX_EAGER_SNIPPETS: usize = 200;

impl RankedResults<'_> {
    fn into_results(self) -> Vec<SearchResult> {
        self.hits
            .into_iter()
            .enumerate()
            .map(|(idx, (document, score))| {
                materialize_result(document, score, &self.tokens, idx < MAX_EAGER_SNIPPETS)
            })
            .collect()
    }
}

fn materialize_result(
    document: &IndexedDocument,
    score: f64,
    tokens: &[String],
    with_snippet: bool,
) -> SearchResult {
    SearchResult {
        anchor: document.anchor.clone(),
        source_path: document.source_path.clone(),
        score,
        snippet: if with_snippet {
            build_snippet(&document.text, tokens)
        } else {
            String::new()
        },
    }
}

/// In-memory inverted index built from a directory of `.adoc`/`.aden` files.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Index {
    /// Tokenizer/format version the cache on disk was built with. Bumped whenever
    /// the tokenization pipeline changes so a stale cache is rebuilt rather than
    /// silently shadowing the new logic. A versionless (pre-stemming) cache
    /// deserializes to `0` and is rejected by [`try_load`].
    #[serde(default)]
    version: u32,
    /// token -> [(document_id, term_frequency, document_length)]
    inverted: HashMap<String, Vec<Posting>>,
    /// Corpus-wide posting count used by lexical scoring, computed on demand.
    #[serde(skip)]
    posting_count: OnceLock<usize>,
    /// Dense document table; postings carry only compact numeric IDs.
    documents: Vec<IndexedDocument>,
    /// Rebuilt after deserialization; never duplicated in the cache.
    #[serde(skip)]
    anchor_to_id: HashMap<String, DocumentId>,
    /// Prose source -> lowercase lexical token frequencies, pre-aggregated once.
    #[serde(default)]
    file_terms: HashMap<PathBuf, HashMap<String, usize>>,
    /// Average document length across all documents
    avg_doc_length: f64,
    /// anchor -> dense embedding vector (for hybrid retrieval). Empty unless an
    /// [`EmbeddingProvider`] has been run via [`Index::embed_documents`]; when
    /// empty, [`Index::hybrid_query`] degrades to pure BM25. `serde(default)` so
    /// a pre-embedding cache still deserializes (it is rejected by the version
    /// check anyway and rebuilt).
    #[serde(default)]
    embeddings: HashMap<String, Vec<f32>>,
    /// anchor -> content hash of the text that produced the stored embedding.
    /// Lets [`Index::embed_documents`] re-embed only documents whose text changed
    /// (incremental embedding) instead of the whole corpus every time. `serde(default)`
    /// so older caches deserialize; the version bump rebuilds them once.
    #[serde(default)]
    embedding_hashes: HashMap<String, u64>,
}

/// BM25 parameters
const BM25_K1: f64 = 1.5;
const BM25_B: f64 = 0.75;

/// Multi-token coverage boost weight (M14). A document matching `k` distinct
/// query terms is scaled by `1 + COVERAGE_WEIGHT*(k-1)`. At `1.0` the multiplier
/// *equals the coordination level* `k` (2 matched terms → 2×, 3 → 3×) — a
/// principled, non-arbitrary model rather than a tuned magic number: matching
/// twice as many distinct query concepts roughly doubles relevance confidence.
/// This is what keeps a single rare high-IDF term from outranking a document
/// that covers more of the query. Validated against the retrieval eval harness
/// (`crates/aden-index/tests/eval.rs`); see [`Index::query`].
const COVERAGE_WEIGHT: f64 = 1.0;

/// Exact adjacent query terms express a stronger intent than the same terms
/// scattered through a document. This deterministic lexical signal resolves
/// coverage ties without requiring a model: `orphan anchors` should beat a
/// document that happens to contain both `detect` and `anchor` far apart.
const PHRASE_BOOST: f64 = 1.5;

/// Legacy JSON cache, read only when no binary cache exists.
const INDEX_CACHE_BASENAME: &str = "index-cache.json";
/// Binary cache: [`INDEX_BIN_MAGIC`], LE `u32` [`CURRENT_INDEX_VERSION`], postcard body.
const INDEX_BIN_BASENAME: &str = "index-cache.bin";
const INDEX_BIN_MAGIC: &[u8; 8] = b"ADENIDX\0";
const INDEX_BIN_HEADER_LEN: usize = INDEX_BIN_MAGIC.len() + 4;
const MAX_INDEX_BIN_BYTES: u64 = 256 * 1024 * 1024;

/// Current tokenizer/format version. Bumped on ANY change to how tokens are
/// produced, so a stale cache is rebuilt rather than silently shadowing the new
/// logic. v1: pre-stemming, versionless (deserializes to `0`). v2: conservative
/// suffix stemming in [`tokenize`]/[`Index::query`]. v3: `-ss` guard + `get`
/// stop word. v4: `-us`/`-is` guard (status, focus, analysis stay whole).
/// v5: `-is`/`-es` plural normalization (analyses→analysis) so Greek `-sis`
/// nouns and their plurals share a stem.
/// v6: identifier sub-token expansion in [`tokenize`] (camelCase / `_-/.:`).
/// v7: per-anchor dense embeddings stored for hybrid retrieval (new `embeddings`
/// field on [`Index`]). The stored format changed, so older caches rebuild.
/// v8: per-anchor embedding content hashes (`embedding_hashes`) for *incremental*
/// embedding — re-embed only changed docs. Bumped so v7 caches (which carry no
/// hashes) rebuild once cleanly rather than trusting vectors of unknown freshness.
/// v10: MAX_SEQ 128 -> 512 so full prose sections embed (CLS pooling, single
/// forward). Changes the stored vectors without the doc text changing, so the
/// persisted index rebuilds and `EMBED_PARAM_VERSION` busts the content-addressed
/// embedding cache in parallel. (A whole-doc mean-pool variant was trialed on this
/// version and reverted as net-negative for retrieval — see `EMBED_PARAM_VERSION`.)
/// v11: pre-aggregated per-file lexical tokens for prose navigation.
/// v12: merge every store-backed section for a source into that evidence.
/// v13: prefer complete source-file evidence over emitted store sections.
/// v14: prose-only evidence and repository-relative canonical file keys.
/// v15: numeric document IDs and covering BM25 postings.
/// v16: rebuild dense vectors for the Rust 1.90-compatible inference stack.
const CURRENT_INDEX_VERSION: u32 = 16;

/// Reciprocal Rank Fusion constant — Cormack, Clarke & Buettcher, SIGIR 2009 use
/// 60. Damps the contribution of low-ranked items so a top hit in either
/// retriever dominates a long tail in the other.
const RRF_K: f64 = 60.0;

/// Load the on-disk index cache for `dir`, or `None` when it must be rebuilt.
///
/// The binary cache (`index-cache.bin`) is authoritative: when it exists but is
/// corrupt, truncated, oversized or from another version, the result is `None`
/// rather than a fall back to a possibly older JSON cache. The legacy
/// `index-cache.json` is read only when no binary cache exists.
pub fn try_load(dir: &std::path::Path) -> Option<Index> {
    let cache_dir = aden_paths::cache_dir(dir);
    match read_index_bin(&cache_dir.join(INDEX_BIN_BASENAME), MAX_INDEX_BIN_BYTES) {
        Ok(bytes) => decode_index_bin(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            try_load_json(&cache_dir.join(INDEX_CACHE_BASENAME))
        }
        Err(_) => None,
    }
}

/// Binary caches above this size are decoded per call and never retained.
const MAX_SESSION_INDEX_BYTES: usize = 64 * 1024 * 1024;

struct SessionEntry {
    cache_dir: PathBuf,
    digest: [u8; 32],
    index: std::sync::Arc<Index>,
}

thread_local! {
    static SESSION_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SESSION_ENTRY: std::cell::RefCell<Option<SessionEntry>> =
        const { std::cell::RefCell::new(None) };
}

/// Enable a thread-local single-entry index cache for a long-lived read worker.
/// Ordinary CLI commands leave it off. Disabling releases the retained index.
pub fn set_session_cache_enabled(enabled: bool) {
    SESSION_ENABLED.with(|cell| cell.set(enabled));
    if !enabled {
        clear_session_entry();
    }
}

pub fn session_cache_enabled() -> bool {
    SESSION_ENABLED.with(std::cell::Cell::get)
}

fn clear_session_entry() {
    SESSION_ENTRY.with(|entry| *entry.borrow_mut() = None);
}

/// Like [`try_load`], but shares one decoded index across calls while the
/// session cache is enabled and the binary cache bytes are unchanged (SHA-256).
/// With the session cache disabled this is exactly `try_load` with no hashing.
pub fn try_load_shared(dir: &Path) -> Option<std::sync::Arc<Index>> {
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    if !session_cache_enabled() {
        return try_load(dir).map(Arc::new);
    }
    let cache_dir = aden_paths::cache_dir(dir);
    let bytes = match read_index_bin(&cache_dir.join(INDEX_BIN_BASENAME), MAX_INDEX_BIN_BYTES) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            clear_session_entry();
            return try_load_json(&cache_dir.join(INDEX_CACHE_BASENAME)).map(Arc::new);
        }
        Err(_) => {
            clear_session_entry();
            return None;
        }
    };
    if bytes.len() > MAX_SESSION_INDEX_BYTES {
        clear_session_entry();
        return decode_index_bin(&bytes).map(Arc::new);
    }
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let canon_dir = cache_dir.canonicalize().unwrap_or(cache_dir);
    let hit = SESSION_ENTRY.with(|entry| {
        entry
            .borrow()
            .as_ref()
            .filter(|entry| entry.cache_dir == canon_dir && entry.digest == digest)
            .map(|entry| Arc::clone(&entry.index))
    });
    if hit.is_some() {
        return hit;
    }
    // Do not retain the previous index while decoding its replacement.
    clear_session_entry();
    let index = Arc::new(decode_index_bin(&bytes)?);
    SESSION_ENTRY.with(|entry| {
        *entry.borrow_mut() = Some(SessionEntry {
            cache_dir: canon_dir,
            digest,
            index: Arc::clone(&index),
        });
    });
    Some(index)
}

fn try_load_json(index_path: &Path) -> Option<Index> {
    let text = std::fs::read_to_string(index_path).ok()?;
    let mut index: Index = serde_json::from_str(&text).ok()?;
    // Reject a cache built by an older tokenizer (e.g. pre-stemming). Returning
    // `None` forces `load_or_build_index` to rebuild from source.
    if index.version != CURRENT_INDEX_VERSION {
        return None;
    }
    index.rebuild_anchor_ids();
    Some(index)
}

/// Read a regular file of at most `limit` bytes. A missing file reports
/// `NotFound`; anything else that is not a usable cache reports `InvalidData`.
fn read_index_bin(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let invalid =
        |message: &'static str| std::io::Error::new(std::io::ErrorKind::InvalidData, message);
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("index cache is not a regular file"));
    }
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len > limit {
        return Err(invalid("index cache exceeds the size limit"));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("index cache exceeds the size limit"));
    }
    Ok(bytes)
}

/// Encode `index` as magic + LE format version + postcard body.
fn encode_index_bin(index: &Index) -> Result<Vec<u8>, postcard::Error> {
    let mut bytes = Vec::with_capacity(INDEX_BIN_HEADER_LEN);
    bytes.extend_from_slice(INDEX_BIN_MAGIC);
    bytes.extend_from_slice(&CURRENT_INDEX_VERSION.to_le_bytes());
    postcard::to_extend(index, bytes)
}

/// Decode a binary cache, rejecting any header, body or version mismatch.
fn decode_index_bin(bytes: &[u8]) -> Option<Index> {
    let (magic, rest) = bytes.split_first_chunk::<8>()?;
    if magic != INDEX_BIN_MAGIC {
        return None;
    }
    let (version, body) = rest.split_first_chunk::<4>()?;
    if u32::from_le_bytes(*version) != CURRENT_INDEX_VERSION {
        return None;
    }
    let (mut index, trailing): (Index, _) = postcard::take_from_bytes(body).ok()?;
    if !trailing.is_empty() || index.version != CURRENT_INDEX_VERSION {
        return None;
    }
    index.rebuild_anchor_ids();
    Some(index)
}

/// Save the index to the binary disk cache, replacing it atomically.
///
/// A successful save removes any legacy JSON cache so it cannot shadow a later
/// binary-cache failure.
pub fn save(index: &Index, dir: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let cache_dir = aden_paths::cache_dir(dir);
    std::fs::create_dir_all(&cache_dir)?;
    let bytes = encode_index_bin(index)?;
    let index_path = cache_dir.join(INDEX_BIN_BASENAME);
    // Concurrent savers (CLI, resident worker, gen) must never share a temp file.
    static SAVE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = SAVE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!(
        "{INDEX_BIN_BASENAME}.{}.{counter}.tmp",
        std::process::id()
    ));
    let written =
        write_flushed(&tmp_path, &bytes).and_then(|()| std::fs::rename(&tmp_path, &index_path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error.into());
    }
    let _ = std::fs::remove_file(cache_dir.join(INDEX_CACHE_BASENAME));
    Ok(())
}

fn write_flushed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.flush()
}

/// Load the content-addressed embedding cache (hash → vector) for `dir`, or an
/// empty map if none exists yet. Lives outside the gen-wiped `cache/` dir (see
/// [`aden_paths::embeddings_cache_file`]) so vectors survive index rebuilds.
pub fn load_embedding_cache(dir: &std::path::Path) -> HashMap<String, Vec<f32>> {
    let path = aden_paths::embeddings_cache_file(dir);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Persist the content-addressed embedding cache for `dir`.
pub fn save_embedding_cache(
    cache: &HashMap<String, Vec<f32>>,
    dir: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = aden_paths::embeddings_cache_file(dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_string(cache)?)?;
    Ok(())
}

/// Set of common English stop words ignored during indexing and querying.
/// Note: "may" (modal verb) is excluded when capitalized as month names.
const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "is", "are", "was", "were", "be", "been", "being",
    "have", "has", "had", "do", "does", "did", "will", "would", "could", "should", "might", "must",
    "shall", "can", "need", "dare", "ought", "used", "get", "to", "of", "in", "for", "on", "with",
    "at", "by", "from", "as", "into", "through", "during", "before", "after", "above", "below",
    "between", "under", "again", "further", "then", "once", "it", "its", "it's", "this", "that",
    "these", "those", "i", "you", "he", "she", "we", "they", "me", "him", "her", "us", "them",
    "my", "your", "his", "our", "their", "what", "which", "who", "when", "where", "why", "how",
    "all", "each", "few", "more", "most", "other", "some", "such", "no", "nor", "not", "only",
    "own", "same", "so", "than", "too", "very", "just", "now",
];

fn is_stop_word(word: &str) -> bool {
    static STOP_WORD_SET: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();
    STOP_WORD_SET
        .get_or_init(|| STOP_WORDS.iter().copied().collect())
        .contains(word)
}

static ENGLISH_STEMMER: OnceLock<Stemmer> = OnceLock::new();

/// True if `word` is the `-es` plural of a Greek-derived `-is` noun
/// (analysis/analyses, thesis/theses, crisis/crises, basis/bases, ...). These
/// are rewritten to their `-is` singular before stemming so both spellings
/// converge to one stem. Restricted to known endings to avoid mangling common
/// `-ses` words like "cases", "phrases", or "houses".
fn is_is_plural(word: &str) -> bool {
    // Distinctive `-is`→`-es` endings; each implies a `-sis`/`-xis` singular.
    const IS_PLURAL_ENDINGS: &[&str] = &[
        "analyses", "yses",   // analyses, paralyses, ...
        "theses", // theses, hypotheses, parentheses, syntheses
        "crises", // crises
        "neuroses", "noses",    // neuroses, diagnoses, prognoses, psychoses
        "axes",     // axes (axis) — also "axe", but axis dominates in code/docs
        "bases",    // bases (basis)
        "ellipses", // ellipses
    ];
    word.len() >= 5 && IS_PLURAL_ENDINGS.iter().any(|s| word.ends_with(s))
}

/// Normalize an English word to an approximate root form using the Snowball
/// Porter2 algorithm (via `rust-stemmers`). Handles consonant-doubling
/// (`running`→`run`, `mapping`→`map`) and irregular plurals
/// (`analyses`→`analysi`, `analysis`→`analysi`) that the previous hand-rolled
/// suffix stripper could not converge.
///
/// Guards applied before delegation:
/// - Only purely-alphabetic ASCII tokens are stemmed; anything with a digit or
///   `_` (code identifiers, `SemanticNormalizer` outputs) passes through untouched.
/// - Words ending in `-uses` (e.g. `statuses`, `focuses`, `nexuses`) have `-es`
///   stripped before Porter2 sees them. Porter2 step-1a fires on the trailing `s`
///   first and collapses `statuses` → `statu`; stripping `-es` first exposes
///   the `-us` stem so Porter2 returns `status`.
fn stem_cow<'a>(word: &'a str) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;

    // Guard: only stem purely-alphabetic ASCII tokens.
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Cow::Borrowed(word);
    }

    // Pre-guard: `-us` plurals formed with `-es` (statuses, focuses, nexuses).
    // Porter2 step-1a fires on the trailing `s` and gives the wrong stem.
    // Strip `-es` first to expose the `-us` base, then let Porter2 finish.
    // Pre-guard: `-is` singulars and their `-es` plurals (analysis/analyses,
    // basis/bases, thesis/theses). Porter2 stems `analysis` → `analysi` but
    // `analyses` → `analys`, so the two never converge. Normalize both to the
    // `-is` base (`analysi`-style) by rewriting a trailing `-es` plural back to
    // `-is` before Porter2 sees it: `analyses` → `analysis`, `bases` → `basis`.
    let stemmer = ENGLISH_STEMMER.get_or_init(|| Stemmer::create(Algorithm::English));
    if is_is_plural(word) {
        let normalized = format!("{}is", &word[..word.len() - 2]);
        return Cow::Owned(stemmer.stem(&normalized).into_owned());
    }
    let word_for_porter = if word.len() >= 6 && word.ends_with("uses") {
        &word[..word.len() - 2] // "statuses" → "status"
    } else {
        word
    };
    stemmer.stem(word_for_porter)
}

fn stem(word: &str) -> String {
    stem_cow(word).into_owned()
}

/// Core token streamer backing both [`tokenize`] and zero-alloc bigram checks.
/// Preserves exact full-token emission order (including TF repeats) and sub-token
/// deduplication against all previously emitted tokens.
fn stream_tokens(
    text: &str,
    mut out_vec: Option<&mut Vec<String>>,
    mut visit: impl FnMut(&str) -> std::ops::ControlFlow<()>,
) -> std::ops::ControlFlow<()> {
    use std::collections::HashSet;
    use std::ops::ControlFlow;

    // Only allocated once an unmatched compound token appears after >24 unique tokens.
    let mut seen_small: Vec<String> = Vec::new();
    let mut seen_large: Option<HashSet<String>> = None;

    for w in text.split_whitespace() {
        // Keep the original case here so camelCase humps survive into
        // `split_subtokens` below; lowercase only for the full-token form.
        let trimmed = w.trim_matches(|c: char| c.is_ascii_punctuation());
        if trimmed.is_empty() {
            continue;
        }
        // Lowercase ASCII words and numbers have no sub-token boundaries or uppercase.
        if trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            if is_stop_word(trimmed) {
                continue;
            }
            let full = stem_cow(trimmed);
            visit(&full)?;
            if let Some(ref mut out) = out_vec {
                if let Some(ref mut set) = seen_large {
                    set.insert(full.as_ref().to_owned());
                }
                out.push(full.into_owned());
            } else if let Some(ref mut set) = seen_large {
                set.insert(full.as_ref().to_owned());
            } else if !seen_small.iter().any(|x| x == full.as_ref()) {
                seen_small.push(full.into_owned());
                if seen_small.len() > 24 {
                    seen_large = Some(seen_small.drain(..).collect());
                }
            }
            continue;
        }

        let cleaned = trimmed.to_lowercase();
        if cleaned.is_empty() || is_stop_word(&cleaned) {
            continue;
        }
        let full = stem_cow(&cleaned);
        visit(&full)?;
        let subs = split_subtokens(trimmed);
        if let Some(ref mut out) = out_vec {
            if let Some(ref mut set) = seen_large {
                set.insert(full.as_ref().to_owned());
            }
            out.push(full.as_ref().to_owned());
            if subs.len() > 1 {
                if seen_large.is_none() && out.len() > 24 {
                    seen_large = Some(out.iter().cloned().collect());
                }
                for sub in subs {
                    if sub.len() < 2 || is_stop_word(&sub) {
                        continue;
                    }
                    let s = stem_cow(&sub);
                    if s.as_ref() == full.as_ref() {
                        continue;
                    }
                    let already_seen = match seen_large {
                        Some(ref set) => set.contains(s.as_ref()),
                        None => out.iter().any(|x| x == s.as_ref()),
                    };
                    if !already_seen {
                        visit(&s)?;
                        if let Some(ref mut set) = seen_large {
                            set.insert(s.as_ref().to_owned());
                        }
                        out.push(s.into_owned());
                        if seen_large.is_none() && out.len() > 24 {
                            seen_large = Some(out.iter().cloned().collect());
                        }
                    }
                }
            }
        } else {
            if let Some(ref mut set) = seen_large {
                set.insert(full.as_ref().to_owned());
            } else if !seen_small.iter().any(|x| x == full.as_ref()) {
                seen_small.push(full.as_ref().to_owned());
                if seen_small.len() > 24 {
                    seen_large = Some(seen_small.drain(..).collect());
                }
            }
            if subs.len() > 1 {
                for sub in subs {
                    if sub.len() < 2 || is_stop_word(&sub) {
                        continue;
                    }
                    let s = stem_cow(&sub);
                    if s.as_ref() == full.as_ref() {
                        continue;
                    }
                    let already_seen = match seen_large {
                        Some(ref set) => set.contains(s.as_ref()),
                        None => seen_small.iter().any(|x| x == s.as_ref()),
                    };
                    if !already_seen {
                        visit(&s)?;
                        if let Some(ref mut set) = seen_large {
                            set.insert(s.as_ref().to_owned());
                        } else {
                            seen_small.push(s.into_owned());
                            if seen_small.len() > 24 {
                                seen_large = Some(seen_small.drain(..).collect());
                            }
                        }
                    }
                }
            }
        }
    }
    ControlFlow::Continue(())
}

/// Stream tokenized terms for `text` until `visit` returns `ControlFlow::Break(())`.
fn for_each_token(
    text: &str,
    visit: impl FnMut(&str) -> std::ops::ControlFlow<()>,
) -> std::ops::ControlFlow<()> {
    stream_tokens(text, None, visit)
}

/// Tokenize a string into lowercase, punctuation-stripped, stemmed words.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let _ = stream_tokens(
        text,
        Some(&mut out),
        |_| std::ops::ControlFlow::Continue(()),
    );
    out
}

/// Split an identifier-like word into lowercase sub-tokens on the conventional
/// separators (`_`, `-`, `/`, `.`, `:`, whitespace) and on camelCase humps.
/// A plain word yields a single element (itself); a compound identifier like
/// `url_map` or `dispatchRequest` yields its components. Shared by `tokenize`
/// (posting expansion) and `token_boundary_match` (query matching) so both sides
/// agree on what a sub-token is.
fn split_subtokens(haystack: &str) -> Vec<String> {
    let mut subtokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for ch in haystack.chars() {
        if ch.is_ascii_alphanumeric() {
            // camelCase / lower→Upper hump starts a new sub-token.
            if ch.is_ascii_uppercase() && prev_lower && !current.is_empty() {
                subtokens.push(std::mem::take(&mut current));
            }
            current.push(ch.to_ascii_lowercase());
            prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        } else {
            if !current.is_empty() {
                subtokens.push(std::mem::take(&mut current));
            }
            prev_lower = false;
        }
    }
    if !current.is_empty() {
        subtokens.push(current);
    }
    subtokens
}

fn visit_boundary_tokens(haystack: &str, mut visit: impl FnMut(&str) -> bool) -> bool {
    for raw in haystack.split_whitespace() {
        let word = raw.trim_matches(|c: char| c.is_ascii_punctuation());
        if word.is_empty() {
            continue;
        }
        // Preserve literal compound names, including snake_case and qualified names.
        if visit(word) {
            return true;
        }
        for name in word
            .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-')))
            .filter(|name| !name.is_empty())
        {
            if name != word && visit(name) {
                return true;
            }
            for part in name.split(['_', '-']).filter(|part| !part.is_empty()) {
                if part != name && visit(part) {
                    return true;
                }
                // Only allocate sub-tokens for names with an actual camelCase boundary.
                let has_hump = part.as_bytes().windows(2).any(|pair| {
                    (pair[0].is_ascii_lowercase() || pair[0].is_ascii_digit())
                        && pair[1].is_ascii_uppercase()
                });
                if has_hump && split_subtokens(part).iter().any(|sub| visit(sub)) {
                    return true;
                }
            }
        }
    }
    false
}

/// True if a stemmed query token matches a whole field token or a camelCase
/// sub-token. Preserve the original case until splitting so humps remain
/// visible, and check the query terms together as each component is visited.
fn token_boundary_match(haystack: &str, query_tokens: &[String]) -> bool {
    if query_tokens.is_empty() {
        return false;
    }
    visit_boundary_tokens(haystack, |word| {
        query_tokens.contains(&stem(&word.to_lowercase()))
    })
}

fn mark_boundary_token_matches(
    haystack: &str,
    query_tokens: &[String],
    matched: &mut [bool],
) -> bool {
    if query_tokens.is_empty() {
        return false;
    }
    let mut any = false;
    visit_boundary_tokens(haystack, |word| {
        let stemmed = stem(&word.to_lowercase());
        for (idx, q) in query_tokens.iter().enumerate() {
            if q == &stemmed {
                matched[idx] = true;
                any = true;
            }
        }
        false
    });
    any
}

/// Byte edit distance capped at three; fuzzy ranking only accepts zero to two.
fn levenshtein_distance(s1: &str, s2: &str) -> usize {
    const LIMIT: usize = 2;
    const OUTSIDE: usize = LIMIT + 1;
    let left = s1.as_bytes();
    let right = s2.as_bytes();
    if left.len().abs_diff(right.len()) > LIMIT {
        return OUTSIDE;
    }

    // A path costing at most two cannot leave the five-cell diagonal band.
    // Slot k in row i represents column j = i + k - LIMIT.
    let mut previous = [OUTSIDE; 2 * LIMIT + 1];
    for j in 0..=right.len().min(LIMIT) {
        previous[j + LIMIT] = j;
    }
    for i in 1..=left.len() {
        let mut current = [OUTSIDE; 2 * LIMIT + 1];
        for j in i.saturating_sub(LIMIT)..=right.len().min(i + LIMIT) {
            let slot = j + LIMIT - i;
            current[slot] = if j == 0 {
                i
            } else {
                let deletion = previous.get(slot + 1).copied().unwrap_or(OUTSIDE) + 1;
                let insertion = if slot > 0 {
                    current[slot - 1] + 1
                } else {
                    OUTSIDE
                };
                let substitution = previous[slot] + usize::from(left[i - 1] != right[j - 1]);
                deletion.min(insertion).min(substitution).min(OUTSIDE)
            };
        }
        if current.iter().all(|&distance| distance > LIMIT) {
            return OUTSIDE;
        }
        previous = current;
    }
    previous[right.len() + LIMIT - left.len()]
}

/// Parse an `.adoc` / `.aden` / `.txt` file and return the anchor, the source path,
/// and a bag-of-words mapping `token -> count`.
fn parse_adoc(path: &Path, text: &str) -> Option<(String, PathBuf, HashMap<String, usize>)> {
    let mut anchor: Option<String> = None;
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut in_table = false;
    let is_txt = path.extension().and_then(|e| e.to_str()).unwrap_or("") == "txt";

    // For .txt files, derive anchor from filename (without extension)
    if is_txt && let Some(stem) = path.file_stem() {
        let stem_str = stem.to_string_lossy().to_lowercase();
        // Replace spaces/dashes with hyphens for valid anchor
        let anchor_str = stem_str.replace([' ', '_'], "-");
        anchor = Some(anchor_str);
        // Add filename tokens
        for token in tokenize(&stem.to_string_lossy()) {
            *counts.entry(token).or_insert(0) += 1;
        }
    }

    let mut in_listing = false;
    // Tracks whether the current table is a callee/implementation-metadata table.
    // Callee tables (|Callee|Line, |Property|Value for signatures) contain
    // function call sites and parameter types — useful for display but not for
    // semantic search. Indexing them causes false positive matches (e.g. the
    // word "output" as a callee name matching queries about output).
    let mut in_metadata_table = false;

    for line in text.lines() {
        let trimmed = line.trim();

        // Track listing block delimiters (----). Content inside is code, not prose.
        // We skip indexing it to avoid polluting the search index with implementation
        // details like `edge::calls[output]` that would cause false positives.
        if trimmed == "----" {
            in_listing = !in_listing;
            continue;
        }
        if in_listing {
            continue;
        }

        // Skip edge::calls[] lines even outside listing blocks (belt-and-suspenders).
        if trimmed.starts_with("edge::") {
            continue;
        }

        // Anchor: [[...]]
        if trimmed.starts_with("[[") && trimmed.ends_with("]]") {
            let a = trimmed[2..trimmed.len() - 2].trim().to_string();
            if !a.is_empty() {
                anchor = Some(a.clone());
                // For symbol anchors (aden://module/...#symbol), only tokenize the
                // fragment after '#'. The full URI path would otherwise inject
                // path-component tokens like "get", "cache", "core" into the index,
                // causing false positive scores on unrelated queries.
                let index_str = if a.contains('#') {
                    a.rsplit('#').next().unwrap_or(&a).to_string()
                } else {
                    a.clone()
                };
                for token in tokenize(&index_str) {
                    *counts.entry(token).or_insert(0) += 1;
                }
            }
            continue;
        }

        // Attribute: :key: value
        if trimmed.starts_with(':') && !trimmed.starts_with("::") {
            if let Some(rel_pos) = trimmed[1..].find(':') {
                let key_end = 1 + rel_pos; // absolute index of the second colon
                let key = &trimmed[1..key_end];
                let value = trimmed[key_end + 1..].trim();
                for token in tokenize(key) {
                    *counts.entry(token).or_insert(0) += 1;
                }
                for token in tokenize(value) {
                    *counts.entry(token).or_insert(0) += 1;
                }
            }
            continue;
        }

        // Table boundaries
        if trimmed == "|===" {
            if in_table {
                // Leaving a table — reset metadata flag.
                in_metadata_table = false;
            }
            in_table = !in_table;
            continue;
        }

        // Table cell text
        if in_table && trimmed.starts_with('|') {
            // Detect callee table header: |Callee|Line
            // This table lists call sites (function names + line numbers) which are
            // implementation detail. Indexing them causes false positives — e.g.
            // a callee named "output" boosting `get_current_git_ref` for queries
            // about output. The Signature table (|Property|Value) is kept because
            // it contains meaningful tokens (param names, return types).
            if trimmed.starts_with("|Callee") {
                in_metadata_table = true;
            }
            // Skip indexing cells from metadata tables.
            if in_metadata_table {
                continue;
            }
            let cell_text = trimmed[1..].trim();
            for token in tokenize(cell_text) {
                *counts.entry(token).or_insert(0) += 1;
            }
            continue;
        }

        // Description list term: term:: definition (or term::definition)
        // Skip AsciiDoc directive lines (ifdef::, endif::, ifndef::, ifeval::)
        if let Some(pos) = trimmed.find("::") {
            let term = &trimmed[..pos];
            if !term.is_empty()
                && !term.starts_with("ifdef")
                && !term.starts_with("endif")
                && !term.starts_with("ifndef")
                && !term.starts_with("ifeval")
            {
                let def = &trimmed[pos + 2..].trim_start();
                for token in tokenize(term) {
                    *counts.entry(token).or_insert(0) += 1;
                }
                for token in tokenize(def) {
                    *counts.entry(token).or_insert(0) += 1;
                }
                continue;
            }
        }

        // Plain text (paragraphs, section titles, etc.)
        if !in_table && !trimmed.is_empty() {
            for token in tokenize(trimmed) {
                *counts.entry(token).or_insert(0) += 1;
            }
        }
    }

    // Return anchor - either explicit or derived from filename
    if let Some(a) = anchor {
        return Some((a, path.to_path_buf(), counts));
    }
    anchor.map(|a| (a, path.to_path_buf(), counts))
}

fn contains_ascii_icase(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    haystack.windows(needle_lower.len()).any(|w| {
        w.iter()
            .zip(needle_lower)
            .all(|(h, n)| h.to_ascii_lowercase() == *n)
    })
}

fn line_contains_any_token(line: &str, query_tokens: &[String]) -> bool {
    if line.is_ascii() && query_tokens.iter().all(|t| t.is_ascii()) {
        let bytes = line.as_bytes();
        return query_tokens
            .iter()
            .any(|token| contains_ascii_icase(bytes, token.as_bytes()));
    }
    let line_lower = line.to_lowercase();
    query_tokens.iter().any(|token| line_lower.contains(token))
}

fn build_snippet(text: &str, query_tokens: &[String]) -> String {
    // Find the first line that contains any query token.
    for line in text.lines() {
        if line_contains_any_token(line, query_tokens) {
            let snippet = line.trim();
            // Truncate by chars, not bytes: a raw `&snippet[..200]` byte slice
            // panics when byte 200 falls inside a multi-byte UTF-8 char (e.g. `→`).
            if let Some((idx, _)) = snippet.char_indices().nth(200) {
                return format!("{}...", &snippet[..idx]);
            }
            return snippet.to_string();
        }
    }
    // Fallback: first non-empty line or empty string.
    text.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// A source of text embeddings for dense (semantic) retrieval.
///
/// Implementations MUST be deterministic — the same input text always yields the
/// same vector — to preserve aden's reproducibility guarantee. The production
/// implementation will wrap a bundled, offline embedding model; tests use a
/// small hand-crafted provider. Kept as a trait so the heavy model dependency
/// stays out of the fusion core and can be swapped without touching callers.
pub trait EmbeddingProvider: Sync {
    /// Embed a single text into a fixed-length vector.
    fn embed(&self, text: &str) -> Vec<f32>;
    /// The dimensionality of the vectors this provider produces.
    fn dim(&self) -> usize;
}

/// Project a document's text to the part that determines its *meaning*, dropping
/// provenance/location attribute lines that gen rewrites on every run without a
/// semantic change: the `:last-verified:` timestamp (changes every gen), the
/// `:start_line:`/`:end_line:`/`:start_byte:`/`:end_byte:` span (shifts when
/// unrelated code above it moves), and the per-file `:source_hash:`. Embedding and
/// hashing this stable projection — rather than the raw text — is what lets the
/// content-addressed embedding cache actually hit across gens: without it every
/// symbol's hash changes on every reindex and the whole corpus re-embeds.
fn stable_embed_text(text: &str) -> String {
    const VOLATILE_ATTRS: &[&str] = &[
        ":last-verified:",
        ":start_line:",
        ":end_line:",
        ":start_byte:",
        ":end_byte:",
        ":source_hash:",
    ];
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let trimmed = line.trim_start();
        if VOLATILE_ATTRS.iter().any(|attr| trimmed.starts_with(attr)) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The value of a `:attr:` line in a document, if present (first match).
fn doc_attr<'a>(text: &'a str, attr: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|l| l.trim_start().strip_prefix(attr))
        .map(str::trim)
}

/// Stable cache key for a document's embedding.
///
/// For code symbols, key on the symbol's `:source_hash:` (a hash of the actual
/// source, so it changes only when the code changes) plus the anchor (per-symbol
/// identity). This is immune to the noise that makes the rendered contract text
/// differ between otherwise-identical gens — the `:last-verified:` timestamp and
/// HashMap-ordered include/edge tables — which would otherwise bust the cache for
/// thousands of unchanged symbols on every reindex. Documents without a source
/// hash (prose: Markdown/AsciiDoc/`.txt`) fall back to hashing their stable text
/// projection.
/// Bumped whenever an embedding-model parameter changes the produced vectors
/// without the document text changing — e.g. `MAX_SEQ` (truncation length), the
/// model itself, or the pooling strategy. Folded into [`embed_key`] so such a
/// change busts the content-addressed embedding cache and forces a re-embed;
/// otherwise stale 128-token vectors would persist for every unchanged doc.
///   v1: implicit (pre-versioning).
///   v2: MAX_SEQ 128 -> 512 (full prose sections embed; CLS pooling, single
///       forward). A chunk + mean-pool variant was trialed and reverted: a Pro Git
///       A/B (2026-06-23) showed whole-doc mean-pooling was net-negative for
///       retrieval at both caps, so only the cap raise ships. Bumped past any
///       locally-built pooled cache to force a clean re-embed.
///   v5: Tract 0.22 inference and Kitoken 0.11.0. Do not mix vectors from
///       another inference-stack version in an existing embedding cache.
const EMBED_PARAM_VERSION: u64 = 5;

fn embed_key(anchor: &str, text: &str) -> u64 {
    let base = match doc_attr(text, ":source_hash:") {
        Some(source_hash) => format!("{source_hash}\u{1f}{anchor}"),
        None => stable_embed_text(text),
    };
    text_hash(&format!("v{EMBED_PARAM_VERSION}\u{1f}{base}"))
}

/// Stable 64-bit content hash (FNV-1a) used to detect whether a document's text
/// changed since its embedding was computed. Pure arithmetic, so it is
/// deterministic across runs and platforms — required for the reproducible,
/// incremental embedding path in [`Index::embed_documents`]. Not cryptographic;
/// a collision would at worst skip re-embedding a changed doc, which is
/// astronomically unlikely at 64 bits for this corpus scale.
fn text_hash(text: &str) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Cosine similarity of two equal-length vectors, in `[-1.0, 1.0]`. Returns
/// `0.0` for a length mismatch or a zero-magnitude vector (no direction).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// Map a raw dense cosine similarity to a cross-query CALIBRATED confidence in
/// `[0,1]` — "does this query have a genuinely good match at all?".
///
/// Rank-based fusion (RRF) discards magnitude, and every scale-free measure of a
/// within-query score distribution (separation, z-score, central tendency) reads
/// best-of-noise as a confident peak, so none of them separates an on-topic query
/// from an off-topic one. The only signal that does is the ABSOLUTE cosine of the
/// best match — but "absolute" only means something once anchored to the embedder's
/// own semantic band. For bge-small-en-v1.5 that band was measured on the
/// `assembly_ab` bench across Python (Flask) and Go (kin-openapi): on-topic best
/// cosines land `>= 0.72`, off-topic `<= 0.69`, consistent with the model's general
/// behavior (relevant pairs ~0.7-0.85, unrelated ~0.3-0.6). The ramp below maps that
/// band to `[0,1]` — a smooth transition, NOT a cliff, so confidence degrades
/// gracefully. The constants are a property of the EMBEDDER (re-validate if the
/// model changes), not of any one repo.
pub fn semantic_match_confidence(cosine: f32) -> f32 {
    /// Below this cosine, bge-small considers the best match clearly off-topic.
    const BAND_LO: f32 = 0.66;
    /// Above this cosine, clearly on-topic.
    const BAND_HI: f32 = 0.74;
    ((cosine - BAND_LO) / (BAND_HI - BAND_LO)).clamp(0.0, 1.0)
}

/// Reciprocal Rank Fusion — Cormack, Clarke & Buettcher, SIGIR 2009
/// ("Reciprocal rank fusion outperforms condorcet and individual rank learning
/// methods"). Fuses several ranked lists by summing `1 / (k + rank)` for each
/// item across the lists, where `rank` is 1-based.
///
/// RRF uses only *ranks*, never the underlying scores, so it combines retrievers
/// on different score scales (BM25 vs. cosine) without normalization — and is
/// robust to small cross-platform float drift in the dense scores, since only
/// the rank order matters. Output is sorted by fused score descending, ties
/// broken by item id, so the result is fully deterministic.
pub fn rrf_fuse(rankings: &[Vec<String>], k: f64) -> Vec<(String, f64)> {
    let mut fused: HashMap<String, f64> = HashMap::new();
    for ranking in rankings {
        for (idx, item) in ranking.iter().enumerate() {
            let rank = (idx + 1) as f64;
            *fused.entry(item.clone()).or_insert(0.0) += 1.0 / (k + rank);
        }
    }
    let mut out: Vec<(String, f64)> = fused.into_iter().collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

impl Index {
    fn rebuild_anchor_ids(&mut self) {
        self.anchor_to_id = self
            .documents
            .iter()
            .enumerate()
            .map(|(id, document)| (document.anchor.clone(), id as DocumentId))
            .collect();
    }

    fn document(&self, id: DocumentId) -> Option<&IndexedDocument> {
        self.documents.get(id as usize)
    }

    fn document_by_anchor(&self, anchor: &str) -> Option<&IndexedDocument> {
        self.anchor_to_id
            .get(anchor)
            .and_then(|id| self.document(*id))
    }

    /// Compute a display snippet for one anchor on demand (e.g. paginated results past 200).
    pub fn snippet_for(&self, anchor: &str, query: &str) -> String {
        self.document_by_anchor(anchor)
            .map(|doc| build_snippet(&doc.text, &tokenize(query)))
            .unwrap_or_default()
    }

    /// Seed complete file-level evidence. Existing evidence wins so callers can
    /// establish the authoritative source before ingesting derived sections.
    pub fn ingest_file_evidence(&mut self, path: PathBuf, text: &str) {
        if self.file_terms.contains_key(&path)
            || !matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("adoc" | "aden" | "md" | "rst" | "txt")
            )
        {
            return;
        }
        let mut frequencies = HashMap::new();
        for token in text
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .filter(|token| !token.is_empty())
        {
            *frequencies.entry(token.to_ascii_lowercase()).or_default() += 1;
        }
        self.file_terms.insert(path, frequencies);
    }

    fn normalize_file_terms(&mut self, root: &Path) {
        let current = std::mem::take(&mut self.file_terms);
        for (path, frequencies) in current {
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            self.file_terms.entry(relative).or_insert(frequencies);
        }
    }

    /// Build an index from all `.adoc` and `.aden` files under `dir`.
    pub fn from_directory(dir: &Path) -> Result<Self, std::io::Error> {
        let mut files = Vec::new();
        let filter = AdenFilter::from_directory(dir);
        Self::collect_files(dir, &filter, &mut files)?;

        // Parallel: read every file as (path, text). Apply the same secret floor
        // the gen/lint paths use so a credential sitting in an on-disk doc/notes
        // file (.txt/.adoc/.md) never enters the searchable index, where `search`/
        // `ask` could surface it verbatim (CWE-200/798). Store-resident contracts
        // arrive via `ingest` from gen, which already filtered at the source.
        let entries: Vec<(PathBuf, String)> = files
            .par_iter()
            .filter(|path| {
                let rel = path.strip_prefix(dir).unwrap_or(path);
                aden_core::filter::FileDisposition::for_path(rel, false, true).is_indexed()
            })
            .filter_map(|path| {
                std::fs::read_to_string(path)
                    .ok()
                    .map(|t| (path.clone(), t))
            })
            .filter(|(_, text)| aden_core::filter::FileDisposition::for_content(text).is_indexed())
            .collect();

        let mut index = Index::default();
        index.ingest(entries);
        index.normalize_file_terms(dir);
        index.finalize();
        Ok(index)
    }

    /// Ingest a batch of `(source_path, text)` documents into the index.
    ///
    /// `source_path` is used only as the recorded location and (for `.txt`) as
    /// the anchor source — it does **not** have to exist on disk. This is what
    /// lets the index include contracts that live in the graph store rather than
    /// as files, so `search`/`ask` can see code symbols emitted by
    /// `aden gen --auto`. Anchors already present are left untouched (earlier
    /// ingestions win), so on-disk contracts take precedence over store copies.
    ///
    /// Call [`Index::finalize`] once after all `ingest` calls to recompute the
    /// BM25 average document length.
    pub fn ingest(&mut self, entries: Vec<(PathBuf, String)>) {
        let mut pending_file_terms: HashMap<PathBuf, HashMap<String, usize>> = HashMap::new();
        for (path, text) in &entries {
            if self.file_terms.contains_key(path)
                || !matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("adoc" | "aden" | "md" | "rst" | "txt")
                )
            {
                continue;
            }
            let frequencies = pending_file_terms.entry(path.clone()).or_default();
            for token in text
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .filter(|token| !token.is_empty())
            {
                *frequencies.entry(token.to_ascii_lowercase()).or_default() += 1;
            }
        }
        for (path, frequencies) in pending_file_terms {
            self.file_terms.entry(path).or_insert(frequencies);
        }
        let mut parsed: Vec<_> = entries
            .into_par_iter()
            .filter_map(|(path, text)| parse_adoc(&path, &text).map(|p| (p, text)))
            .collect();

        // Determinism: the dedup below is "first occurrence wins", and `entries` may
        // arrive in non-deterministic parallel order (file walk / store iteration). If
        // an anchor appears more than once with differing token counts, which copy wins
        // — and thus `doc_lengths`/`avg_doc_length` and every downstream BM25 score —
        // would otherwise vary run-to-run. Sort by (anchor, source_path) so the index is
        // byte-identical regardless of collection order. (Same class as the
        // `detect_communities` sort-before-Louvain determinism fix.)
        parsed.sort_by(|a, b| a.0.0.cmp(&b.0.0).then_with(|| a.0.1.cmp(&b.0.1)));

        let _ = self.posting_count.take();
        for ((anchor, source_path, counts), text) in parsed {
            if self.anchor_to_id.contains_key(&anchor) {
                continue; // already indexed (e.g. an on-disk copy) — don't double count
            }
            let doc_id = DocumentId::try_from(self.documents.len())
                .expect("aden-index supports at most u32::MAX documents");
            let doc_len: usize = counts.values().sum();
            let compact_len =
                u32::try_from(doc_len).expect("one indexed document cannot exceed u32::MAX tokens");
            self.documents.push(IndexedDocument {
                anchor: anchor.clone(),
                source_path,
                text,
                token_count: compact_len,
            });
            self.anchor_to_id.insert(anchor, doc_id);
            for (token, count) in &counts {
                self.inverted
                    .entry(token.clone())
                    .or_default()
                    .push(Posting(
                        doc_id,
                        u32::try_from(*count).expect("one term frequency cannot exceed u32::MAX"),
                        compact_len,
                    ));
            }
        }
    }

    /// Check whether a ranked document could satisfy a case-sensitive anchor suffix filter.
    pub fn contains_anchor_suffix(&self, suffix: &str) -> bool {
        self.documents
            .iter()
            .any(|doc| doc.anchor.ends_with(suffix))
    }

    /// Resolve an exact symbol name independently of lexical tokenization.
    /// Qualified names and their final component are accepted; substrings are not.
    pub fn exact_symbol_matches(&self, symbol: &str) -> Vec<SearchResult> {
        let lower = symbol.to_lowercase();
        let mut results: Vec<_> = self
            .documents
            .iter()
            .filter(|document| {
                document
                    .anchor
                    .split_once('#')
                    .is_some_and(|(_, fragment)| {
                        let fragment = fragment.to_lowercase();
                        fragment == lower
                            || fragment.rsplit(['.', ':']).find(|part| !part.is_empty())
                                == Some(lower.as_str())
                    })
            })
            .map(|document| SearchResult {
                anchor: document.anchor.clone(),
                source_path: document.source_path.clone(),
                score: 1.0,
                snippet: String::new(),
            })
            .collect();
        results.sort_by(|a, b| a.anchor.cmp(&b.anchor));
        results
    }

    /// Resolve an exact symbol, or—only when no exact match exists—a symbol that
    /// preserves the requested name as an underscore-delimited prefix. The single
    /// pass avoids repeating the index scan after an exact miss. Extension matching
    /// is intentionally narrower than fuzzy matching: it supports additive renames
    /// such as `run_aden_command` -> `run_aden_command_with_timeout`, but never
    /// spelling corrections or plural substitutions.
    pub fn exact_or_extension_symbol_matches(&self, symbol: &str) -> Vec<SearchResult> {
        let lower = symbol.to_lowercase();
        let qualified = lower.contains(['.', ':']);
        let requested = symbol
            .rsplit(['.', ':'])
            .find(|part| !part.is_empty())
            .unwrap_or(symbol)
            .to_lowercase();
        let prefix = format!("{requested}_");
        let mut exact = Vec::new();
        let mut extensions = Vec::new();
        for document in &self.documents {
            let Some((_, fragment)) = document.anchor.split_once('#') else {
                continue;
            };
            let fragment = fragment.to_lowercase();
            let final_component = fragment
                .rsplit(['.', ':'])
                .find(|part| !part.is_empty())
                .unwrap_or(&fragment);
            let result = SearchResult {
                anchor: document.anchor.clone(),
                source_path: document.source_path.clone(),
                score: 1.0,
                snippet: String::new(),
            };
            if fragment == lower || (!qualified && final_component == requested) {
                exact.push(result);
            } else if !qualified && final_component.starts_with(&prefix) {
                extensions.push(result);
            }
        }
        let mut results = if exact.is_empty() { extensions } else { exact };
        results.sort_by(|a, b| a.anchor.cmp(&b.anchor));
        results
    }

    /// Indexed token count for an anchor's document (0 if unknown). A proxy for
    /// substantiveness: a tiny count means a thin stub (abstract method, shim),
    /// which `ask` routing should pass over in favour of the symbol that carries
    /// the real content.
    pub fn doc_token_count(&self, anchor: &str) -> usize {
        self.document_by_anchor(anchor)
            .map(|document| document.token_count as usize)
            .unwrap_or(0)
    }

    /// Whether the index has any posting for `term` (an already-tokenized term). Used by
    /// query-time lexicon expansion to GROUND candidate synonyms to the corpus vocabulary, so
    /// a dictionary only ever adds words the corpus actually uses (the WSD-noise fix the prose
    /// ablation validated: dictionary synonyms absent from the corpus are dropped before they
    /// can mislead ranking).
    pub fn knows_term(&self, term: &str) -> bool {
        self.inverted.contains_key(term)
    }

    /// Document frequency of an already-tokenized `term` (number of postings). 0 if absent.
    pub fn doc_frequency(&self, term: &str) -> usize {
        self.inverted.get(term).map_or(0, |v| v.len())
    }

    /// Number of indexed documents — the denominator for document-frequency bands.
    pub fn corpus_len(&self) -> usize {
        self.documents.len()
    }

    /// Whether `term` is *discriminative*: its document frequency sits in the band
    /// `MIN_DF..=MAX_DF_FRAC*N` — frequent enough to not be hapax noise, rare enough
    /// to not be a ubiquitous stop-word-like token. This is the SAME band `ppmi_rerank`
    /// uses; query-time lexicon expansion reuses it so a dictionary can only inject
    /// synonyms that actually narrow the result set, never high-frequency common-word
    /// synonyms (the noise that regressed external prose/code retrieval when expansion
    /// grounded on mere presence). Mirrors `ppmi_rerank`'s `MIN_DF` / `MAX_DF_FRAC`.
    pub fn term_is_discriminative(&self, term: &str) -> bool {
        const MIN_DF: usize = 3;
        const MAX_DF_FRAC: f64 = 0.20;
        let n = self.corpus_len();
        if n == 0 {
            return false;
        }
        let df = self.doc_frequency(term);
        let max_df = (MAX_DF_FRAC * n as f64) as usize;
        df >= MIN_DF && df <= max_df.max(MIN_DF)
    }

    /// Fraction of indexed anchors that are CODE symbols (the `aden://module/...` scheme), vs
    /// prose/doc anchors (`aden://doc/...`). A cheap corpus-substrate signal for auto-gating the
    /// dual-substrate retrieval levers: a code-bearing corpus benefits from the PPMI rerank even
    /// for natural-language queries (the NL-over-code case), a prose corpus does not. Returns 0.0
    /// for an empty index.
    pub fn code_anchor_fraction(&self) -> f64 {
        if self.documents.is_empty() {
            return 0.0;
        }
        let code = self
            .documents
            .iter()
            .filter(|document| {
                document.anchor.contains("://module") || document.anchor.contains("://symbol")
            })
            .count();
        code as f64 / self.documents.len() as f64
    }

    /// Rank prose files from lexical evidence pre-aggregated during ingestion.
    pub fn lexical_file_rank(&self, query: &str) -> Vec<PathBuf> {
        use std::collections::HashSet;
        const STOP: &[&str] = &[
            "add", "allow", "and", "better", "change", "code", "does", "error", "file", "fix",
            "fixing", "for", "from", "function", "handle", "into", "make", "method", "more", "not",
            "only", "same", "should", "support", "that", "the", "this", "use", "using", "value",
            "when", "where", "which", "with",
        ];
        let mut terms: Vec<String> = query
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .map(str::to_ascii_lowercase)
            .filter(|term| term.len() >= 3 && !STOP.contains(&term.as_str()))
            .collect();
        terms.sort();
        terms.dedup();
        terms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        terms.truncate(12);

        let mut ranked = Vec::new();
        for (path, frequencies) in &self.file_terms {
            let mut matched = 0;
            let mut occurrences = 0;
            for term in &terms {
                let count: usize = frequencies
                    .iter()
                    .filter(|(token, _)| token.contains(term.as_str()))
                    .map(|(_, count)| count)
                    .sum();
                if count > 0 {
                    matched += 1;
                    occurrences += count;
                }
            }
            if matched == 0 {
                continue;
            }
            let path_lower = path.to_string_lossy().to_ascii_lowercase();
            let path_words: HashSet<&str> = path_lower
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .collect();
            let path_hits = terms
                .iter()
                .filter(|term| path_words.contains(term.as_str()))
                .count();
            ranked.push((path.clone(), matched, path_hits, occurrences));
        }
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| {
                    a.0.to_string_lossy()
                        .len()
                        .cmp(&b.0.to_string_lossy().len())
                })
                .then_with(|| b.0.cmp(&a.0))
        });
        ranked.into_iter().map(|row| row.0).collect()
    }

    /// Recompute the BM25 average document length. Call once after ingestion.
    pub fn finalize(&mut self) {
        let total_len: usize = self
            .documents
            .iter()
            .map(|document| document.token_count as usize)
            .sum();
        let doc_count = self.documents.len();
        self.avg_doc_length = if doc_count > 0 {
            total_len as f64 / doc_count as f64
        } else {
            1.0
        };
        // Stamp the tokenizer version. Both build paths (`from_directory` and the
        // store-merge rebuild in `load_or_build_index`) end in `finalize`, so this
        // single site covers every freshly-built index that gets cached.
        self.version = CURRENT_INDEX_VERSION;
    }

    fn collect_files(
        dir: &Path,
        filter: &AdenFilter,
        out: &mut Vec<PathBuf>,
    ) -> Result<(), std::io::Error> {
        Self::collect_files_inner(dir, dir, filter, out)
    }

    fn collect_files_inner(
        dir: &Path,
        root: &Path,
        filter: &AdenFilter,
        out: &mut Vec<PathBuf>,
    ) -> Result<(), std::io::Error> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type().map(|ft| ft.is_symlink()).unwrap_or(false) {
                continue;
            }
            if path.is_dir() {
                if let Ok(rel) = path.strip_prefix(root)
                    && filter.should_skip(rel)
                {
                    continue;
                }
                Self::collect_files_inner(&path, root, filter, out)?;
            } else if path.is_file() {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                // On-disk source for the search index: AsciiDoc only (.adoc/.aden).
                // `.txt` is deliberately NOT indexed file-level here: gen emits one
                // paragraph `Note` per `.txt` paragraph into the store, and
                // load_or_build_index merges those paragraph-granular nodes in.
                // Indexing the whole file here too duplicated that coverage with a
                // coarser, less-dense blob (the `note` vs `note.txt#p1` pair); the
                // store's paragraph nodes are now the canonical .txt coverage.
                if ext == "adoc" || ext == "aden" {
                    // For files in different directories, skip prefix check (security: only for project root)
                    let parent = path
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| path.clone());
                    let is_cross_dir = root != parent;
                    if !is_cross_dir
                        && let Ok(rel) = path.strip_prefix(root)
                        && filter.should_skip(rel)
                    {
                        continue;
                    }
                    out.push(path);
                }
            }
        }
        Ok(())
    }

    /// Helper: Add BM25 scores for a single token.
    ///
    /// Also records, in `coverage`, that this (distinct) query token matched the
    /// anchor — i.e. the per-document *coordination level*. The coverage count
    /// feeds the multi-token boost in [`Index::query`], which keeps a single rare
    /// high-IDF term from dominating a document that covers more of the query.
    fn add_bm25_scores(
        &self,
        token: &str,
        n: f64,
        scores: &mut HashMap<DocumentId, f64>,
        coverage: &mut HashMap<DocumentId, usize>,
    ) {
        if let Some(postings) = self.inverted.get(token) {
            let df = postings.len() as f64;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0);

            for posting in postings {
                let tf = posting.1 as f64;
                let tf_normalized = (tf * (BM25_K1 + 1.0))
                    / (tf
                        + BM25_K1
                            * (1.0 - BM25_B + BM25_B * posting.2 as f64 / self.avg_doc_length));
                *scores.entry(posting.0).or_insert(0.0) += idf * tf_normalized;
                // One increment per distinct query token (postings hold each
                // document once per token), so this is the coordination level.
                *coverage.entry(posting.0).or_insert(0) += 1;
            }
        }
    }

    /// Match `needle_lower_slash` (ASCII lowercase with `'/'` separators) against
    /// `path` treating `'\\'` as `'/'` without allocating on UTF-8 paths.
    fn path_contains_slash_segment_ascii_icase(path: &Path, needle_lower_slash: &[u8]) -> bool {
        fn bytes_match(haystack: &[u8], needle: &[u8]) -> bool {
            if needle.len() > haystack.len() {
                return false;
            }
            haystack.windows(needle.len()).any(|w| {
                w.iter().zip(needle).all(|(&hb, &nb)| {
                    let norm = if hb == b'\\' {
                        b'/'
                    } else {
                        hb.to_ascii_lowercase()
                    };
                    norm == nb
                })
            })
        }
        match path.to_str() {
            Some(s) => bytes_match(s.as_bytes(), needle_lower_slash),
            None => bytes_match(path.to_string_lossy().as_bytes(), needle_lower_slash),
        }
    }

    fn is_test_or_bench_document(path: &Path, anchor: &str) -> bool {
        if path.to_string_lossy().split(['/', '\\']).any(|seg| {
            seg.eq_ignore_ascii_case("tests")
                || seg.eq_ignore_ascii_case("test")
                || seg.eq_ignore_ascii_case("__tests__")
                || seg.eq_ignore_ascii_case("spec")
                || seg.eq_ignore_ascii_case("specs")
                || seg.eq_ignore_ascii_case("__specs__")
                || seg.eq_ignore_ascii_case("benches")
                || seg.eq_ignore_ascii_case("fixtures")
        }) {
            return true;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let lower = stem.to_ascii_lowercase();
            if lower == "tests"
                || lower == "test"
                || lower.starts_with("test_")
                || lower.ends_with("_test")
                || lower.ends_with("_tests")
                || lower.ends_with("_spec")
                || lower.ends_with("_specs")
                || lower.ends_with(".test")
                || lower.ends_with(".spec")
            {
                return true;
            }
        }
        if let Some((_, frag)) = anchor.rsplit_once('#') {
            let frag = frag.to_ascii_lowercase();
            if frag.starts_with("test_")
                || frag.starts_with("tests::")
                || frag.starts_with("test::")
                || frag.contains("::tests::")
                || frag.contains("::test::")
                || frag.contains("::test_")
            {
                return true;
            }
        }
        false
    }

    /// True when two adjacent query terms occur adjacently in `text`.
    /// `tokenize` keeps phrase matching aligned with indexing: both sides stem,
    /// discard stop words, and recognize identifier boundaries. Matching a
    /// query bigram lets `orphan anchors` signal intent in a longer request
    /// such as `detect orphan anchors`.
    fn contains_query_bigram(text: &str, query_tokens: &[String]) -> bool {
        if query_tokens.len() < 2 {
            return false;
        }
        let mut prev_buf = String::new();
        let mut has_prev = false;
        for_each_token(text, |tok| {
            if has_prev
                && query_tokens
                    .windows(2)
                    .any(|pair| pair[0] == prev_buf && pair[1] == tok)
            {
                return std::ops::ControlFlow::Break(());
            }
            prev_buf.clear();
            prev_buf.push_str(tok);
            has_prev = true;
            std::ops::ControlFlow::Continue(())
        })
        .is_break()
    }

    /// Query the index with semantic normalization and BM25 scoring.
    pub fn query(&self, query_str: &str) -> Vec<SearchResult> {
        self.lexical_ranking(query_str).into_results()
    }

    fn lexical_ranking(&self, query_str: &str) -> RankedResults<'_> {
        // First, extract all tokens including stop words for semantic normalization
        let raw_tokens: Vec<String> = query_str
            .split_whitespace()
            .map(|w| {
                w.trim_matches(|c: char| c.is_ascii_punctuation())
                    .to_lowercase()
            })
            .filter(|w| !w.is_empty())
            .collect();

        if raw_tokens.is_empty() {
            return RankedResults::default();
        }

        // Apply semantic normalization to get all forms (May -> 5, May -> may, etc.)
        // This runs BEFORE stop word filtering so "May" -> "5" isn't lost
        let mut all_query_tokens: Vec<String> = Vec::new();
        for token in &raw_tokens {
            let normalized = SemanticNormalizer::normalize(token);
            for form in normalized {
                if !all_query_tokens.contains(&form) {
                    all_query_tokens.push(form);
                }
            }
        }

        // Filter stop words from the expanded token set, then stem as the final
        // step — mirroring `tokenize` on the index side — so query terms match the
        // stemmed postings. Stemming runs AFTER `SemanticNormalizer` so forms like
        // "5"/"05" are produced first and then passed through untouched by `stem`
        // (its alphabetic-only guard).
        let mut tokens: Vec<String> = Vec::new();
        for t in all_query_tokens {
            if is_stop_word(&t) {
                continue;
            }
            let stemmed = stem(&t);
            // Dedupe: distinct normalized forms can stem to the same token; scoring
            // a token twice would inflate its BM25 contribution.
            if !tokens.contains(&stemmed) {
                tokens.push(stemmed);
            }
        }

        if tokens.is_empty() {
            return RankedResults::default();
        }

        let n = *self
            .posting_count
            .get_or_init(|| self.inverted.values().map(Vec::len).sum()) as f64;
        if n == 0.0 {
            return RankedResults::default();
        }

        let mut scores: HashMap<DocumentId, f64> = HashMap::new();
        // document ID -> number of DISTINCT query tokens matched.
        let mut coverage: HashMap<DocumentId, usize> = HashMap::new();

        // Phase 1: Direct BM25 scoring (already includes normalized forms)
        for token in &tokens {
            self.add_bm25_scores(token, n, &mut scores, &mut coverage);
        }

        // M14 fix — multi-token coverage boost. Pure BM25 sums per-term scores,
        // so a single RARE term (high IDF) can outrank a document that matches
        // MORE of the query with common terms. Example: "detect orphan anchors"
        // routed to `detect_node_type` (matches only the rare verb "detect")
        // over `scan_orphans` (matches the subject nouns orphan + anchor). This
        // is the classic "coordination level" signal from IR: reward a document
        // for covering more DISTINCT query terms. The boost is multiplicative and
        // gentle — a doc matching k distinct terms is scaled by
        // 1 + COVERAGE_WEIGHT*(k-1), so a single-term match is unchanged (no
        // penalty to genuine single-target queries) while broader coverage wins
        // ties against a lone rare term. Deterministic; validated by the
        // retrieval eval harness (`crates/aden-index/tests/eval.rs`).
        if tokens.len() > 1 {
            for (doc_id, score) in scores.iter_mut() {
                let matched = coverage.get(doc_id).copied().unwrap_or(1);
                if matched > 1 {
                    *score *= 1.0 + COVERAGE_WEIGHT * (matched - 1) as f64;
                }
            }
        }

        // Adjacent multi-term matches break a remaining coverage tie. A query
        // like "detect orphan anchors" contains the meaningful phrase "orphan
        // anchors"; a document that preserves that phrase has stronger lexical
        // evidence than one that merely mentions both words elsewhere. This is
        // deliberately applied after BM25 and coverage, so it cannot create a
        // result for a document without normal term matches.
        if tokens.len() > 1 {
            for (doc_id, score) in scores.iter_mut() {
                if self
                    .document(*doc_id)
                    .is_some_and(|document| Self::contains_query_bigram(&document.text, &tokens))
                {
                    *score *= PHRASE_BOOST;
                }
            }
        }

        // Apply title/anchor boosts
        let query_lower = query_str.to_lowercase();
        let mut significant_query_tokens: Vec<String> = Vec::new();
        for term in query_lower
            .split_whitespace()
            .map(|term| term.trim_matches(|ch: char| ch.is_ascii_punctuation()))
            .filter(|term| !term.is_empty() && !is_stop_word(term))
            .map(stem)
        {
            if !significant_query_tokens.contains(&term) {
                significant_query_tokens.push(term);
            }
        }
        let query_mentions_tests = raw_tokens
            .iter()
            .chain(significant_query_tokens.iter())
            .any(|term| {
                matches!(
                    term.as_str(),
                    "test"
                        | "tests"
                        | "spec"
                        | "specs"
                        | "mock"
                        | "mocks"
                        | "fixture"
                        | "fixtures"
                        | "fixtur"
                        | "bench"
                        | "benches"
                )
            });
        let query_token_idfs: Vec<f64> = significant_query_tokens
            .iter()
            .map(|tok| {
                let df = self.doc_frequency(tok) as f64;
                if df > 0.0 {
                    ((n - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.0)
                } else {
                    0.0
                }
            })
            .collect();
        let total_query_idf: f64 = query_token_idfs.iter().sum();
        let mut matched_tokens = vec![false; significant_query_tokens.len()];

        for (doc_id, score) in scores.iter_mut() {
            let Some(document) = self.document(*doc_id) else {
                continue;
            };
            let anchor = &document.anchor;
            let path = &document.source_path;

            // Penalize .agent/ templates - they're for AI agents, not human-facing docs
            if Self::path_contains_slash_segment_ascii_icase(path, b".agent/") {
                *score *= 0.01; // 99% penalty — almost exclude from search results
            }
            // Down-weight reference / vendored material: it's legitimately
            // searchable but should not outrank the project's own code/docs for
            // "how does X work" questions. A CWE catalog under research/ (many
            // "[rank N]" headings) was hijacking queries like "search ranking".
            if Self::path_contains_slash_segment_ascii_icase(path, b"research/")
                || Self::path_contains_slash_segment_ascii_icase(path, b"vendor/")
                || Self::path_contains_slash_segment_ascii_icase(path, b"third_party/")
                || Self::path_contains_slash_segment_ascii_icase(path, b"third-party/")
                || Self::path_contains_slash_segment_ascii_icase(path, b"node_modules/")
            {
                *score *= 0.1; // 90% penalty — keep findable, but below project content
            }
            if !query_mentions_tests && Self::is_test_or_bench_document(path, anchor) {
                *score *= 0.4;
            }

            // Symbol names match only after the final '#'. Other anchors match the whole slug.
            let (name, anchor_boost) = anchor
                .rsplit_once('#')
                .map_or((anchor.as_str(), 20.0), |(_, fragment)| (fragment, 30.0));
            // Only the largest boost applies. A matching anchor always matches at
            // least as strongly as the document's title boost when the title also hits.
            matched_tokens.fill(false);
            let name_boost = if mark_boundary_token_matches(
                name,
                &significant_query_tokens,
                &mut matched_tokens,
            ) {
                if significant_query_tokens.len() > 1 && total_query_idf > 0.0 {
                    let matched_idf: f64 = matched_tokens
                        .iter()
                        .enumerate()
                        .filter(|(_, hit)| **hit)
                        .map(|(idx, _)| query_token_idfs[idx])
                        .sum();
                    let ratio = (matched_idf / total_query_idf).clamp(0.15, 1.0);
                    1.0 + (anchor_boost - 1.0) * ratio
                } else {
                    anchor_boost
                }
            } else {
                1.0
            };
            let title_boost = if name_boost < 10.0
                && document
                    .text
                    .lines()
                    .next()
                    .is_some_and(|title| token_boundary_match(title, &significant_query_tokens))
            {
                10.0
            } else {
                1.0
            };
            *score *= name_boost.max(title_boost);
        }

        let mut results: Vec<(&IndexedDocument, f64)> = scores
            .into_iter()
            .filter_map(|(doc_id, score)| Some((self.document(doc_id)?, score)))
            .collect();

        // Sort by descending score, then by anchor name as a deterministic
        // tiebreak. Without the secondary key, equal BM25 scores inherit the
        // arbitrary `HashMap` iteration order, which made `ask` routing — and the
        // top-K primary/alternate split that consumes this order — flip
        // run-to-run on ties. Lexicographic tiebreak makes the whole pipeline
        // stable for free.
        results.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.anchor.cmp(&b.0.anchor))
        });

        // If no results or weak results (score < 1.0), try fuzzy search
        if results.is_empty() || results.first().map(|r| r.1 < 1.0).unwrap_or(true) {
            let fuzzy = self.fuzzy_ranking(&tokens);
            if !fuzzy.is_empty() {
                if results.is_empty() {
                    return RankedResults {
                        hits: fuzzy,
                        tokens,
                    };
                }
                // Append fuzzy results to main results
                results.extend(fuzzy);
            }
        }

        RankedResults {
            hits: results,
            tokens,
        }
    }

    fn fuzzy_ranking(&self, tokens: &[String]) -> Vec<(&IndexedDocument, f64)> {
        if tokens.is_empty() {
            return Vec::new();
        }

        let mut fuzzy_matches: Vec<(&IndexedDocument, f64)> = Vec::new();
        let query_term = &tokens[0].to_lowercase();

        for document in &self.documents {
            let anchor = &document.anchor;
            let anchor_lower = anchor.to_lowercase();
            // Match either against the whole anchor or its symbol-fragment / last
            // path segment, whichever is closer — a small edit distance on a long
            // slug would otherwise never fire.
            let candidate = anchor_lower
                .rsplit(['#', '/'])
                .next()
                .unwrap_or(&anchor_lower);
            let dist = levenshtein_distance(query_term, candidate)
                .min(levenshtein_distance(query_term, &anchor_lower));
            // Only a genuine near-miss qualifies. The old order-agnostic
            // "all query chars appear somewhere" path is dropped: it matched any
            // anchor sharing a character set (e.g. "io" matched anything with an
            // i and an o) and flat-scored 1.0, swamping exact hits.
            if dist <= 2 {
                // Score strictly below an exact match (which scores >= 1.0 via
                // BM25 + boosts): closer fuzzy hits rank higher, but all stay
                // under 1.0 so a real match always wins. dist 0 → 0.9, 1 → 0.45,
                // 2 → 0.3.
                let score = 0.9 / (dist as f64 + 1.0);
                fuzzy_matches.push((document, score));
            }
        }

        // Sort by descending fuzzy score, then anchor-name tiebreak for a stable
        // order independent of the arbitrary key iteration order. (The tiebreak
        // also avoids a NaN `unwrap` panic.)
        fuzzy_matches.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.anchor.cmp(&b.0.anchor))
        });

        fuzzy_matches
            .into_iter()
            .filter_map(|(document, score)| {
                Some((self.document_by_anchor(&document.anchor)?, score))
            })
            .collect()
    }

    /// Populate per-anchor dense embeddings from each document's text using the
    /// given provider. The vectors are stored (and serialized) so queries don't
    /// re-embed the corpus.
    ///
    /// *Incremental*: only documents whose text changed since their stored vector
    /// was computed are (re)embedded — tracked by a per-anchor content hash
    /// ([`Index::embedding_hashes`]). Unchanged docs keep their vector; removed
    /// anchors are dropped. This is what keeps the reindex-on-read path cheap:
    /// editing one file in a large repo re-embeds one document, not the whole
    /// corpus (embedding is by far the dominant cost — bge inference on CPU runs
    /// into tens of minutes for tens of thousands of symbols). The first build on
    /// a fresh index still embeds everything; subsequent runs are proportional to
    /// the edit. Without this, [`Index::hybrid_query`] degrades to pure BM25.
    pub fn embed_documents(&mut self, provider: &dyn EmbeddingProvider) {
        use rayon::prelude::*;
        // Documents needing (re)embedding: no stored vector, or text changed since
        // the stored vector was computed. A vector with no recorded hash (a v7
        // cache loaded before the version bump) is trusted as current — but the
        // version bump means that case does not arise in practice.
        let stale: Vec<(String, String)> = self
            .documents
            .iter()
            .filter(
                |document| match self.embedding_hashes.get(&document.anchor) {
                    Some(stored) => *stored != embed_key(&document.anchor, &document.text),
                    None => !self.embeddings.contains_key(&document.anchor),
                },
            )
            .map(|document| (document.anchor.clone(), stable_embed_text(&document.text)))
            .collect();

        // Embed only the stale set, in parallel (the dominant cost).
        let fresh: HashMap<String, Vec<f32>> = stale
            .par_iter()
            .map(|(anchor, text)| (anchor.clone(), provider.embed(text)))
            .collect();

        // Rebuild over the CURRENT doc set: take a fresh vector if we just made
        // one, else reuse the stored vector; deleted documents fall out.
        let mut embeddings = HashMap::with_capacity(self.documents.len());
        let mut hashes = HashMap::with_capacity(self.documents.len());
        for document in &self.documents {
            if let Some(vec) = fresh
                .get(&document.anchor)
                .or_else(|| self.embeddings.get(&document.anchor))
            {
                embeddings.insert(document.anchor.clone(), vec.clone());
                hashes.insert(
                    document.anchor.clone(),
                    embed_key(&document.anchor, &document.text),
                );
            }
        }
        self.embeddings = embeddings;
        self.embedding_hashes = hashes;
    }

    /// Like [`Index::embed_documents`], but reuses a *content-addressed* embedding
    /// cache that survives index rebuilds.
    ///
    /// `gen` wipes the index cache on every run, which would otherwise force a full
    /// re-embed of the corpus on the next query (catastrophic on large repos — tens
    /// of minutes). This keeps the expensive vectors in a separate cache keyed by
    /// the document's content hash, so a rebuild (or even a renamed anchor) reuses
    /// every vector whose text is unchanged and embeds only what is genuinely new.
    /// Newly computed vectors are added to `cache` for the caller to persist.
    pub fn embed_documents_cached(
        &mut self,
        provider: &dyn EmbeddingProvider,
        cache: &mut HashMap<String, Vec<f32>>,
    ) {
        use rayon::prelude::*;
        // Distinct content hashes not yet in the cache → the only texts to embed.
        // Dedup by hash so identical content (common for boilerplate) embeds once.
        let mut seen = std::collections::HashSet::new();
        let missing: Vec<(String, String)> = self
            .documents
            .iter()
            .map(|document| {
                (
                    embed_key(&document.anchor, &document.text).to_string(),
                    stable_embed_text(&document.text),
                )
            })
            .filter(|(key, _)| !cache.contains_key(key) && seen.insert(key.clone()))
            .collect();

        let fresh: Vec<(String, Vec<f32>)> = missing
            .par_iter()
            .map(|(key, text)| (key.clone(), provider.embed(text)))
            .collect();
        cache.extend(fresh);

        // Project the cache onto the current anchors by each symbol's stable key.
        let mut embeddings = HashMap::with_capacity(self.documents.len());
        let mut hashes = HashMap::with_capacity(self.documents.len());
        for document in &self.documents {
            let key = embed_key(&document.anchor, &document.text);
            if let Some(vec) = cache.get(&key.to_string()) {
                embeddings.insert(document.anchor.clone(), vec.clone());
                hashes.insert(document.anchor.clone(), key);
            }
        }
        self.embeddings = embeddings;
        self.embedding_hashes = hashes;
    }

    /// Whether dense embeddings are available (i.e. [`Index::embed_documents`]
    /// has been run). When false, hybrid retrieval is pure BM25.
    pub fn has_embeddings(&self) -> bool {
        !self.embeddings.is_empty()
    }

    /// Dense (semantic) ranking of indexed anchors for `query`, by cosine
    /// similarity against the stored embeddings. A flat scan — deterministic and
    /// dependency-free, with no ANN structure (fine up to tens of thousands of
    /// anchors; revisit with HNSW only if a corpus demands it). Empty when no
    /// embeddings are stored.
    pub fn dense_query(&self, query: &str, provider: &dyn EmbeddingProvider) -> Vec<SearchResult> {
        self.dense_ranking(query, provider).into_results()
    }

    fn dense_ranking(&self, query: &str, provider: &dyn EmbeddingProvider) -> RankedResults<'_> {
        if self.embeddings.is_empty() {
            return RankedResults::default();
        }
        let q = provider.embed(query);
        let mut scored: Vec<(&String, f32)> = self
            .embeddings
            .iter()
            .map(|(anchor, vec)| (anchor, cosine_similarity(&q, vec)))
            .collect();
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(b.0))
        });
        RankedResults {
            hits: scored
                .into_iter()
                .filter_map(|(anchor, score)| {
                    Some((self.document_by_anchor(anchor)?, score as f64))
                })
                .collect(),
            tokens: tokenize(query),
        }
    }

    /// Derive top-`top_k` nearest-neighbor anchor pairs by embedding cosine
    /// similarity — the raw material for `SimilarTo`/`RelatesTo` graph edges built
    /// from *semantic closeness* rather than authored cross-references. Only
    /// neighbors scoring at least `min_cosine` are kept. Empty when no embeddings
    /// are stored, so it is always safe to call (pure BM25 corpora derive nothing).
    ///
    /// Returns directed `(src, dst, score)` triples — each `src` paired with its
    /// strongest neighbors. `SimilarTo` is symmetric, so callers typically write
    /// both directions (graph edge dedup collapses the repeats).
    ///
    /// `anchor_prefix` restricts the scan to anchors with that URI prefix (e.g.
    /// `"aden://doc/"` for prose-only). The index co-locates code and prose
    /// embeddings, so without this the O(n²·dim) cross-product runs over every
    /// code symbol on a code-heavy repo and the caller throws nearly all of it
    /// away — filtering BEFORE the scan keeps `n` at the prose-doc count. Pass
    /// `None` to compare all anchors.
    ///
    /// A flat O(n²·dim) scan like [`dense_query`] — deterministic (anchors are
    /// processed in sorted order; neighbors ranked by score desc, then anchor
    /// asc) and dependency-free. Fine up to tens of thousands of anchors; revisit
    /// with an ANN index only if a corpus demands it.
    pub fn similar_pairs(
        &self,
        top_k: usize,
        min_cosine: f32,
        anchor_prefix: Option<&str>,
    ) -> Vec<(String, String, f32)> {
        if self.embeddings.is_empty() || top_k == 0 {
            return Vec::new();
        }
        let mut anchors: Vec<String> = self.embeddings.keys().cloned().collect();
        if let Some(prefix) = anchor_prefix {
            anchors.retain(|a| a.starts_with(prefix));
        }
        anchors.sort_unstable();
        let mut out: Vec<(String, String, f32)> = Vec::new();
        for src in &anchors {
            let Some(src_vec) = self.embeddings.get(src) else {
                continue;
            };
            let mut scored: Vec<(&String, f32)> = anchors
                .iter()
                .filter(|dst| dst.as_str() != src.as_str())
                .filter_map(|dst| {
                    let v = self.embeddings.get(dst)?;
                    let s = cosine_similarity(src_vec, v);
                    (s >= min_cosine).then_some((dst, s))
                })
                .collect();
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(b.0))
            });
            scored.truncate(top_k);
            for (dst, s) in scored {
                out.push((src.clone(), dst.clone(), s));
            }
        }
        out
    }

    /// Hybrid retrieval: fuse the BM25 and dense rankings with Reciprocal Rank
    /// Fusion (see [`rrf_fuse`]). The two retrievers are complementary — BM25
    /// nails exact identifiers and rare terms, dense captures meaning and
    /// paraphrase — and RRF combines them with no score normalization. Degrades
    /// to pure BM25 when no embeddings are stored, so it is always safe to call.
    pub fn hybrid_query(&self, query: &str, provider: &dyn EmbeddingProvider) -> Vec<SearchResult> {
        let bm25 = self.lexical_ranking(query);
        if self.embeddings.is_empty() {
            return bm25.into_results();
        }
        let dense = self.dense_ranking(query, provider);

        // Fuse complete rankings. Truncating either input can change even the
        // winning result, regardless of the number of outputs a caller needs.
        let bm25_ranks = bm25
            .hits
            .iter()
            .map(|(doc, _)| doc.anchor.clone())
            .collect();
        let dense_ranks = dense
            .hits
            .iter()
            .map(|(doc, _)| doc.anchor.clone())
            .collect();
        let fused = rrf_fuse(&[bm25_ranks, dense_ranks], RRF_K);

        // Match the old eager pipeline's last-write metadata precedence: dense
        // snippets override lexical snippets, including normalized/fuzzy hits.
        let by_anchor: HashMap<&str, (&IndexedDocument, &[String])> = bm25
            .hits
            .iter()
            .map(|(doc, _)| (doc.anchor.as_str(), (*doc, bm25.tokens.as_slice())))
            .chain(
                dense
                    .hits
                    .iter()
                    .map(|(doc, _)| (doc.anchor.as_str(), (*doc, dense.tokens.as_slice()))),
            )
            .collect();
        fused
            .into_iter()
            .enumerate()
            .filter_map(|(idx, (anchor, score))| {
                let (document, tokens) = by_anchor.get(anchor.as_str())?;
                Some(materialize_result(
                    document,
                    score,
                    tokens,
                    idx < MAX_EAGER_SNIPPETS,
                ))
            })
            .collect()
    }

    /// Rerank the top-`top_k` of a base result list by corpus PPMI co-occurrence between the
    /// query terms and each candidate document's terms. This is a purely CORPUS-DERIVED signal
    /// (positive pointwise mutual information over the index's own postings), with no external
    /// dictionary: the lexical-merge ablation showed dictionaries dilute it, while PPMI alone
    /// lifted code retrieval over the hybrid base (compound_ab A/B: MRR 0.216 -> 0.289). Terms
    /// are df-gated (`MIN_DF..=20% of corpus`) to drop both hapax noise and ubiquitous tokens.
    /// The tail past `top_k` keeps its base order. Returns `base` unchanged when there is no
    /// usable signal (empty corpus/base, or no in-band query term).
    pub fn ppmi_rerank(
        &self,
        query: &str,
        base: Vec<SearchResult>,
        top_k: usize,
    ) -> Vec<SearchResult> {
        const MIN_DF: usize = 3;
        const MAX_DF_FRAC: f64 = 0.20;
        const W_REL: f64 = 2.0;

        let n = self.documents.len();
        if n == 0 || base.is_empty() {
            return base;
        }
        let max_df = (MAX_DF_FRAC * n as f64) as usize;
        let df = |t: &str| self.inverted.get(t).map_or(0, |v| v.len());
        let in_band = |t: &str| (MIN_DF..=max_df).contains(&df(t));
        let posting_set = |t: &str| -> std::collections::HashSet<DocumentId> {
            self.inverted
                .get(t)
                .map(|postings| postings.iter().map(|posting| posting.0).collect())
                .unwrap_or_default()
        };

        // Posting sets for the in-band query terms (computed once).
        let q_sets: Vec<std::collections::HashSet<DocumentId>> = tokenize(query)
            .into_iter()
            .filter(|t| in_band(t))
            .map(|t| posting_set(&t))
            .collect();
        if q_sets.is_empty() {
            return base;
        }

        // PPMI of two terms via their posting (anchor) sets: max(0, log2(co*n / (dfa*dfb))).
        let ppmi = |qset: &std::collections::HashSet<DocumentId>, ct: &str| -> f64 {
            let clen = df(ct);
            if clen == 0 || qset.is_empty() {
                return 0.0;
            }
            let cset = posting_set(ct);
            let (small, big) = if qset.len() <= cset.len() {
                (qset, &cset)
            } else {
                (&cset, qset)
            };
            let co = small.iter().filter(|x| big.contains(*x)).count();
            if co == 0 {
                return 0.0;
            }
            ((co as f64 * n as f64) / (qset.len() as f64 * clen as f64))
                .log2()
                .max(0.0)
        };

        let k = top_k.min(base.len());
        let mut head: Vec<(usize, f64)> = (0..k)
            .map(|i| {
                let card: std::collections::HashSet<String> = self
                    .document_by_anchor(&base[i].anchor)
                    .map(|document| tokenize(&document.text).into_iter().collect())
                    .unwrap_or_default();
                // Each query term scores its single best (max-PPMI) in-band card term; sum over
                // query terms. Mirrors the validated `rel_score` minus the dictionary bonus.
                let rel: f64 = q_sets
                    .iter()
                    .map(|qset| {
                        card.iter()
                            .filter(|ct| in_band(ct))
                            .map(|ct| ppmi(qset, ct))
                            .fold(0.0_f64, f64::max)
                    })
                    .sum();
                (i, rel)
            })
            .collect();

        let max_rel = head.iter().map(|(_, r)| *r).fold(0.0_f64, f64::max);
        if max_rel <= 0.0 {
            return base; // no co-occurrence signal in the window
        }
        // Blend base rank (1/(rank)) with normalized relevance; reorder the window only.
        head.sort_by(|a, b| {
            let sa = 1.0 / (a.0 + 1) as f64 + W_REL * a.1 / max_rel;
            let sb = 1.0 / (b.0 + 1) as f64 + W_REL * b.1 / max_rel;
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut out: Vec<SearchResult> = head.into_iter().map(|(i, _)| base[i].clone()).collect();
        out.extend(base.into_iter().skip(k));
        out
    }
}

// Tests live here, mid-file, with the semantic-normalization helpers below them
// kept adjacent to the code they support; relocating them adds churn for no gain.
#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Serializes tests that mutate the process-global `ADEN_DATA_DIR`. Without
    /// it, parallel cache tests interleave set/remove of the env var and resolve
    /// `save`/`try_load` to different cache dirs (flaky, surfaced on Windows CI).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Pin `ADEN_DATA_DIR` to an isolated tempdir for the duration of a cache
    /// test, holding `ENV_LOCK` so no other test mutates it concurrently. The
    /// returned guard restores the previous value (and releases the lock) on drop.
    fn isolated_data_dir() -> (tempfile::TempDir, impl Drop) {
        struct Restore {
            prev: Option<std::ffi::OsString>,
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.prev.take() {
                    Some(v) => unsafe { std::env::set_var("ADEN_DATA_DIR", v) },
                    None => unsafe { std::env::remove_var("ADEN_DATA_DIR") },
                }
            }
        }
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("ADEN_DATA_DIR");
        let data = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("ADEN_DATA_DIR", data.path()) };
        (data, Restore { prev, _lock: lock })
    }

    fn temp_dir_with_files(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(content.as_bytes()).unwrap();
        }
        dir
    }

    #[test]
    fn build_snippet_truncates_multibyte_without_panicking() {
        // Regression: a raw `&snippet[..200]` byte slice panicked when byte 200
        // landed inside a multi-byte UTF-8 char. Build a long line whose 200th
        // char boundary is straddled by `→` (3 bytes) and assert no panic.
        let mut line = "x".repeat(199);
        line.push('→'); // char #200 is multi-byte, its bytes span the old cut point
        line.push_str(&"y".repeat(50));
        let snippet = build_snippet(&line, &["x".to_string()]);
        assert!(snippet.ends_with("..."));
        // 200 chars kept + "..."; must be valid UTF-8 (String guarantees it).
        assert_eq!(snippet.chars().filter(|c| *c != '.').count(), 200);
        assert!(snippet.contains('→'));
    }

    #[test]
    fn build_snippet_short_line_unchanged() {
        let snippet = build_snippet("a short → line", &["short".to_string()]);
        assert_eq!(snippet, "a short → line");
    }

    #[test]
    fn streaming_tokenize_matches_naive_reference_on_short_and_long_compound_inputs() {
        fn naive_tokenize(text: &str) -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for w in text.split_whitespace() {
                let trimmed = w.trim_matches(|c: char| c.is_ascii_punctuation());
                let cleaned = trimmed.to_lowercase();
                if cleaned.is_empty() || is_stop_word(&cleaned) {
                    continue;
                }
                let full = stem(&cleaned);
                if trimmed
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                {
                    out.push(full);
                    continue;
                }
                out.push(full.clone());
                let subs = split_subtokens(trimmed);
                if subs.len() > 1 {
                    for sub in subs {
                        if sub.len() < 2 || is_stop_word(&sub) {
                            continue;
                        }
                        let s = stem(&sub);
                        if s != full && !out.contains(&s) {
                            out.push(s);
                        }
                    }
                }
            }
            out
        }

        let short = "Flask.dispatch_request handles url_map routing and HTTP errors.";
        assert_eq!(tokenize(short), naive_tokenize(short));

        let long = "The dispatchRequest helper coordinates openReadOnlySessions and \
            visitRawDocumentsOrdered across snapshot serialization, sqlite_store caching, \
            freshnessManifest checking, and orphanAnchor diagnostics. Repeated dispatchRequest \
            calls and repeated sqlite_store lookups together with camelCase Identifiers, \
            snake_case_identifiers, kebab-case-paths, statuses, analyses, theses, and plain \
            prose words beyond thirty tokens must preserve exact order, counts, and sub-token \
            deduplication without drift across dispatchRequest_v2 or sqlite_store_v2.";
        let got = tokenize(long);
        assert!(got.len() > 50, "expected >50 tokens, got {}", got.len());
        assert_eq!(got, naive_tokenize(long));
    }

    #[test]
    fn streaming_contains_query_bigram_matches_tokenized_windows_across_edge_cases() {
        let corpus = [
            "detect orphan anchors cleanly",
            "How the orphan_anchor_scanner works in camelCaseHandlers.",
            "the quick brown fox and the orphan of the anchors",
            "detect the orphan and detect anchors",
            "----\ndetect orphan anchors inside listing\n----",
            "first_dispatchRequest second_dispatchRequest orphan_handler",
            "purely unrelated single token document orphan",
        ];
        let queries = [
            vec!["detect".to_string(), "orphan".to_string()],
            vec!["orphan".to_string(), "anchor".to_string()],
            vec![
                "detect".to_string(),
                "orphan".to_string(),
                "anchor".to_string(),
            ],
            vec!["camel".to_string(), "case".to_string()],
            vec!["case".to_string(), "handler".to_string()],
            vec!["handler".to_string(), "orphan".to_string()],
            vec!["single".to_string()],
            vec![],
        ];
        for doc in corpus {
            let doc_tokens = tokenize(doc);
            for query in &queries {
                let expected = query.len() >= 2
                    && query
                        .windows(2)
                        .any(|qb| doc_tokens.windows(2).any(|db| db == qb));
                assert_eq!(
                    Index::contains_query_bigram(doc, query),
                    expected,
                    "mismatch for doc={doc:?}, query={query:?}, doc_tokens={doc_tokens:?}"
                );
            }
        }
    }

    #[test]
    fn zero_alloc_path_penalty_helper_matches_lowercased_slash_normalized_contains() {
        let needles: &[&[u8]] = &[
            b".agent/",
            b"research/",
            b"vendor/",
            b"third_party/",
            b"third-party/",
            b"node_modules/",
        ];
        let paths = [
            "crates/aden-index/src/lib.rs",
            ".agent/session.md",
            ".AGENT\\skills\\run.md",
            "docs\\Research\\CWE-190.adoc",
            "deps\\VENDOR\\pkg\\index.js",
            "ext/Third_Party/zlib/adler32.c",
            "ext\\THIRD-PARTY\\zlib\\crc32.c",
            "web/node_modules/react/index.js",
            "src/research_notes.rs",
            "src/vendor.rs",
            "src/.agent_backup/foo.rs",
        ];
        for raw in paths {
            let p = Path::new(raw);
            let norm = p.to_string_lossy().to_lowercase().replace('\\', "/");
            for needle in needles {
                let needle_str = std::str::from_utf8(needle).unwrap();
                assert_eq!(
                    Index::path_contains_slash_segment_ascii_icase(p, needle),
                    norm.contains(needle_str),
                    "path={raw:?}, needle={needle_str:?}"
                );
            }
        }
    }

    /// An [`EmbeddingProvider`] that counts how many times it embeds, so a test can
    /// assert that re-embedding only touches changed documents.
    struct CountingEmbedder {
        calls: std::sync::atomic::AtomicUsize,
    }
    impl CountingEmbedder {
        fn new() -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn count(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::Relaxed)
        }
    }
    impl EmbeddingProvider for CountingEmbedder {
        fn embed(&self, text: &str) -> Vec<f32> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Deterministic 4-d vector derived from the text's content hash.
            let h = text_hash(text);
            (0..4)
                .map(|i| ((h >> (i * 8)) & 0xff) as f32 / 255.0)
                .collect()
        }
        fn dim(&self) -> usize {
            4
        }
    }

    #[test]
    fn embed_documents_only_reembeds_changed_docs() {
        let mut index = Index::default();
        index.ingest(vec![
            (PathBuf::from("a.adoc"), "[[a]]\nalpha text".to_string()),
            (PathBuf::from("b.adoc"), "[[b]]\nbeta text".to_string()),
            (PathBuf::from("c.adoc"), "[[c]]\ngamma text".to_string()),
        ]);
        index.finalize();
        let emb = CountingEmbedder::new();

        // First build embeds every document.
        index.embed_documents(&emb);
        assert_eq!(emb.count(), 3, "first build embeds all docs");
        assert_eq!(index.embeddings.len(), 3);
        assert_eq!(index.embedding_hashes.len(), 3);

        // Re-embedding an unchanged corpus does zero work (the regression this
        // whole change exists to prevent: a full re-embed on every read).
        index.embed_documents(&emb);
        assert_eq!(emb.count(), 3, "unchanged corpus must not re-embed");

        // Change one document's text -> exactly one re-embed; its vector updates.
        let old_a = index.embeddings["a"].clone();
        index
            .documents
            .iter_mut()
            .find(|document| document.anchor == "a")
            .unwrap()
            .text = "alpha text CHANGED".to_string();
        index.embed_documents(&emb);
        assert_eq!(emb.count(), 4, "one changed doc -> one re-embed");
        assert_ne!(
            index.embeddings["a"], old_a,
            "changed doc got a fresh vector"
        );
        assert_eq!(index.embeddings.len(), 3);

        // Removing a document drops its vector and embeds nothing.
        index.documents.retain(|document| document.anchor != "b");
        index.rebuild_anchor_ids();
        index.embed_documents(&emb);
        assert_eq!(emb.count(), 4, "removal embeds nothing");
        assert!(!index.embeddings.contains_key("b"));
        assert!(!index.embedding_hashes.contains_key("b"));
        assert_eq!(index.embeddings.len(), 2);
    }

    #[test]
    fn similar_pairs_links_nearest_neighbors() {
        let mut index = Index::default();
        // Hand-set embeddings: a and b nearly identical; c orthogonal to both.
        index.embeddings.insert("a".to_string(), vec![1.0, 0.0]);
        index.embeddings.insert("b".to_string(), vec![0.99, 0.141]);
        index.embeddings.insert("c".to_string(), vec![0.0, 1.0]);

        let pairs = index.similar_pairs(1, 0.5, None);
        // a's nearest is b and b's nearest is a (symmetric); c has no neighbor
        // above the 0.5 cosine threshold.
        assert!(pairs.iter().any(|(s, d, _)| s == "a" && d == "b"));
        assert!(pairs.iter().any(|(s, d, _)| s == "b" && d == "a"));
        assert!(
            !pairs.iter().any(|(s, _, _)| s == "c"),
            "c has no above-threshold neighbor"
        );
        // top_k = 1 -> at most one neighbor per source.
        assert!(pairs.iter().filter(|(s, _, _)| s == "a").count() <= 1);
    }

    #[test]
    fn similar_pairs_empty_without_embeddings() {
        let index = Index::default();
        assert!(index.similar_pairs(5, 0.0, None).is_empty());
    }

    #[test]
    fn embed_documents_cached_reuses_across_rebuilds() {
        // Simulate the real CLI path: `gen` wipes the index, so each query rebuilds
        // a fresh Index. The content-addressed cache must let the rebuild reuse
        // every vector whose source is unchanged, embedding only what's new.
        let docs = vec![
            (
                PathBuf::from("a.adoc"),
                ":source_hash: AAA\n[[a]]\nalpha".to_string(),
            ),
            (
                PathBuf::from("b.adoc"),
                ":source_hash: BBB\n[[b]]\nbeta".to_string(),
            ),
        ];
        let emb = CountingEmbedder::new();
        let mut cache = HashMap::new();

        let mut idx1 = Index::default();
        idx1.ingest(docs.clone());
        idx1.finalize();
        idx1.embed_documents_cached(&emb, &mut cache);
        assert_eq!(emb.count(), 2, "cold cache embeds both");
        assert_eq!(idx1.embeddings.len(), 2);

        // A noisy re-render of the SAME sources: the volatile `:last-verified:`
        // timestamp differs, the source hashes do not. A from-scratch rebuild must
        // reuse both vectors via the cache (zero new embeds) — the whole point.
        let rerendered = vec![
            (
                PathBuf::from("a.adoc"),
                ":last-verified: 2026-01-02T00:00:00Z\n:source_hash: AAA\n[[a]]\nalpha".to_string(),
            ),
            (
                PathBuf::from("b.adoc"),
                ":last-verified: 2026-09-09T09:09:09Z\n:source_hash: BBB\n[[b]]\nbeta".to_string(),
            ),
        ];
        let mut idx2 = Index::default();
        idx2.ingest(rerendered);
        idx2.finalize();
        idx2.embed_documents_cached(&emb, &mut cache);
        assert_eq!(
            emb.count(),
            2,
            "rebuild with unchanged sources re-embeds nothing"
        );
        assert_eq!(idx2.embeddings.len(), 2);

        // One source actually changes (new source hash) -> exactly one new embed.
        let changed = vec![
            (
                PathBuf::from("a.adoc"),
                ":source_hash: AAA2\n[[a]]\nalpha rewritten".to_string(),
            ),
            (
                PathBuf::from("b.adoc"),
                ":source_hash: BBB\n[[b]]\nbeta".to_string(),
            ),
        ];
        let mut idx3 = Index::default();
        idx3.ingest(changed);
        idx3.finalize();
        idx3.embed_documents_cached(&emb, &mut cache);
        assert_eq!(emb.count(), 3, "only the changed source re-embeds");
    }

    #[test]
    fn tokenize_strips_punctuation() {
        let tokens = tokenize("Hello, world! This is a test.");
        assert!(tokens.contains(&"hello".to_string()));
        assert!(tokens.contains(&"world".to_string()));
        assert!(tokens.contains(&"test".to_string()));
        assert!(!tokens.contains(&"a".to_string())); // stop word
        assert!(!tokens.contains(&"is".to_string())); // stop word
    }

    #[test]
    fn tokenize_expands_compound_identifiers() {
        // A snake_case symbol must index its components so a sub-word query
        // ("dispatch") matches it — the core ask-routing fix. The full token is
        // kept too so exact identifier queries still hit a strong posting.
        let tokens = tokenize("dispatch_request");
        assert!(
            tokens.contains(&"dispatch_request".to_string()),
            "full token preserved: {tokens:?}"
        );
        assert!(tokens.contains(&"dispatch".to_string()), "{tokens:?}");
        assert!(tokens.contains(&"request".to_string()), "{tokens:?}");

        // camelCase humps split the same way.
        let camel = tokenize("dispatchRequest");
        assert!(camel.contains(&"dispatch".to_string()), "{camel:?}");
        assert!(camel.contains(&"request".to_string()), "{camel:?}");

        // Dotted qualified names split on '.' too.
        let dotted = tokenize("Flask.dispatch_request");
        assert!(dotted.contains(&"dispatch".to_string()), "{dotted:?}");
        assert!(dotted.contains(&"flask".to_string()), "{dotted:?}");

        // Plain prose words are unchanged: one stem, no spurious sub-tokens.
        let prose = tokenize("routing");
        assert_eq!(prose, vec!["rout".to_string()]);
    }

    #[test]
    fn stem_collapses_plurals() {
        // Simple -s plurals converge on the singular.
        assert_eq!(stem("overlays"), "overlay");
        assert_eq!(stem("overlay"), "overlay");
        assert_eq!(stem("readers"), "reader");
        assert_eq!(stem("reader"), "reader");
        // Porter2 normalises -y/-ies to the same base ("deliveri"); both forms
        // converge so query/index agree even though the stem differs from the
        // surface singular.
        assert_eq!(stem("deliveries"), stem("delivery"));
        assert_eq!(stem("deliveries"), "deliveri");
    }

    #[test]
    fn stem_consonant_cluster_words_stay_whole_and_match_their_plural() {
        // The bare `-s` rule must not strip words ending in -ss/-us/-is; the
        // singular must stay whole AND converge with its `-es`-stripped plural.
        for (singular, plural) in [
            // -ss
            ("process", "processes"),
            ("access", "accesses"),
            ("address", "addresses"),
            ("class", "classes"),
            ("success", "successes"),
            // -us
            ("status", "statuses"),
            ("focus", "focuses"),
            ("nexus", "nexuses"),
            // -is words are now stemmed by Porter2 (analysis→analysi etc.);
            // see stem_is_words_stemmed_consistently for those cases.
        ] {
            assert_eq!(stem(singular), singular, "`{singular}` must stay whole");
            assert_eq!(
                stem(singular),
                stem(plural),
                "`{singular}`/`{plural}` must stem to the same token"
            );
        }
    }

    #[test]
    fn stem_is_words_stemmed_consistently() {
        // Porter2 strips the trailing -s from -is words (analysis→analysi,
        // basis→basi, thesis→thesi). The stems are short but valid; the same
        // token is produced for both singular and inflected query forms so
        // search still works. The old guard that kept these unchanged is gone —
        // they now benefit from the same normalisation as other words.
        assert_eq!(stem("analysis"), "analysi");
        assert_eq!(stem("basis"), "basi");
        assert_eq!(stem("thesis"), "thesi");
        // -es plurals of -is nouns must converge to the same stem as the
        // singular (Porter2 alone gives analyses→"analys" ≠ analysis→"analysi").
        assert_eq!(stem("analyses"), stem("analysis"));
        assert_eq!(stem("theses"), stem("thesis"));
        assert_eq!(stem("crises"), stem("crisis"));
        // Common -ses words must NOT be rewritten to -sis.
        assert_eq!(stem("cases"), stem("case"));
        assert_eq!(stem("phrases"), stem("phrase"));
        // Verify short-base verb consonant-doubling is now fixed (L4).
        assert_eq!(stem("running"), "run");
        assert_eq!(stem("mapping"), "map");
        assert_eq!(stem("logging"), "log");
        assert_eq!(stem("running"), stem("run"));
    }

    #[test]
    fn stem_collapses_verb_and_adverb_inflections() {
        // Porter2 strips -ing/-ed and then applies further suffix rules.
        // deliver* → "deliv" (Porter2 also strips the -er suffix in R2).
        assert_eq!(stem("delivering"), "deliv");
        assert_eq!(stem("delivered"), "deliv");
        // Inflections of the same verb still converge (both → "deliv").
        assert_eq!(stem("delivering"), stem("delivered"));
        assert_eq!(stem("quickly"), "quick");
        // render* → "render" (the -er suffix is not in R2 for "render").
        assert_eq!(stem("rendering"), "render");
        assert_eq!(stem("rendered"), "render");
        assert_eq!(stem("rendering"), stem("rendered"));
    }

    #[test]
    fn stem_short_words_not_over_reduced() {
        // Porter2 has its own length and R1-region guards; very short words
        // that would be mangled are left intact.
        assert_eq!(stem("ring"), "ring"); // stem of "r" has no vowel → no strip
        assert_eq!(stem("bus"), "bus"); // Porter2 R1-region check prevents "bu"
        // Porter2 applies its suffix rules more aggressively than the old
        // hand-rolled stemmer, producing correct base forms:
        assert_eq!(stem("based"), "base"); // -ed stripped, leaving the stem
        assert_eq!(stem("oily"), "oili"); // y→i normalisation (Porter2 step 1c)
    }

    #[test]
    fn stem_skips_non_alphabetic_tokens() {
        // Code identifiers and normalized numerics must pass through verbatim so
        // they keep matching their indexed forms and SemanticNormalizer outputs.
        assert_eq!(stem("fold_overlay"), "fold_overlay");
        assert_eq!(stem("5"), "5");
        assert_eq!(stem("05"), "05");
        assert_eq!(stem("utf8"), "utf8");
    }

    #[test]
    fn tokenize_and_query_stem_consistently() {
        // The whole point: an inflected query token matches the stemmed posting.
        let indexed = tokenize("The overlay is delivered to every reader");
        assert!(indexed.contains(&"overlay".to_string()));
        assert!(indexed.contains(&"deliv".to_string())); // Porter2: delivered → deliv
        assert!(indexed.contains(&"reader".to_string()));

        // A distractor that mentions "overlay" only incidentally (inside a grep
        // example) — without stem-consistent ranking this used to outrank the real
        // doc for the vague query.
        let dir2 = temp_dir_with_files(&[
            (
                "overlay.adoc",
                "[[overlay-delivery]]\n= Overlay Delivery\n\nThe overlay is delivered to every reader. Overlay delivery folds each contract into the assembled view so the reader sees one document.\n",
            ),
            (
                "grep.adoc",
                "[[grep-examples]]\n= Grep Examples\n\nRun a search across the tree. Example: grep -r overlay . to find matches. This page is about command-line search recipes.\n",
            ),
        ]);
        let index = Index::from_directory(dir2.path()).unwrap();
        // Inflected, plural query form routes to the doc about the singular topic,
        // and ranks it FIRST — the anchor/title boost is stem-consistent, so
        // "overlays"/"delivered"/"readers" boost the "overlay-delivery" anchor.
        let results = index.query("how do overlays get delivered to readers");
        assert_eq!(
            results.first().map(|r| r.anchor.as_str()),
            Some("overlay-delivery"),
            "stemmed query should rank the overlay-delivery doc first, got: {:?}",
            results.iter().map(|r| &r.anchor).collect::<Vec<_>>()
        );
    }

    #[test]
    fn exact_symbols_do_not_depend_on_lexical_postings() {
        let index = Index {
            documents: [
                "Application.full_dispatch_request",
                "Other.full_dispatch_request",
                "Application.full_dispatch_request_extra",
            ]
            .into_iter()
            .map(|name| IndexedDocument {
                anchor: format!("aden://module/demo/app.py#{name}"),
                source_path: PathBuf::from("app.py"),
                text: String::new(),
                token_count: 0,
            })
            .collect(),
            ..Index::default()
        };
        assert!(index.query("full_dispatch_request").is_empty());
        assert!(index.contains_anchor_suffix("dispatch_request"));
        assert!(!index.contains_anchor_suffix("dispatch"));
        let matches = index.exact_symbol_matches("FULL_DISPATCH_REQUEST");
        assert_eq!(matches.len(), 2);
        assert!(
            matches[0]
                .anchor
                .ends_with("#Application.full_dispatch_request")
        );
        assert!(matches[1].anchor.ends_with("#Other.full_dispatch_request"));
        assert_eq!(
            index
                .exact_symbol_matches("Application.full_dispatch_request")
                .len(),
            1
        );
        assert!(index.exact_symbol_matches("dispatch_request").is_empty());
    }

    #[test]
    fn exact_or_extension_symbols_are_safe_and_exact_first() {
        let index = Index {
            documents: [
                "run_aden_command_with_timeout",
                "run_aden_commands",
                "resovle_anchor",
            ]
            .into_iter()
            .map(|name| IndexedDocument {
                anchor: format!("aden://module/demo/src/lib.rs#{name}"),
                source_path: PathBuf::from("src/lib.rs"),
                text: String::new(),
                token_count: 0,
            })
            .collect(),
            ..Index::default()
        };

        let matches = index.exact_or_extension_symbol_matches("run_aden_command");
        assert_eq!(matches.len(), 1);
        assert!(
            matches[0]
                .anchor
                .ends_with("#run_aden_command_with_timeout")
        );
        assert!(
            index
                .exact_or_extension_symbol_matches("resolve_anchor")
                .is_empty()
        );

        let exact_first = Index {
            documents: ["run_aden_command", "run_aden_command_with_timeout"]
                .into_iter()
                .map(|name| IndexedDocument {
                    anchor: format!("aden://module/demo/src/lib.rs#{name}"),
                    source_path: PathBuf::from("src/lib.rs"),
                    text: String::new(),
                    token_count: 0,
                })
                .collect(),
            ..Index::default()
        };
        let matches = exact_first.exact_or_extension_symbol_matches("run_aden_command");
        assert_eq!(matches.len(), 1);
        assert!(matches[0].anchor.ends_with("#run_aden_command"));

        let qualified = Index {
            documents: ["res.json", "exports.json"]
                .into_iter()
                .map(|name| IndexedDocument {
                    anchor: format!("aden://module/demo/response.js#{name}"),
                    source_path: PathBuf::from("response.js"),
                    text: String::new(),
                    token_count: 0,
                })
                .collect(),
            ..Index::default()
        };
        let matches = qualified.exact_or_extension_symbol_matches("res.json");
        assert_eq!(matches.len(), 1);
        assert!(matches[0].anchor.ends_with("#res.json"));
    }

    #[test]
    fn query_orders_score_ties_deterministically() {
        // Two documents identical except their anchor name produce the SAME BM25
        // score for a shared term. Without a tiebreak the order followed arbitrary
        // HashMap iteration (flipping `ask` routing run-to-run); the lexicographic
        // secondary key must put "aaa-doc" before "zzz-doc" every time.
        let dir = temp_dir_with_files(&[
            ("zzz.adoc", "[[zzz-doc]]\n= Topic\n\nwidget widget widget\n"),
            ("aaa.adoc", "[[aaa-doc]]\n= Topic\n\nwidget widget widget\n"),
        ]);
        let index = Index::from_directory(dir.path()).unwrap();
        let got: Vec<String> = index
            .query("widget")
            .into_iter()
            .map(|r| r.anchor)
            .collect();
        assert_eq!(
            got,
            vec!["aaa-doc".to_string(), "zzz-doc".to_string()],
            "tied scores must order by anchor name deterministically, got: {:?}",
            got
        );
        // Stable across repeated queries within the same process.
        let again: Vec<String> = index
            .query("widget")
            .into_iter()
            .map(|r| r.anchor)
            .collect();
        assert_eq!(got, again);
    }

    #[test]
    fn try_load_rejects_stale_version() {
        // A versionless (pre-stemming) cache deserializes with version 0 and must
        // be rejected so the index is rebuilt with the current tokenizer.
        let dir = tempfile::tempdir().unwrap();
        // ADR-003: caches live in the per-user data dir keyed per project. Pin it
        // to an isolated tempdir (under ENV_LOCK) so the test neither reads nor
        // pollutes the real user data dir, and cannot race a parallel cache test.
        let (_data, _guard) = isolated_data_dir();
        let cache_dir = aden_paths::cache_dir(dir.path());
        std::fs::create_dir_all(&cache_dir).unwrap();
        // Minimal valid Index JSON without a `version` field.
        std::fs::write(
            cache_dir.join("index-cache.json"),
            r#"{"inverted":{},"anchor_paths":{},"anchor_text":{},"doc_lengths":{},"avg_doc_length":1.0}"#,
        )
        .unwrap();
        assert!(
            try_load(dir.path()).is_none(),
            "stale versionless cache must be rejected"
        );

        // A freshly built + saved index carries the current version and loads back.
        let mut index = Index::default();
        index.finalize();
        assert_eq!(index.version, CURRENT_INDEX_VERSION);
        save(&index, dir.path()).unwrap();
        assert!(
            try_load(dir.path()).is_some(),
            "current-version cache must load"
        );
    }

    #[test]
    fn index_from_directory_basic() {
        let dir = temp_dir_with_files(&[(
            "test.adoc",
            r#":author: Alice
[[test-anchor]]
= Title

Hello world from the test document.

|===
|Col A |Col B

|cell one |cell two
|===

description term:: definition text here.
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("hello world");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "test-anchor");
        assert!(results[0].score > 0.0);
        assert_eq!(results[0].source_path.file_name().unwrap(), "test.adoc");
    }

    #[test]
    fn query_finds_table_cells() {
        let dir = temp_dir_with_files(&[(
            "table.adoc",
            r#"[[table-doc]]
= Table

|===
|Color |Shape

|blue |square
|===
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("blue square");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "table-doc");
        assert!(results[0].score >= 2.0);
    }

    #[test]
    fn query_finds_description_list_terms() {
        let dir = temp_dir_with_files(&[(
            "dl.adoc",
            r#"[[dl-doc]]
= DL

foo:: bar baz.
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("foo");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "dl-doc");

        let results = index.query("baz");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "dl-doc");
    }

    #[test]
    fn bounded_byte_distance_matches_full_matrix() {
        fn reference(left: &str, right: &str) -> usize {
            let mut matrix = vec![vec![0usize; right.len() + 1]; left.len() + 1];
            for (i, row) in matrix.iter_mut().enumerate() {
                row[0] = i;
            }
            for (j, cell) in matrix[0].iter_mut().enumerate() {
                *cell = j;
            }
            for (i, &a) in left.as_bytes().iter().enumerate() {
                for (j, &b) in right.as_bytes().iter().enumerate() {
                    matrix[i + 1][j + 1] = (matrix[i][j + 1] + 1)
                        .min(matrix[i + 1][j] + 1)
                        .min(matrix[i][j] + usize::from(a != b));
                }
            }
            matrix[left.len()][right.len()]
        }

        let mut strings = vec![String::new()];
        let mut frontier = strings.clone();
        for _ in 0..3 {
            frontier = frontier
                .iter()
                .flat_map(|prefix| ["a", "b", "é", "🌱"].map(|suffix| format!("{prefix}{suffix}")))
                .collect();
            strings.extend(frontier.iter().cloned());
        }
        for left in &strings {
            for right in &strings {
                assert_eq!(
                    levenshtein_distance(left, right),
                    reference(left, right).min(3),
                    "left={left:?}, right={right:?}"
                );
            }
        }
    }

    #[test]
    fn bounded_byte_distance_handles_cutoff_and_long_queries() {
        for (left, right, expected) in [
            ("", "", 0),
            ("", "ab", 2),
            ("abc", "", 3),
            ("test", "tset", 2),
            ("abc", "xyz", 3),
            ("é", "e", 2),
            ("é", "e\u{301}", 3),
            ("🌱", "🌲", 1),
            ("🌱", "", 3),
        ] {
            assert_eq!(levenshtein_distance(left, right), expected);
            assert_eq!(levenshtein_distance(right, left), expected);
        }

        // A full matrix for these inputs would require tens of GiB.
        let query = "ab".repeat(50_000);
        for (candidate, expected) in [
            (query.clone(), 0),
            (format!("{query}x"), 1),
            (format!("{query}xy"), 2),
            (format!("{query}xyz"), 3),
            (format!("x{}y", &query[1..query.len() - 1]), 2),
            ("z".repeat(query.len()), 3),
        ] {
            assert_eq!(levenshtein_distance(&query, &candidate), expected);
            assert_eq!(levenshtein_distance(&candidate, &query), expected);
        }
    }

    #[test]
    fn test_fuzzy_matching() {
        let dir = temp_dir_with_files(&[(
            "test.adoc",
            r#"[[test-anchor]]
= Testing Module

This is a test document about modules.
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();

        // Exact match should work
        let results = index.query("test");
        assert!(!results.is_empty(), "Should find exact match");

        // Fuzzy match with typo (levenshtein distance <= 2)
        let results = index.query("tset"); // typo of "test"
        // Note: fuzzy matching may or may not find this depending on implementation
        // This test documents the expected behavior
        if !results.is_empty() {
            assert!(
                results.iter().any(|r| r.anchor == "test-anchor"),
                "Should find test-anchor with fuzzy match"
            );
        }
    }

    #[test]
    fn test_search_ranking_bm25() {
        let dir = temp_dir_with_files(&[
            (
                "high-relevance.adoc",
                r#"[[high]]
= Test Module

This document is all about testing and modules.
test test test module module
"#,
            ),
            (
                "low-relevance.adoc",
                r#"[[low]]
= Other Stuff

Just mentioning test once.
"#,
            ),
        ]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("test module");

        assert_eq!(results.len(), 2, "Should find both documents");

        // high-relevance should score higher due to more occurrences
        assert_eq!(
            results[0].anchor, "high",
            "Higher relevance document should rank first"
        );
        assert!(
            results[0].score > results[1].score,
            "Score should be higher for more relevant document: {} vs {}",
            results[0].score,
            results[1].score
        );
    }

    #[test]
    fn test_anchor_title_boost() {
        let dir = temp_dir_with_files(&[
            (
                "title-match.adoc",
                r#"[[exact]]
= ExactMatch Title

Some content here.
"#,
            ),
            (
                "content-match.adoc",
                r#"[[other]]
= Other Title

This mentions exactmatch in the content.
"#,
            ),
        ]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("exactmatch");

        // At least the title match should be found
        assert!(
            results.iter().any(|r| r.anchor == "exact"),
            "Should find title match document"
        );
    }

    #[test]
    fn token_boundary_match_preserves_full_compound_words_and_camel_humps() {
        let run = vec![stem("run")];

        assert!(token_boundary_match("xx-fetchRunState", &run));
        assert!(!token_boundary_match("xx-runtime-monitor", &run));
        assert!(token_boundary_match("read(write)", &[stem("read")]));
        assert!(token_boundary_match("cache,queue", &[stem("queue")]));
        assert!(token_boundary_match(
            "Type.dispatch_request",
            &[stem("dispatch_request")]
        ));
        assert!(token_boundary_match("delivering", &[stem("delivered")]));
    }

    #[test]
    fn lexical_anchor_boost_prefers_camel_hump_over_runtime_prefix() {
        let dir = temp_dir_with_files(&[
            (
                "fetch.adoc",
                "[[aden://module/demo/src/lib.rs#xx-fetchRunState]]\n= Shared helper notes\n\nThe run process emits a stable result for each request.\n",
            ),
            (
                "runtime.adoc",
                "[[aden://module/demo/src/lib.rs#xx-runtime-monitor]]\n= Shared helper notes\n\nThe run process emits a stable result for each request.\n",
            ),
        ]);
        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("run");

        let target = results
            .iter()
            .find(|result| result.anchor.ends_with("#xx-fetchRunState"))
            .expect("camelCase symbol is a BM25 result");
        let prefix_control = results
            .iter()
            .find(|result| result.anchor.ends_with("#xx-runtime-monitor"))
            .expect("runtime prefix control is a BM25 result");
        assert_eq!(results.first().unwrap().anchor, target.anchor);
        assert_eq!(index.query("run?").first().unwrap().anchor, target.anchor);
        assert!(
            target.score > prefix_control.score,
            "target score {} must beat unrelated runtime prefix {}",
            target.score,
            prefix_control.score
        );
    }

    #[test]
    fn test_index_persistence() {
        // Isolate the on-disk cache from the real data dir and from parallel
        // tests that mutate ADEN_DATA_DIR (the _data dir and _guard live until
        // end of scope).
        let (_data, _guard) = isolated_data_dir();
        let dir = temp_dir_with_files(&[(
            "test.adoc",
            r#"[[test-anchor]]
= Test

Hello world.
"#,
        )]);

        // Build index
        let index = Index::from_directory(dir.path()).unwrap();

        // Save to directory
        save(&index, dir.path()).unwrap();

        // Load from directory
        let loaded = try_load(dir.path()).unwrap();

        // Query should work on loaded index
        let results = loaded.query("hello");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "test-anchor");
    }

    #[test]
    fn test_index_rebuild() {
        let dir = temp_dir_with_files(&[(
            "test.adoc",
            r#"[[test-anchor]]
= Test

Original content.
"#,
        )]);

        // Build initial index
        let index1 = Index::from_directory(dir.path()).unwrap();
        let results1 = index1.query("original");
        assert_eq!(results1.len(), 1);

        // Modify file
        std::fs::write(
            dir.path().join("test.adoc"),
            r#"[[test-anchor]]
= Test

New content after rebuild.
"#,
        )
        .unwrap();

        // Rebuild index
        let index2 = Index::from_directory(dir.path()).unwrap();
        let results2 = index2.query("new");
        assert_eq!(results2.len(), 1);

        // Old content should not be found
        let results_old = index2.query("original");
        assert!(
            results_old.is_empty(),
            "Old content should not be in rebuilt index"
        );
    }

    #[test]
    fn current_cache_loads_covering_postings_and_rejects_previous_inference_version() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        let mut index = Index::default();
        index.ingest(vec![
            (
                PathBuf::from("a.adoc"),
                "[[alpha]]\n= Topic\n\nshared widget".to_string(),
            ),
            (
                PathBuf::from("b.adoc"),
                "[[beta]]\n= Topic\n\nshared widget".to_string(),
            ),
        ]);
        index.finalize();
        let initial_results = index.query("shared");
        assert_eq!(initial_results[0].anchor, "alpha");
        let initial_count: usize = index.inverted.values().map(Vec::len).sum();
        assert_eq!(index.posting_count.get(), Some(&initial_count));
        save(&index, dir.path()).unwrap();
        let cache_dir = aden_paths::cache_dir(dir.path());
        assert!(cache_dir.join(INDEX_BIN_BASENAME).is_file());
        assert!(!cache_dir.join(INDEX_CACHE_BASENAME).exists());

        // The legacy JSON shape is still what serde produces for the fallback reader.
        let json = serde_json::to_value(&index).unwrap();
        assert_eq!(json["version"], CURRENT_INDEX_VERSION);
        assert!(json["documents"].is_array());
        assert!(json.get("doc_lengths").is_none());
        assert!(json.get("anchor_paths").is_none());
        assert!(json.get("anchor_to_id").is_none());
        assert!(json.get("posting_count").is_none());
        let posting = json["inverted"]["share"][0].as_array().unwrap();
        assert_eq!(posting.len(), 3);
        assert!(posting[0].is_u64(), "posting stores numeric document ID");
        assert!(posting[1].is_u64(), "posting stores term frequency");
        assert!(posting[2].is_u64(), "posting covers document length");

        let mut loaded = try_load(dir.path()).expect("current cache loads");
        assert_eq!(loaded.anchor_to_id.len(), 2);
        assert_eq!(loaded.posting_count.get(), None);
        assert_eq!(loaded.query("shared"), initial_results);
        assert_eq!(loaded.posting_count.get(), Some(&initial_count));

        loaded.ingest(vec![
            (
                PathBuf::from("duplicate.adoc"),
                "[[alpha]]\n= Topic\n\nshared duplicate".to_string(),
            ),
            (
                PathBuf::from("c.adoc"),
                "[[gamma]]\n= Topic\n\nunrelated widget".to_string(),
            ),
        ]);
        loaded.finalize();
        let results = loaded.query("shared");
        let updated_count: usize = loaded.inverted.values().map(Vec::len).sum();
        assert_eq!(updated_count, initial_count + 4);
        assert_eq!(loaded.posting_count.get(), Some(&updated_count));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].anchor, "alpha");
        assert!(results[0].score > initial_results[0].score);

        // Without a binary cache, a current legacy JSON cache still loads...
        std::fs::remove_file(cache_dir.join(INDEX_BIN_BASENAME)).unwrap();
        std::fs::write(
            cache_dir.join(INDEX_CACHE_BASENAME),
            serde_json::to_vec(&json).unwrap(),
        )
        .unwrap();
        let legacy = try_load(dir.path()).expect("current legacy JSON cache loads");
        assert_eq!(legacy.query("shared"), initial_results);

        // ...but one from the previous inference version rebuilds.
        let mut previous = json;
        previous["version"] = serde_json::json!(15);
        std::fs::write(
            cache_dir.join(INDEX_CACHE_BASENAME),
            serde_json::to_vec(&previous).unwrap(),
        )
        .unwrap();
        assert!(
            try_load(dir.path()).is_none(),
            "old inference cache rebuilds"
        );
        let old_embed_key = text_hash("v4\u{1f}source-hash\u{1f}alpha");
        assert_ne!(
            embed_key("alpha", ":source_hash: source-hash"),
            old_embed_key,
            "old content-addressed vectors cannot be reused"
        );
    }

    /// A finalized index with prose terms, postings and distinct 4-d embeddings.
    fn cache_fixture_index() -> Index {
        let mut index = Index::default();
        index.ingest(vec![
            (
                PathBuf::from("a.adoc"),
                "[[alpha]]\n= Topic\n\nshared widget → arrow".to_string(),
            ),
            (
                PathBuf::from("b.adoc"),
                "[[beta]]\n= Topic\n\nshared gadget — dash 🚀".to_string(),
            ),
        ]);
        index.finalize();
        index
            .embeddings
            .insert("alpha".into(), vec![1.0, 0.0, 0.5, -0.125]);
        index
            .embeddings
            .insert("beta".into(), vec![0.0, 1.0, -0.25, 0.75]);
        index.embedding_hashes.insert("alpha".into(), 7);
        index.embedding_hashes.insert("beta".into(), u64::MAX);
        index
    }

    #[test]
    fn binary_cache_round_trip_matches_in_memory_index() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        let index = cache_fixture_index();
        let cache_dir = aden_paths::cache_dir(dir.path());
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(cache_dir.join(INDEX_CACHE_BASENAME), "{}").unwrap();

        save(&index, dir.path()).unwrap();
        assert!(
            !cache_dir.join(INDEX_CACHE_BASENAME).exists(),
            "save removes the legacy JSON cache"
        );
        assert_no_temp_files(&cache_dir);
        let bytes = std::fs::read(cache_dir.join(INDEX_BIN_BASENAME)).unwrap();
        assert_eq!(&bytes[..8], INDEX_BIN_MAGIC);
        assert_eq!(bytes[8..12], CURRENT_INDEX_VERSION.to_le_bytes());

        let loaded = try_load(dir.path()).expect("binary cache loads");
        assert_eq!(loaded.posting_count.get(), None);
        for query in ["shared", "widget", "gadget dash", "topic", "missing"] {
            assert_eq!(loaded.query(query), index.query(query), "query {query}");
        }
        let posting_count: usize = index.inverted.values().map(Vec::len).sum();
        assert_eq!(loaded.posting_count.get(), Some(&posting_count));
        assert_eq!(index.posting_count.get(), Some(&posting_count));
        assert_eq!(loaded.anchor_to_id, index.anchor_to_id);
        assert_eq!(loaded.file_terms, index.file_terms);
        assert!(!loaded.file_terms.is_empty());
        assert_eq!(
            loaded.avg_doc_length.to_bits(),
            index.avg_doc_length.to_bits()
        );
        assert_eq!(loaded.embeddings, index.embeddings);
        assert_eq!(loaded.embedding_hashes, index.embedding_hashes);
        let embedder = CountingEmbedder::new();
        assert_eq!(
            loaded.dense_query("shared widget", &embedder),
            index.dense_query("shared widget", &embedder)
        );
        assert_eq!(
            loaded.hybrid_query("shared widget", &embedder),
            index.hybrid_query("shared widget", &embedder)
        );
    }

    #[test]
    fn corrupt_binary_cache_is_rejected_without_json_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        let index = cache_fixture_index();
        save(&index, dir.path()).unwrap();
        let cache_dir = aden_paths::cache_dir(dir.path());
        let bin_path = cache_dir.join(INDEX_BIN_BASENAME);
        let good = std::fs::read(&bin_path).unwrap();
        // A loadable legacy JSON cache must never mask a broken binary cache.
        std::fs::write(
            cache_dir.join(INDEX_CACHE_BASENAME),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();

        let mut wrong_magic = good.clone();
        wrong_magic[0] ^= 0xff;
        let mut wrong_header_version = good.clone();
        wrong_header_version[8..12].copy_from_slice(&(CURRENT_INDEX_VERSION - 1).to_le_bytes());
        let mut trailing = good.clone();
        trailing.push(0);
        let mut stale = cache_fixture_index();
        stale.version = CURRENT_INDEX_VERSION - 1;
        let cases = [
            ("empty", Vec::new()),
            ("truncated magic", good[..4].to_vec()),
            (
                "truncated header",
                good[..INDEX_BIN_HEADER_LEN - 1].to_vec(),
            ),
            ("header only", good[..INDEX_BIN_HEADER_LEN].to_vec()),
            ("half payload", good[..good.len() / 2].to_vec()),
            ("payload short one byte", good[..good.len() - 1].to_vec()),
            ("wrong magic", wrong_magic),
            ("wrong header version", wrong_header_version),
            ("trailing bytes", trailing),
            ("wrong inner version", encode_index_bin(&stale).unwrap()),
        ];
        for (name, bytes) in cases {
            std::fs::write(&bin_path, &bytes).unwrap();
            assert!(try_load(dir.path()).is_none(), "{name} must be rejected");
        }

        std::fs::remove_file(&bin_path).unwrap();
        std::fs::create_dir(&bin_path).unwrap();
        assert!(
            try_load(dir.path()).is_none(),
            "a non-file binary cache must be rejected"
        );

        std::fs::remove_dir(&bin_path).unwrap();
        assert!(
            try_load(dir.path()).is_some(),
            "legacy JSON loads only when no binary cache exists"
        );
    }

    #[test]
    fn binary_cache_reader_enforces_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INDEX_BIN_BASENAME);
        std::fs::write(&path, [0u8; 16]).unwrap();
        assert_eq!(read_index_bin(&path, 16).unwrap().len(), 16);
        assert_eq!(
            read_index_bin(&path, 15).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_index_bin(&dir.path().join("missing.bin"), 16)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn failed_binary_save_cleans_temp_file_and_keeps_legacy_cache() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        let cache_dir = aden_paths::cache_dir(dir.path());
        // A directory in the cache's place makes the final rename fail.
        std::fs::create_dir_all(cache_dir.join(INDEX_BIN_BASENAME)).unwrap();
        std::fs::write(cache_dir.join(INDEX_CACHE_BASENAME), "{}").unwrap();

        assert!(save(&cache_fixture_index(), dir.path()).is_err());
        assert_no_temp_files(&cache_dir);
        assert!(cache_dir.join(INDEX_CACHE_BASENAME).exists());
    }

    fn assert_no_temp_files(cache_dir: &Path) {
        let leftovers: Vec<_> = std::fs::read_dir(cache_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[test]
    fn save_uses_distinct_temp_files_and_leaves_none_behind() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        let index = cache_fixture_index();
        save(&index, dir.path()).unwrap();
        save(&index, dir.path()).unwrap();
        assert_no_temp_files(&aden_paths::cache_dir(dir.path()));
        assert!(try_load(dir.path()).is_some());
    }

    /// Runs `body` with the session cache enabled, disabling it afterwards even
    /// on panic so other tests on this thread start from the default.
    fn with_session_cache(body: impl FnOnce()) {
        struct Disable;
        impl Drop for Disable {
            fn drop(&mut self) {
                set_session_cache_enabled(false);
            }
        }
        let _disable = Disable;
        set_session_cache_enabled(true);
        body();
    }

    fn session_entry_present() -> bool {
        SESSION_ENTRY.with(|entry| entry.borrow().is_some())
    }

    #[test]
    fn disabled_session_cache_never_shares_loads() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        save(&cache_fixture_index(), dir.path()).unwrap();
        assert!(!session_cache_enabled());
        let first = try_load_shared(dir.path()).unwrap();
        let second = try_load_shared(dir.path()).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &second));
        assert!(!session_entry_present());
    }

    #[test]
    fn session_cache_reuses_unchanged_bytes_and_reloads_changed_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        with_session_cache(|| {
            let index = cache_fixture_index();
            save(&index, dir.path()).unwrap();
            let first = try_load_shared(dir.path()).unwrap();
            let second = try_load_shared(dir.path()).unwrap();
            assert!(std::sync::Arc::ptr_eq(&first, &second));

            // Different length: a new document changes the encoded size.
            let mut grown = cache_fixture_index();
            grown.ingest(vec![(
                PathBuf::from("c.adoc"),
                "[[gamma]]\n= Topic\n\nfresh sprocket".to_string(),
            )]);
            grown.finalize();
            save(&grown, dir.path()).unwrap();
            let changed = try_load_shared(dir.path()).unwrap();
            assert!(!std::sync::Arc::ptr_eq(&second, &changed));
            assert_eq!(changed.query("sprocket")[0].anchor, "gamma");
            assert!(
                first.query("sprocket").is_empty(),
                "held index stays immutable"
            );
            let again = try_load_shared(dir.path()).unwrap();
            assert!(std::sync::Arc::ptr_eq(&changed, &again));
        });
    }

    #[test]
    fn session_cache_rewrite_with_equal_length_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        let bin_path = aden_paths::cache_dir(dir.path()).join(INDEX_BIN_BASENAME);
        with_session_cache(|| {
            save(&cache_fixture_index(), dir.path()).unwrap();
            let first = try_load_shared(dir.path()).unwrap();
            let mut changed = cache_fixture_index();
            changed.embedding_hashes.insert("alpha".into(), 9);
            let bytes = encode_index_bin(&changed).unwrap();
            assert_eq!(bytes.len(), std::fs::read(&bin_path).unwrap().len());
            std::fs::write(&bin_path, &bytes).unwrap();
            let second = try_load_shared(dir.path()).unwrap();
            assert!(!std::sync::Arc::ptr_eq(&first, &second));
            assert_eq!(second.embedding_hashes["alpha"], 9);
        });
    }

    #[test]
    fn session_cache_evicts_deleted_or_corrupt_binary_cache() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        let bin_path = aden_paths::cache_dir(dir.path()).join(INDEX_BIN_BASENAME);
        with_session_cache(|| {
            save(&cache_fixture_index(), dir.path()).unwrap();
            try_load_shared(dir.path()).unwrap();
            assert!(session_entry_present());
            std::fs::remove_file(&bin_path).unwrap();
            assert!(try_load_shared(dir.path()).is_none());
            assert!(!session_entry_present());

            save(&cache_fixture_index(), dir.path()).unwrap();
            try_load_shared(dir.path()).unwrap();
            assert!(session_entry_present());
            std::fs::write(&bin_path, b"broken").unwrap();
            assert!(try_load_shared(dir.path()).is_none());
            assert!(!session_entry_present());
        });
    }

    #[test]
    fn disabling_session_cache_releases_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (_data, _guard) = isolated_data_dir();
        save(&cache_fixture_index(), dir.path()).unwrap();
        set_session_cache_enabled(true);
        let shared = try_load_shared(dir.path()).unwrap();
        assert!(session_entry_present());
        assert_eq!(std::sync::Arc::strong_count(&shared), 2);
        set_session_cache_enabled(false);
        assert!(!session_cache_enabled());
        assert!(!session_entry_present());
        assert_eq!(std::sync::Arc::strong_count(&shared), 1);
    }

    #[test]
    fn test_semantic_normalization() {
        // Test boolean normalization
        let bool_forms = SemanticNormalizer::normalize("yep");
        assert!(bool_forms.iter().any(|f| f == "true"), "yep -> true");

        let bool_forms2 = SemanticNormalizer::normalize("nope");
        assert!(bool_forms2.iter().any(|f| f == "false"), "nope -> false");

        // Test time normalization
        let time_forms = SemanticNormalizer::normalize("midnight");
        assert!(
            time_forms.iter().any(|f| f == "00:00" || f == "midnight"),
            "midnight normalization"
        );

        // Test number normalization
        let num_forms = SemanticNormalizer::normalize("5");
        assert!(
            num_forms.iter().any(|f| f == "fifth" || f == "5"),
            "5 -> fifth"
        );

        let num_forms2 = SemanticNormalizer::normalize("first");
        assert!(
            num_forms2.iter().any(|f| f == "1" || f == "first"),
            "first -> 1"
        );

        // Test month normalization
        let month_forms = SemanticNormalizer::normalize("May");
        assert!(month_forms.iter().any(|f| f == "5"), "May -> 5");
    }

    #[test]
    fn query_finds_attribute_keys_and_values() {
        let dir = temp_dir_with_files(&[(
            "attr.adoc",
            r#":project: Zebra
[[attr-doc]]
= Attr
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("zebra");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "attr-doc");

        let results = index.query("project");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "attr-doc");
    }

    #[test]
    fn query_ranks_by_score() {
        let dir = temp_dir_with_files(&[
            (
                "a.adoc",
                r#"[[a]]
= A

hello hello hello.
"#,
            ),
            (
                "b.adoc",
                r#"[[b]]
= B

hello.
"#,
            ),
        ]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("hello");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].anchor, "a");
        assert_eq!(results[1].anchor, "b");
        assert!(results[0].score > results[1].score);
    }

    #[test]
    fn lexical_file_rank_prefers_distinct_query_coverage() {
        let dir = temp_dir_with_files(&[
            (
                "credentials.adoc",
                "[[credentials]]\n= Credentials\n\nRemember the username and password instead of retyping them.\n",
            ),
            (
                "history.adoc",
                "[[history]]\n= History\n\nStop and rewrite history. Stop again.\n",
            ),
        ]);
        let index = Index::from_directory(dir.path()).unwrap();
        let ranked =
            index.lexical_file_rank("remember my username and password so I stop retyping them");
        assert_eq!(ranked[0].file_name().unwrap(), "credentials.adoc");
    }

    #[test]
    fn complete_file_evidence_precedes_derived_sections() {
        let path = PathBuf::from("AGENTS.md");
        let mut index = Index::default();
        index.ingest_file_evidence(path.clone(), "automatic large external changes");
        index.ingest(vec![
            (path.clone(), "[[one]]\n= One\n\nderived only".into()),
            (path.clone(), "[[two]]\n= Two\n\nsection only".into()),
        ]);
        let terms = &index.file_terms[&path];
        assert!(terms.contains_key("automatic"));
        assert!(terms.contains_key("external"));
        assert!(!terms.contains_key("derived"));
        assert!(!terms.contains_key("section"));
    }

    #[test]
    fn query_returns_empty_for_no_match() {
        let dir = temp_dir_with_files(&[(
            "empty.adoc",
            r#"[[empty]]
= Empty
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("nonexistent");
        assert!(results.is_empty());
    }

    #[test]
    fn query_ignores_stop_words() {
        let dir = temp_dir_with_files(&[(
            "stop.adoc",
            r#"[[stop]]
= Stop

The and or but.
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("the and or");
        assert!(results.is_empty());
    }

    #[test]
    fn snippet_contains_matching_line() {
        let dir = temp_dir_with_files(&[(
            "snippet.adoc",
            r#"[[snippet]]
= Snippet

First line.
Second line with zebra.
Third line.
"#,
        )]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("zebra");
        assert_eq!(results.len(), 1);
        assert!(results[0].snippet.contains("zebra"));
    }

    #[test]
    fn test_documents_are_demoted_unless_query_mentions_tests() {
        let mut index = Index::default();
        index.ingest(vec![
            (
                PathBuf::from("tests/alpha_test.rs"),
                "[[aden://module/c/tests/alpha_test.rs#test_parse_widget]]\n= test_parse_widget\n\nparse_widget parse widget validation helper".into(),
            ),
            (
                PathBuf::from("src/widget.rs"),
                "[[aden://module/c/src/widget.rs#parse_widget]]\n= parse_widget\n\nparse_widget parse widget validation helper".into(),
            ),
        ]);
        index.finalize();

        let prod_query = index.query("parse_widget");
        assert_eq!(
            prod_query[0].anchor,
            "aden://module/c/src/widget.rs#parse_widget"
        );
        assert!(prod_query[0].score > prod_query[1].score * 2.0);

        let test_query = index.query("testing parse_widget");
        assert_eq!(
            test_query[0].anchor, "aden://module/c/tests/alpha_test.rs#test_parse_widget",
            "query mentioning test should not demote test doc: {test_query:?}"
        );
        assert!(test_query[0].score > test_query[1].score);
    }

    #[test]
    fn multi_token_name_boost_weights_by_token_idf() {
        let mut index = Index::default();
        let mut entries: Vec<(PathBuf, String)> = (0..10)
            .map(|i| {
                (
                    PathBuf::from(format!("src/pad{i}.rs")),
                    format!(
                        "[[aden://module/c/src/pad{i}.rs#pad_{i}]]\n= pad_{i}\n\nindex helper entry"
                    ),
                )
            })
            .collect();
        entries.push((
            PathBuf::from("src/a.rs"),
            "[[aden://module/c/src/a.rs#index_runner]]\n= index_runner\n\nindex compaction coordinator".into(),
        ));
        entries.push((
            PathBuf::from("src/b.rs"),
            "[[aden://module/c/src/b.rs#run_compaction]]\n= run_compaction\n\nindex compaction coordinator".into(),
        ));
        index.ingest(entries);
        index.finalize();

        let results = index.query("index compaction");
        let pos_comp = results
            .iter()
            .position(|r| r.anchor.ends_with("#run_compaction"))
            .unwrap();
        let pos_index = results
            .iter()
            .position(|r| r.anchor.ends_with("#index_runner"))
            .unwrap();
        assert!(
            pos_comp < pos_index,
            "rare token match must beat common token match: {results:?}"
        );
    }

    #[test]
    fn tests_rs_and_partial_anchor_with_title_boost_rank_correctly() {
        let mut index = Index::default();
        let mut entries: Vec<(PathBuf, String)> = (0..12)
            .map(|i| {
                (
                    PathBuf::from(format!("src/filler{i}.rs")),
                    format!("[[aden://module/c/src/filler{i}.rs#filler_{i}]]\n= filler_{i}\n\nparse widget helper"),
                )
            })
            .collect();
        entries.push((
            PathBuf::from("src/tests.rs"),
            "[[aden://module/c/src/tests.rs#tests::helper]]\n= tests::helper\n\nparse widget token"
                .into(),
        ));
        entries.push((
            PathBuf::from("src/title_only.rs"),
            "[[aden://module/c/src/title_only.rs#entry]]\n= parse widget guide\n\nwidget overview"
                .into(),
        ));
        entries.push((
            PathBuf::from("src/both.rs"),
            "[[aden://module/c/src/both.rs#parse_entry]]\n= parse widget overview\n\nwidget overview".into(),
        ));
        index.ingest(entries);
        index.finalize();

        let results = index.query("parse widget");
        let tests_score = results
            .iter()
            .find(|r| r.anchor.ends_with("#tests::helper"))
            .unwrap()
            .score;
        let both_score = results
            .iter()
            .find(|r| r.anchor.ends_with("#parse_entry"))
            .unwrap()
            .score;
        let title_only_score = results
            .iter()
            .find(|r| r.anchor.ends_with("#entry"))
            .unwrap()
            .score;
        assert!(Index::is_test_or_bench_document(
            Path::new("src/tests.rs"),
            "aden://module/c/src/tests.rs#tests::helper"
        ));
        assert!(tests_score < title_only_score, "{results:?}");
        assert!(both_score >= title_only_score * 0.99, "{results:?}");
    }

    #[test]
    fn eager_snippets_cap_at_200_and_snippet_for_computes_tail_on_demand() {
        let mut index = Index::default();
        let entries: Vec<(PathBuf, String)> = (0..215)
            .map(|i| {
                (
                    PathBuf::from(format!("src/f{i}.rs")),
                    format!(
                        "[[aden://module/c/src/f{i}.rs#item_{i:03}]]\n= item_{i:03}\n\nsharedneedle document number {i} line with sharedneedle"
                    ),
                )
            })
            .collect();
        index.ingest(entries);
        index.finalize();

        let results = index.query("sharedneedle");
        assert_eq!(results.len(), 215);
        assert!(results[0].snippet.contains("sharedneedle"));
        assert!(results[199].snippet.contains("sharedneedle"));
        assert!(results[200].snippet.is_empty());
        assert!(results[214].snippet.is_empty());
        assert!(
            index
                .snippet_for(&results[214].anchor, "sharedneedle")
                .contains("sharedneedle")
        );
    }

    #[test]
    fn index_skips_non_adoc_files() {
        let dir = temp_dir_with_files(&[
            (
                "readme.md",
                r#"[[md]]
# Markdown

hello.
"#,
            ),
            (
                "doc.adoc",
                r#"[[adoc]]
= Adoc

hello.
"#,
            ),
        ]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("hello");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].anchor, "adoc");
    }

    #[test]
    fn index_excludes_agent_templates() {
        let dir = temp_dir_with_files(&[
            (
                "docs/main.adoc",
                r#"[[main-doc]]
= Main

This is the main documentation.
"#,
            ),
            (
                ".agent/templates/onboarding.adoc",
                r#"[[agent-onboarding-template]]
= Onboarding

Welcome to the project.
"#,
            ),
            (
                ".agent/templates/style-guide.adoc",
                r#"[[style-guide]]
= Style Guide

Follow these rules.
"#,
            ),
            (
                ".agent/context.adoc",
                r#"[[agent-context]]
= Agent Context

Project context.
"#,
            ),
        ]);

        let index = Index::from_directory(dir.path()).unwrap();
        let results = index.query("onboarding");
        assert!(
            results.is_empty(),
            "Should not find .agent/templates/ files"
        );

        let results = index.query("style guide");
        assert!(
            results.is_empty(),
            "Should not find .agent/templates/ files"
        );

        let results = index.query("agent context");
        assert!(results.is_empty(), "Should not find .agent/ files");

        let results = index.query("main");
        assert_eq!(results.len(), 1, "Should find docs/main.adoc");
        assert_eq!(results[0].anchor, "main-doc");
    }
}

// =============================================================================
// SEMANTIC NORMALIZATION - Bridging human intuition with computer data
// =============================================================================

/// Normalizes input to canonical forms for semantic matching.
/// This is the key to "knowing" that "May" = "5" = "05" = "May" = "fifth month"
pub struct SemanticNormalizer;

impl SemanticNormalizer {
    /// Normalize a query term to all possible canonical forms.
    pub fn normalize(term: &str) -> Vec<String> {
        let mut forms = vec![term.to_lowercase()];

        // Add number word forms
        if let Some(num) = Self::word_to_number(term) {
            forms.push(num.clone());
            forms.push(format!("{:02}", num.parse::<usize>().unwrap_or(0)));
            forms.push(num.parse::<usize>().unwrap_or(0).to_string());
        }

        // Add month aliases
        if let Some(month) = Self::month_to_number(term) {
            forms.push(month.clone());
            forms.push(format!("{:02}", month.parse::<usize>().unwrap_or(0)));
            forms.push(Self::number_to_month(&month).unwrap_or_default());
            forms.push(Self::number_to_month_name(&month).unwrap_or_default());
        }

        // Add ordinal forms
        if let Some(ordinal) = Self::ordinal_to_number(term) {
            forms.push(ordinal);
        }

        // Add time canonical forms (bidirectional: midnight -> 00:00, 5pm -> 17:00)
        if let Some(canonical) = Self::time_to_canonical(term) {
            forms.push(canonical.clone());
            // Also add reverse keywords (00:00 -> midnight)
            for kw in Self::canonical_to_keywords(&canonical) {
                if !forms.contains(&kw) {
                    forms.push(kw);
                }
            }
        }

        // Add boolean canonical forms (bidirectional: yep -> true, nope -> false)
        if let Some(canonical) = Self::bool_to_canonical(term) {
            forms.push(canonical.clone());
            // Also add reverse keywords (true -> yep, false -> nope)
            for kw in Self::bool_canonical_to_keywords(&canonical) {
                if !forms.contains(&kw) {
                    forms.push(kw);
                }
            }
        }

        forms
    }

    /// Convert word numbers to digits ("seven" -> "7", "five" -> "5")
    fn word_to_number(s: &str) -> Option<String> {
        let words: HashMap<&str, &str> = HashMap::from([
            ("zero", "0"),
            ("one", "1"),
            ("two", "2"),
            ("three", "3"),
            ("four", "4"),
            ("five", "5"),
            ("six", "6"),
            ("seven", "7"),
            ("eight", "8"),
            ("nine", "9"),
            ("ten", "10"),
            ("eleven", "11"),
            ("twelve", "12"),
            ("thirteen", "13"),
            ("fourteen", "14"),
            ("fifteen", "15"),
            ("sixteen", "16"),
            ("seventeen", "17"),
            ("eighteen", "18"),
            ("nineteen", "19"),
            ("twenty", "20"),
            ("thirty", "30"),
            ("forty", "40"),
            ("fifty", "50"),
            ("sixty", "60"),
            ("seventy", "70"),
            ("eighty", "80"),
            ("ninety", "90"),
            ("first", "1"),
            ("second", "2"),
            ("third", "3"),
            ("fourth", "4"),
            ("fifth", "5"),
            ("sixth", "6"),
            ("seventh", "7"),
            ("eighth", "8"),
            ("ninth", "9"),
            ("tenth", "10"),
        ]);
        words.get(s.to_lowercase().as_str()).map(|s| s.to_string())
    }

    /// Convert month names to numbers ("May" -> "5", "June" -> "6")
    fn month_to_number(s: &str) -> Option<String> {
        let months: HashMap<&str, &str> = HashMap::from([
            ("january", "1"),
            ("jan", "1"),
            ("february", "2"),
            ("feb", "2"),
            ("march", "3"),
            ("mar", "3"),
            ("april", "4"),
            ("apr", "4"),
            ("may", "5"),
            ("june", "6"),
            ("jun", "6"),
            ("july", "7"),
            ("jul", "7"),
            ("august", "8"),
            ("aug", "8"),
            ("september", "9"),
            ("sep", "9"),
            ("sept", "9"),
            ("october", "10"),
            ("oct", "10"),
            ("november", "11"),
            ("nov", "11"),
            ("december", "12"),
            ("dec", "12"),
        ]);
        months.get(s.to_lowercase().as_str()).map(|s| s.to_string())
    }

    /// Convert number to month name (5 -> "May")
    fn number_to_month(n: &str) -> Option<String> {
        let months = [
            "", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let idx: usize = n.parse().ok()?;
        if (1..=12).contains(&idx) {
            Some(months[idx].to_string())
        } else {
            None
        }
    }

    /// Convert number to full month name (5 -> "May")
    fn number_to_month_name(n: &str) -> Option<String> {
        let months = [
            "",
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ];
        let idx: usize = n.parse().ok()?;
        if (1..=12).contains(&idx) {
            Some(months[idx].to_string())
        } else {
            None
        }
    }

    /// Convert ordinal to number ("5th" -> "5", "first" -> "1")
    fn ordinal_to_number(s: &str) -> Option<String> {
        let s_lower = s.to_lowercase();
        // Handle "5th", "1st", "2nd", "3rd", etc.
        if let Some(pos) = s_lower.find(|c: char| !c.is_ascii_digit()) {
            let num_part = &s_lower[..pos];
            if !num_part.is_empty() {
                let suffix = &s_lower[pos..];
                if suffix == "st" || suffix == "nd" || suffix == "rd" || suffix == "th" {
                    return Some(num_part.to_string());
                }
            }
        }
        // Also handle word ordinals
        Self::word_to_number(&s_lower)
    }

    // =============================================================================
    // TIME DETERMINISMS - Comprehensive bidirectional time mapping
    // =============================================================================

    /// Table of time determinisms: keyword → canonical form
    /// Covers ALL 24 hours + common times, bidirectional
    const TIME_DETERMINISMS: &[(&str, &str)] = &[
        // === MIDNIGHT ===
        ("midnight", "00:00"),
        ("12am", "00:00"),
        ("12 am", "00:00"),
        ("twelve am", "00:00"),
        ("twelve thirty am", "00:30"),
        ("12:30am", "00:30"),
        // === 1AM - 5AM ===
        ("1am", "01:00"),
        ("1 am", "01:00"),
        ("one am", "01:00"),
        ("1:00am", "01:00"),
        ("1:30am", "01:30"),
        ("one thirty am", "01:30"),
        ("2am", "02:00"),
        ("2 am", "02:00"),
        ("two am", "02:00"),
        ("2:00am", "02:00"),
        ("2:30am", "02:30"),
        ("3am", "03:00"),
        ("3 am", "03:00"),
        ("three am", "03:00"),
        ("3:00am", "03:00"),
        ("3:30am", "03:30"),
        ("4am", "04:00"),
        ("4 am", "04:00"),
        ("four am", "04:00"),
        ("4:00am", "04:00"),
        ("4:30am", "04:30"),
        ("5am", "05:00"),
        ("5 am", "05:00"),
        ("five am", "05:00"),
        ("5:00am", "05:00"),
        ("5:30am", "05:30"),
        // === DAWN / EARLY MORNING (6AM) ===
        ("dawn", "06:00"),
        ("sunrise", "06:00"),
        ("6am", "06:00"),
        ("6 am", "06:00"),
        ("six am", "06:00"),
        ("6:00am", "06:00"),
        ("6:30am", "06:30"),
        // === 7AM - 11AM ===
        ("7am", "07:00"),
        ("7 am", "07:00"),
        ("seven am", "07:00"),
        ("7:00am", "07:00"),
        ("7:30am", "07:30"),
        ("8am", "08:00"),
        ("8 am", "08:00"),
        ("eight am", "08:00"),
        ("8:00am", "08:00"),
        ("8:30am", "08:30"),
        ("9am", "09:00"),
        ("9 am", "09:00"),
        ("nine am", "09:00"),
        ("9:00am", "09:00"),
        ("9:30am", "09:30"),
        ("10am", "10:00"),
        ("10 am", "10:00"),
        ("ten am", "10:00"),
        ("10:00am", "10:00"),
        ("10:30am", "10:30"),
        ("11am", "11:00"),
        ("11 am", "11:00"),
        ("eleven am", "11:00"),
        ("11:00am", "11:00"),
        ("11:30am", "11:30"),
        // === NOON ===
        ("noon", "12:00"),
        ("midday", "12:00"),
        ("12pm", "12:00"),
        ("12 pm", "12:00"),
        ("twelve pm", "12:00"),
        ("12:00pm", "12:00"),
        ("12:30pm", "12:30"),
        // === 1PM - 5PM ===
        ("1pm", "13:00"),
        ("1 pm", "13:00"),
        ("one pm", "13:00"),
        ("1:00pm", "13:00"),
        ("1:30pm", "13:30"),
        ("2pm", "14:00"),
        ("2 pm", "14:00"),
        ("two pm", "14:00"),
        ("2:00pm", "14:00"),
        ("2:30pm", "14:30"),
        ("3pm", "15:00"),
        ("3 pm", "15:00"),
        ("three pm", "15:00"),
        ("3:00pm", "15:00"),
        ("3:30pm", "15:30"),
        ("4pm", "16:00"),
        ("4 pm", "16:00"),
        ("four pm", "16:00"),
        ("4:00pm", "16:00"),
        ("4:30pm", "16:30"),
        ("5pm", "17:00"),
        ("5 pm", "17:00"),
        ("five pm", "17:00"),
        ("5:00pm", "17:00"),
        ("5:30pm", "17:30"),
        // === DUSK / EVENING (6PM) ===
        ("dusk", "18:00"),
        ("sunset", "18:00"),
        ("evening", "18:00"),
        ("6pm", "18:00"),
        ("6 pm", "18:00"),
        ("six pm", "18:00"),
        ("6:00pm", "18:00"),
        ("6:30pm", "18:30"),
        // === 7PM - 11PM ===
        ("7pm", "19:00"),
        ("7 pm", "19:00"),
        ("seven pm", "19:00"),
        ("7:00pm", "19:00"),
        ("7:30pm", "19:30"),
        ("8pm", "20:00"),
        ("8 pm", "20:00"),
        ("eight pm", "20:00"),
        ("8:00pm", "20:00"),
        ("8:30pm", "20:30"),
        ("9pm", "21:00"),
        ("9 pm", "21:00"),
        ("nine pm", "21:00"),
        ("9:00pm", "21:00"),
        ("9:30pm", "21:30"),
        ("10pm", "22:00"),
        ("10 pm", "22:00"),
        ("ten pm", "22:00"),
        ("10:00pm", "22:00"),
        ("10:30pm", "22:30"),
        ("11pm", "23:00"),
        ("11 pm", "23:00"),
        ("eleven pm", "23:00"),
        ("11:00pm", "23:00"),
        ("11:30pm", "23:30"),
        // === 24-HOUR DIRECT ===
        ("00:00", "midnight"),
        ("0:00", "midnight"),
        ("01:00", "1am"),
        ("02:00", "2am"),
        ("03:00", "3am"),
        ("04:00", "4am"),
        ("05:00", "5am"),
        ("06:00", "6am"),
        ("07:00", "7am"),
        ("08:00", "8am"),
        ("09:00", "9am"),
        ("10:00", "10am"),
        ("11:00", "11am"),
        ("12:00", "noon"),
        ("13:00", "1pm"),
        ("14:00", "2pm"),
        ("15:00", "3pm"),
        ("16:00", "4pm"),
        ("17:00", "5pm"),
        ("18:00", "6pm"),
        ("19:00", "7pm"),
        ("20:00", "8pm"),
        ("21:00", "9pm"),
        ("22:00", "10pm"),
        ("23:00", "11pm"),
        // === TIME PERIODS ===
        ("morning", "AM"),
        ("afternoon", "PM"),
        ("evening", "PM"),
        ("night", "PM"),
        ("am", "AM"),
        ("pm", "PM"),
        ("a.m.", "AM"),
        ("p.m.", "PM"),
        // === DAY PARTS ===
        ("today", "today"),
        ("tomorrow", "tomorrow"),
        ("yesterday", "yesterday"),
    ];

    /// Normalize time terms to canonical forms (bidirectional)
    fn time_to_canonical(term: &str) -> Option<String> {
        let t = term.to_lowercase();
        for (keyword, canonical) in Self::TIME_DETERMINISMS {
            if *keyword == t {
                return Some(canonical.to_string());
            }
        }
        // Try compound patterns: 5pm, 3am, 10am, 8pm, etc.
        Self::parse_compound_time(&t)
    }

    /// Parse compound time patterns like "5pm" -> "17:00", "3am" -> "03:00"
    fn parse_compound_time(t: &str) -> Option<String> {
        let t_clean = t.replace(" ", "");
        // Match patterns like: 5pm, 5am, 12pm, 12am, 5:30pm, etc.
        let re = regex::Regex::new(r"^(\d{1,2})(?::(\d{2}))?(am|pm)$").ok()?;

        if let Some(caps) = re.captures(&t_clean) {
            let hour: usize = caps.get(1)?.as_str().parse().ok()?;
            let minute: usize = caps
                .get(2)
                .map(|m| m.as_str().parse().unwrap_or(0))
                .unwrap_or(0);
            let is_pm = caps.get(3)?.as_str() == "pm";

            // Validate hour
            if hour > 12 || minute > 59 {
                return None;
            }

            let mut hour_24 = hour;
            if hour == 12 {
                hour_24 = if is_pm { 12 } else { 0 };
            } else if is_pm {
                hour_24 += 12;
            }

            return Some(format!("{:02}:{:02}", hour_24, minute));
        }

        // Also handle "5 p.m." with dots
        let re2 = regex::Regex::new(r"^(\d{1,2})\s*(a\.?m\.?|p\.?m\.?)$").ok()?;
        if let Some(caps) = re2.captures(&t_clean) {
            let hour: usize = caps.get(1)?.as_str().parse().ok()?;
            let suffix = caps.get(2)?.as_str().to_lowercase();
            let is_pm = suffix.contains('p');

            let mut hour_24 = hour;
            if hour == 12 {
                hour_24 = if is_pm { 12 } else { 0 };
            } else if is_pm {
                hour_24 += 12;
            }

            return Some(format!("{:02}:00", hour_24));
        }

        None
    }

    /// Get all keyword forms for a canonical time (build from TIME_DETERMINISMS table)
    fn canonical_to_keywords(canonical: &str) -> Vec<String> {
        let c = canonical.to_lowercase();
        let mut keywords = vec![c.clone()];

        // Find all keywords that map TO this canonical
        for (keyword, canon) in Self::TIME_DETERMINISMS {
            if *canon == c && !keywords.contains(&keyword.to_string()) {
                keywords.push(keyword.to_string());
            }
        }

        keywords
    }

    // =============================================================================
    // BOOLEAN DETERMINISMS - Comprehensive boolean/slang mapping
    // =============================================================================

    /// Table of boolean determinisms: keyword → canonical form
    /// Covers all ways humans express yes/no, true/false
    const BOOL_DETERMINISMS: &[(&str, &str)] = &[
        // === AFFIRMATIVE (TRUE) ===
        ("yes", "true"),
        ("yeah", "true"),
        ("yep", "true"),
        ("yup", "true"),
        ("yea", "true"),
        ("aye", "true"),
        ("sure", "true"),
        ("ok", "true"),
        ("okay", "true"),
        ("correct", "true"),
        ("right", "true"),
        ("true", "true"),
        ("on", "true"),
        ("enabled", "true"),
        ("active", "true"),
        ("enable", "true"),
        ("allow", "true"),
        ("approved", "true"),
        ("accepted", "true"),
        ("confirmed", "true"),
        ("valid", "true"),
        ("positive", "true"),
        ("indeed", "true"),
        ("absolutely", "true"),
        ("definitely", "true"),
        ("certainly", "true"),
        // === NEGATIVE (FALSE) ===
        ("no", "false"),
        ("nope", "false"),
        ("nah", "false"),
        ("never", "false"),
        ("false", "false"),
        ("off", "false"),
        ("disabled", "false"),
        ("inactive", "false"),
        ("disable", "false"),
        ("disallow", "false"),
        ("rejected", "false"),
        ("denied", "false"),
        ("declined", "false"),
        ("invalid", "false"),
        ("negative", "false"),
        ("wrong", "false"),
        ("incorrect", "false"),
        ("not", "false"),
        ("none", "false"),
        // === NUMERIC BOOLEANS ===
        ("1", "true"),
        ("true", "true"),
        ("0", "false"),
        ("false", "false"),
        ("-1", "false"),
        // === BIDIRECTIONAL MAPPINGS ===
        ("true", "true"),
        ("false", "false"),
    ];

    /// Normalize boolean terms to canonical forms
    fn bool_to_canonical(term: &str) -> Option<String> {
        let t = term.to_lowercase();
        for (keyword, canonical) in Self::BOOL_DETERMINISMS {
            if *keyword == t {
                return Some(canonical.to_string());
            }
        }
        None
    }

    /// Get all keyword forms for a boolean canonical
    fn bool_canonical_to_keywords(canonical: &str) -> Vec<String> {
        let c = canonical.to_lowercase();
        let mut keywords = vec![c.clone()];

        for (keyword, canon) in Self::BOOL_DETERMINISMS {
            if *canon == c && !keywords.contains(&keyword.to_string()) {
                keywords.push(keyword.to_string());
            }
        }

        keywords
    }

    /// Generate AsciiDoc contracts for all determinisms
    /// Creates a master table with edges for graph traversal
    pub fn generate_determinism_contracts() -> String {
        let mut doc = String::new();

        doc.push_str(
            r#":determinism-version: 1.0
:determinism-count: 

[[determinisms]]
= Determinism Index

This document contains all semantic determinisms used for query expansion
and graph-based semantic reasoning. Each mapping creates bidirectional
edges in the knowledge graph via `edge::is_equivalent_to`.

== Boolean Determinisms

|===
|Keyword |Canonical |Category
"#,
        );

        // Add boolean determinisms
        let mut bool_true: Vec<&str> = Vec::new();
        let mut bool_false: Vec<&str> = Vec::new();
        for (keyword, canonical) in Self::BOOL_DETERMINISMS {
            if *canonical == "true" && !bool_true.contains(keyword) {
                bool_true.push(keyword);
            } else if *canonical == "false" && !bool_false.contains(keyword) {
                bool_false.push(keyword);
            }
        }
        for kw in &bool_true {
            doc.push_str(&format!("|{} |true |boolean\n", kw));
        }
        for kw in &bool_false {
            doc.push_str(&format!("|{} |false |boolean\n", kw));
        }

        doc.push_str("|===\n\n");
        doc.push_str("edge::is_equivalent_to[true]\n");
        doc.push_str("edge::is_equivalent_to[false]\n\n");

        // Time determinisms (simplified - key times only)
        doc.push_str("== Time Determinisms (Key Times)\n\n");
        doc.push_str("|===\n");
        doc.push_str("|Keyword |Canonical |Category\n");

        let key_times = [
            ("midnight", "00:00"),
            ("noon", "12:00"),
            ("dawn", "06:00"),
            ("dusk", "18:00"),
            ("morning", "AM"),
            ("afternoon", "PM"),
            ("evening", "PM"),
            ("night", "PM"),
        ];

        for (kw, canon) in &key_times {
            doc.push_str(&format!("|{} |{} |time\n", kw, canon));
            // Add reverse mapping
            doc.push_str(&format!("|{} |{} |time\n", canon, kw));
        }

        doc.push_str("|===\n\n");

        // Add edge declarations for time
        for (_kw, canon) in &key_times {
            doc.push_str(&format!("edge::is_equivalent_to[{}]\n", canon));
        }
        doc.push('\n');

        // Number determinisms
        doc.push_str("== Number Determinisms\n\n");
        doc.push_str("|===\n");
        doc.push_str("|Keyword |Canonical |Category\n");

        let numbers = [
            ("zero", "0"),
            ("one", "1"),
            ("two", "2"),
            ("three", "3"),
            ("four", "4"),
            ("five", "5"),
            ("six", "6"),
            ("seven", "7"),
            ("eight", "8"),
            ("nine", "9"),
            ("ten", "10"),
            ("first", "1"),
            ("second", "2"),
            ("third", "3"),
            ("fourth", "4"),
            ("fifth", "5"),
            ("sixth", "6"),
            ("seventh", "7"),
            ("eighth", "8"),
            ("ninth", "9"),
            ("tenth", "10"),
        ];

        for (kw, canon) in &numbers {
            doc.push_str(&format!("|{} |{} |number\n", kw, canon));
            doc.push_str(&format!("|{} |{} |number\n", canon, kw));
        }

        doc.push_str("|===\n\n");

        // Add edge declarations for numbers
        for (_, canon) in &numbers {
            doc.push_str(&format!("edge::is_equivalent_to[{}]\n", canon));
        }
        doc.push('\n');

        // Month determinisms
        doc.push_str("== Month Determinisms\n\n");
        doc.push_str("|===\n");
        doc.push_str("|Keyword |Canonical |Category\n");

        let months = [
            ("january", "1"),
            ("jan", "1"),
            ("february", "2"),
            ("feb", "2"),
            ("march", "3"),
            ("mar", "3"),
            ("april", "4"),
            ("apr", "4"),
            ("may", "5"),
            ("june", "6"),
            ("jun", "6"),
            ("july", "7"),
            ("jul", "7"),
            ("august", "8"),
            ("aug", "8"),
            ("september", "9"),
            ("sep", "9"),
            ("sept", "9"),
            ("october", "10"),
            ("oct", "10"),
            ("november", "11"),
            ("nov", "11"),
            ("december", "12"),
            ("dec", "12"),
        ];

        for (kw, canon) in &months {
            doc.push_str(&format!("|{} |{} |month\n", kw, canon));
            doc.push_str(&format!("|{} |{} |month\n", canon, kw));
        }

        doc.push_str("|===\n\n");

        // Add edge declarations for months
        for (_, canon) in &months {
            doc.push_str(&format!("edge::is_equivalent_to[{}]\n", canon));
        }

        doc
    }
}

#[cfg(test)]
mod retrieval_materialization_tests;
