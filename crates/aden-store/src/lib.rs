// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Storage abstraction layer for the Aden knowledge graph.
//!
//! Defines the [`GraphStorage`] trait and provides a SQLite 3 WAL
//! implementation (`ADNS\x01`) with Postcard + `lz4_flex` serialization and a
//! consolidated 7-table schema (`files`, `nodes`, `node_bodies`, `bases`,
//! `edges`, `symbol_exact`, `meta`).
//!
//! ## Design Philosophy
//!
//! `.adoc` and source files are the source of truth. The storage layer is a
//! materialized view — fast reads, fast writes, swappable implementation.
//! Canonical merge bases are reconstructed lazily from stored documents, while
//! `bases` stores only sparse explicit overrides.

use aden_core::{Document, EdgeType, SourceSpan};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use thiserror::Error;

// ─── Serialization ───────────────────────────────────────────────────────────

/// Serialize any serde-compatible type to bytes using Postcard.
pub fn serialize<T: Serialize>(value: &T) -> Result<Vec<u8>, StoreError> {
    postcard::to_allocvec(value).map_err(|e| StoreError::Serialization(e.to_string()))
}

/// Deserialize bytes to any serde-compatible type using Postcard.
pub fn deserialize<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, StoreError> {
    postcard::from_bytes(bytes).map_err(|e| StoreError::Serialization(e.to_string()))
}

/// Serialize a Document to bytes.
pub fn serialize_document(doc: &Document) -> Result<Vec<u8>, StoreError> {
    serialize(doc)
}

/// Deserialize a Document from bytes.
///
/// Rehydrates `source_span` from attributes when absent — the read-side inverse
/// of [`aden_core::Document::with_span`]. Symbols persist their span only in
/// attributes (`source_file`/`start_line`/`end_line`/`start_byte`/`end_byte`);
/// without this the struct field is permanently `None` for every stored symbol,
/// so consumers reading `.source_span` (e.g. the dead-code linter) silently
/// degrade. Span-less nodes (prose/term/note) have no source attributes, so
/// `from_attributes` returns `None` and they are left untouched.
pub fn deserialize_document(bytes: &[u8]) -> Result<Document, StoreError> {
    let mut doc: Document = deserialize(bytes)?;
    if doc.source_span.is_none() {
        doc.source_span = aden_core::SourceSpan::from_attributes(&doc.attributes);
    }
    Ok(doc)
}

/// Serialize a Vec of (String, EdgeType) tuples to bytes.
pub fn serialize_edges(edges: &[(String, EdgeType)]) -> Result<Vec<u8>, StoreError> {
    postcard::to_allocvec(edges).map_err(|e| StoreError::Serialization(e.to_string()))
}

/// Deserialize a Vec of (String, EdgeType) tuples from bytes.
pub fn deserialize_edges(bytes: &[u8]) -> Result<Vec<(String, EdgeType)>, StoreError> {
    deserialize(bytes)
}

// ─── Key Builders ────────────────────────────────────────────────────────────

/// Build a document key.
pub fn doc_key(anchor: &str) -> String {
    format!("doc:{anchor}")
}

/// Field separator for composite keys. ASCII Unit Separator (0x1F) never
/// appears in anchors (which contain `:` `/` `#` etc.), so splitting on it is
/// unambiguous — unlike `:`, which collides with symbol anchors like
/// `aden://module/crate/file.rs#sym` and silently broke edge loading.
pub const KEY_SEP: char = '\u{1f}';

/// Build an edge key.
pub fn edge_key(src: &str, dst: &str, edge_type: &EdgeType) -> String {
    format!("edge{KEY_SEP}{src}{KEY_SEP}{dst}{KEY_SEP}{edge_type:?}")
}

/// Build an outgoing edge key.
pub fn outgoing_key(anchor: &str) -> String {
    format!("out:{anchor}")
}

/// Build an incoming edge key.
pub fn incoming_key(anchor: &str) -> String {
    format!("in:{anchor}")
}

/// Build an index key.
pub fn index_key(term: &str) -> String {
    format!("idx:{term}")
}

/// Build a metadata key.
pub fn meta_key(key: &str) -> String {
    format!("meta:{key}")
}

/// Build a base-snapshot key.
pub fn base_key(anchor: &str) -> String {
    format!("base:{anchor}")
}

// ─── Tree Names ──────────────────────────────────────────────────────────────

/// Legacy key-value store partition names (retained for API compatibility).
pub enum TreeName {
    Docs,
    SourceSpans,
    Edges,
    Outgoing,
    Incoming,
    Index,
    Meta,
    Bases,
}

impl TreeName {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Docs => "docs",
            Self::SourceSpans => "source_spans",
            Self::Edges => "edges",
            Self::Outgoing => "outgoing",
            Self::Incoming => "incoming",
            Self::Index => "index",
            Self::Meta => "meta",
            Self::Bases => "bases",
        }
    }
}

// ─── Graph Storage Trait ─────────────────────────────────────────────────────

/// Bounded candidate set returned by a persistent natural-symbol lexicon.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SymbolCandidateLookup {
    pub anchors: Vec<String>,
    /// Compact lexicon records inspected after exact-key probes. Zero means an
    /// exact natural-name index hit avoided a full anchor/record scan.
    pub records_scanned: usize,
    /// Number of normalized forms sent to Levenshtein evaluation after cheap
    /// length/substring gates, counting identical forms within a record once.
    pub distance_evaluations: usize,
    pub exact_index_hit: bool,
}

/// Discovered file metadata persisted in the normalized `files` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRecord {
    pub rel_path: String,
    pub mtime: Option<u64>,
    pub digest: Option<String>,
    pub disposition: Option<String>,
}

/// Visitor callback receiving `(anchor, raw_postcard_document_bytes)` without deserializing.
pub type RawDocVisitor<'a> = dyn FnMut(&str, &[u8]) -> Result<(), StoreError> + 'a;

/// Borrowed edge endpoints are valid for the duration of the callback.
pub type EdgeVisitor<'a> = dyn FnMut(&str, &str, EdgeType) -> Result<(), StoreError> + 'a;

/// The storage interface for the Aden knowledge graph.
///
/// This trait abstracts away the underlying storage engine. Implementations
/// can be SQLite WAL, in-memory fakes, or any other backend. The trait is
/// designed to evolve only via backwards-compatible default methods.
pub trait GraphStorage: Send + Sync {
    /// Get a document by anchor.
    fn get_document(&self, anchor: &str) -> Result<Option<Document>, StoreError>;

    /// Get all documents (for full graph rebuild).
    fn get_all_documents(&self) -> Result<HashMap<String, Document>, StoreError>;

    /// Visit every stored document in ascending anchor order, keeping only one
    /// decoded document alive at a time. `on_count` is invoked once with the
    /// exact number of documents that will be passed to `on_doc`.
    fn visit_documents_ordered(
        &self,
        on_count: &mut dyn FnMut(usize) -> Result<(), StoreError>,
        on_doc: &mut dyn FnMut(String, Document) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let mut anchors: Vec<String> = self.get_all_anchors()?.into_iter().collect();
        anchors.sort_unstable();
        on_count(anchors.len())?;
        for anchor in anchors {
            let doc = self
                .get_document(&anchor)?
                .ok_or_else(|| StoreError::NotFound(anchor.clone()))?;
            on_doc(anchor, doc)?;
        }
        Ok(())
    }

    /// Visit every stored document in ascending anchor order, yielding raw
    /// Postcard-encoded `Document` bytes matching [`serialize_document`] after
    /// [`deserialize_document`] rehydration. Returns `Ok(true)` when handled, or
    /// `Ok(false)` when callers must fall back to [`Self::visit_documents_ordered`].
    fn visit_raw_documents_ordered(
        &self,
        _on_count: &mut dyn FnMut(usize) -> Result<(), StoreError>,
        _on_raw_doc: &mut RawDocVisitor<'_>,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Read only anchor + source-span projections. Implementations should stream
    /// documents rather than retaining full bodies; navigation commands need
    /// these four fields and should not pay full-graph memory for them.
    fn get_source_spans(&self) -> Result<Vec<(String, SourceSpan)>, StoreError> {
        Ok(self
            .get_all_documents()?
            .into_iter()
            .filter_map(|(anchor, document)| document.source_span.map(|span| (anchor, span)))
            .collect())
    }

    /// Put a document.
    fn put_document(&self, doc: &Document) -> Result<(), StoreError>;

    /// Delete a document.
    fn delete_document(&self, anchor: &str) -> Result<(), StoreError>;

    /// Record the canonical contract text for `anchor` as produced by the
    /// last `gen` run — the `base` layer for three-way merges.
    ///
    /// Stored as the `emit_contract_document` text rather than a serialized
    /// struct: `parse_contract` is its exact inverse, so the round-trip is
    /// lossless, and text survives struct-schema evolution and stays
    /// debuggable with plain tools.
    fn put_base_snapshot(&self, anchor: &str, text: &str) -> Result<(), StoreError>;

    /// Load the base snapshot recorded by the last `gen` run, if any.
    /// `None` for stores written before snapshots existed (callers fall back
    /// to reconstructing the base from the stored Document).
    fn get_base_snapshot(&self, anchor: &str) -> Result<Option<String>, StoreError>;

    /// Remove the base snapshot for `anchor`. `delete_document` and
    /// `delete_node` cascade this automatically.
    fn delete_base_snapshot(&self, anchor: &str) -> Result<(), StoreError>;

    /// Persist a batch of documents together with their base snapshots.
    ///
    /// Each entry is a `(document, base_snapshot)` pair, where `base_snapshot`
    /// is the `emit_contract_document` text for that exact document (see
    /// [`put_base_snapshot`](Self::put_base_snapshot)). `gen` writes a contract
    /// and its merge base together. The SQLite override uses one atomic transaction
    /// across documents, bases and their derived indexes. Durability still
    /// requires a successful `flush` after committing.
    ///
    /// Callers MUST keep all anchors within a single call distinct: an atomic
    /// batch assigns one sequence number to every item, so two entries sharing
    /// a key have an undefined winner. `gen` satisfies this by batching one
    /// source file at a time (anchors are unique within a file) and committing
    /// files in sorted order, so cross-file basename collisions still resolve
    /// last-sorted-source-wins.
    ///
    /// The default falls back to per-item `put_document` + `put_base_snapshot`
    /// and is NOT atomic. Callers requiring atomicity must use a backend whose
    /// override provides it, rather than relying on this trait's default.
    fn put_documents_bulk(&self, docs: &[(Document, String)]) -> Result<(), StoreError> {
        for (doc, snapshot) in docs {
            self.put_document(doc)?;
            self.put_base_snapshot(&doc.anchor, snapshot)?;
        }
        Ok(())
    }

    /// Persist a batch of documents whose merge bases match their canonical
    /// `emit_contract_document` representation.
    ///
    /// Backends that support lazy canonical bases (such as `SqliteStorage`)
    /// record a compact marker instead of storing redundant uncompressed/compressed
    /// copies in `bases`, reconstructing the canonical text on demand from the
    /// stored document.
    fn put_documents_bulk_canonical(&self, docs: &[Document]) -> Result<(), StoreError> {
        let pairs: Vec<(Document, String)> = docs
            .iter()
            .map(|doc| {
                let text = aden_emit::emit_contract_document(
                    &aden_core::contract::ContractDocument::from_document(doc),
                );
                (doc.clone(), text)
            })
            .collect();
        self.put_documents_bulk(&pairs)
    }

    /// Return the normalized `source_file` path for `anchor` without decoding
    /// full document bodies when indexed metadata is present.
    fn get_source_file(&self, anchor: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .get_document(anchor)?
            .and_then(|d| d.attributes.get("source_file").cloned()))
    }

    /// Synchronize project-wide file discovery metadata (`files` table).
    fn sync_file_records(&self, _records: &[FileRecord]) -> Result<(), StoreError> {
        Ok(())
    }

    /// Return all document anchors belonging to `rel_path`, ordered by line.
    fn get_nodes_in_file(&self, rel_path: &str) -> Result<Vec<String>, StoreError> {
        Ok(self
            .get_source_spans()?
            .into_iter()
            .filter_map(|(anchor, span)| (span.file == rel_path).then_some(anchor))
            .collect())
    }

    /// Get outgoing edges for an anchor.
    fn get_outgoing_edges(&self, anchor: &str) -> Result<Vec<(String, EdgeType)>, StoreError>;

    /// Get incoming edges for an anchor.
    fn get_incoming_edges(&self, anchor: &str) -> Result<Vec<(String, EdgeType)>, StoreError>;

    /// Put an edge.
    fn put_edge(&self, src: &str, dst: &str, edge_type: EdgeType) -> Result<(), StoreError>;

    /// Insert many edges in one pass, writing each node's adjacency list once.
    ///
    /// `put_edge` is read-modify-write per edge, so building N edges out of a
    /// single high-degree node (e.g. a module that contains thousands of
    /// symbols) is O(N^2). This groups by endpoint and rewrites each adjacency
    /// list a single time — O(E) — which is what makes linking a large repo
    /// (kernel-scale) feasible. Default impl falls back to repeated `put_edge`.
    fn put_edges_bulk(&self, edges: &[(String, String, EdgeType)]) -> Result<(), StoreError> {
        for (src, dst, et) in edges {
            self.put_edge(src, dst, *et)?;
        }
        Ok(())
    }

    /// Insert a batch whose endpoints are borrowed from existing symbol records.
    /// Backends can resolve IDs in one transaction without copying each endpoint.
    fn put_edges_bulk_iter<'a>(
        &self,
        edges: &mut dyn ExactSizeIterator<Item = (&'a str, &'a str, EdgeType)>,
    ) -> Result<(), StoreError> {
        for (src, dst, kind) in edges {
            self.put_edge(src, dst, kind)?;
        }
        Ok(())
    }

    /// Delete an edge.
    fn delete_edge(&self, src: &str, dst: &str, edge_type: &EdgeType) -> Result<(), StoreError>;

    /// Delete a node and ALL of its incident edges in one operation.
    ///
    /// This is the safe way to remove a symbol during incremental re-index:
    /// `delete_document` alone leaves dangling adjacency entries. `delete_node`
    /// removes the document, every edge incident to `anchor` (both directions),
    /// the back-references in each neighbour's mirror list, and the anchor's own
    /// outgoing/incoming adjacency lists — so no dangling reference survives.
    ///
    /// The default implementation composes the existing per-edge APIs; backends
    /// may override for efficiency.
    fn delete_node(&self, anchor: &str) -> Result<(), StoreError> {
        for (dst, et) in self.get_outgoing_edges(anchor)? {
            self.delete_edge(anchor, &dst, &et)?;
        }
        for (src, et) in self.get_incoming_edges(anchor)? {
            self.delete_edge(&src, anchor, &et)?;
        }
        self.delete_document(anchor)?;
        Ok(())
    }

    /// Delete multiple nodes and cascade their incident edges and index entries.
    /// Backends should override with batched atomic commits to avoid per-node WAL
    /// commit amplification during large incremental updates.
    fn delete_nodes_bulk(&self, anchors: &[&str]) -> Result<(), StoreError> {
        for anchor in anchors {
            self.delete_node(anchor)?;
        }
        Ok(())
    }

    /// Get all edges of a type.
    fn get_edges_by_type(&self, edge_type: &EdgeType) -> Result<Vec<(String, String)>, StoreError>;

    /// Get all edges in one pass, bucketed by type.
    ///
    /// Default implementation calls `get_edges_by_type` for every variant (one
    /// full scan per type). Backends should override with a single scan that
    /// reads the type from the key — reducing 32 scans to 1 for graph loads.
    fn get_all_edges(&self) -> Result<Vec<(String, String, EdgeType)>, StoreError> {
        let mut edges = Vec::new();
        for et in &EdgeType::ALL {
            for (src, dst) in self.get_edges_by_type(et)? {
                edges.push((src, dst, *et));
            }
        }
        Ok(edges)
    }

    /// Visit edges in the same order as get_all_edges, reporting the exact
    /// sequence length first. Streaming backends read both in one transaction.
    fn visit_edges_ordered(
        &self,
        on_count: &mut dyn FnMut(usize) -> Result<(), StoreError>,
        on_edge: &mut EdgeVisitor<'_>,
    ) -> Result<(), StoreError> {
        let edges = self.get_all_edges()?;
        on_count(edges.len())?;
        for (src, dst, kind) in edges {
            on_edge(&src, &dst, kind)?;
        }
        Ok(())
    }

    /// Count incoming edges by target for the requested types. This projection
    /// supports routing signals such as documentation reference importance
    /// without materializing a full graph.
    fn incoming_counts_by_target(
        &self,
        edge_types: &[EdgeType],
    ) -> Result<HashMap<String, usize>, StoreError> {
        let mut counts = HashMap::new();
        for (_, target, edge_type) in self.get_all_edges()? {
            if edge_types.is_empty() || edge_types.contains(&edge_type) {
                *counts.entry(target).or_insert(0) += 1;
            }
        }
        Ok(counts)
    }

    /// Check if an edge exists.
    fn edge_exists(&self, src: &str, dst: &str, edge_type: &EdgeType) -> Result<bool, StoreError>;

    /// Get all anchors in the graph.
    fn get_all_anchors(&self) -> Result<HashSet<String>, StoreError>;

    /// Resolve a natural spelling to a bounded candidate set using a persistent
    /// lexicon. `None` means this store predates the lexicon and callers must use
    /// the compatibility full-anchor scan.
    fn lookup_symbol_candidates(
        &self,
        _symbol: &str,
    ) -> Result<Option<SymbolCandidateLookup>, StoreError> {
        Ok(None)
    }

    /// Mark the lexicon unavailable before a multi-batch generation begins.
    fn invalidate_symbol_lexicon(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Publish lexicon completeness after every document/prune batch succeeds.
    fn finalize_symbol_lexicon(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Get a metadata value.
    fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError>;

    /// Set a metadata value.
    fn put_meta(&self, key: &str, value: &str) -> Result<(), StoreError>;

    /// Run a BFS traversal from an anchor.
    fn bfs(
        &self,
        start: &str,
        depth: usize,
        edge_type: Option<&EdgeType>,
    ) -> Result<Vec<(String, String)>, StoreError>;

    /// Get the neighborhood of an anchor at a given depth.
    fn neighborhood(
        &self,
        anchor: &str,
        depth: usize,
    ) -> Result<HashMap<String, Vec<(String, EdgeType)>>, StoreError>;

    /// Count all nodes.
    fn count_nodes(&self) -> Result<usize, StoreError>;

    /// Count all edges.
    fn count_edges(&self) -> Result<usize, StoreError>;

    /// Clear all data (for testing).
    fn clear(&self) -> Result<(), StoreError>;

    /// Flush changes to disk.
    fn flush(&self) -> Result<(), StoreError>;
}

// ─── Backend selection ───────────────────────────────────────────────────────

pub mod sqlite_store;
pub use sqlite_store::{SYMBOL_LEXICON_VERSION, SqliteStorage};

/// The active storage backend. Aden uses SQLite 3 in WAL mode for lock-free
/// multi-process reads, atomic bulk writes, and fast cold opens.
/// The `Storage` alias keeps call sites engine-agnostic, so the `GraphStorage`
/// trait remains the single seam if another backend is ever swapped in.
pub type Storage = SqliteStorage;

// ─── Error Types ─────────────────────────────────────────────────────────────

/// Errors that can occur during storage operations.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("IO error: {0}")]
    Io(String),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("duplicate: {0}")]
    Duplicate(String),

    /// The on-disk store was written in a storage-engine format this build
    /// cannot read (e.g. a legacy Fjall store or incompatible schema version). Distinct from
    /// [`Io`](Self::Io) because the store is a rebuildable cache (ADR-003): a
    /// creation path (`gen`) may safely wipe and rebuild from source on THIS
    /// signal, whereas a generic I/O error must not trigger deletion.
    #[error("incompatible store format: {0}")]
    IncompatibleVersion(String),
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_path() -> String {
        std::env::temp_dir()
            .join(format!("aden-store-test-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned()
    }

    fn note_doc(anchor: &str) -> Document {
        Document {
            anchor: anchor.to_string(),
            node_type: aden_core::NodeType::Note,
            attributes: HashMap::new(),
            blocks: vec![],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        }
    }

    #[test]
    fn current_format_marker_recognizes_live_engine_store_without_mutation() {
        // Engine-generated bytes guard the shortcut across storage engine upgrades.
        // Keep the database live: a marker check must not need its lock.
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        storage.put_meta("marker-test", "preserved").unwrap();
        storage.flush().unwrap();

        #[derive(Debug, PartialEq)]
        struct FileState {
            path: std::path::PathBuf,
            len: u64,
            modified: std::time::SystemTime,
            contents: Option<Vec<u8>>,
        }

        fn files(path: &std::path::Path) -> Vec<FileState> {
            let mut result = Vec::new();
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    result.extend(files(&entry.path()));
                } else {
                    let metadata = entry.metadata().unwrap();
                    // Skip live OS lock / WAL shared-memory coordination files whose
                    // contents mutate or carry Windows byte-range locks.
                    let name = entry.file_name();
                    let contents = if matches!(name.to_str(), Some("lock" | "graph.sqlite-shm")) {
                        None
                    } else {
                        Some(fs::read(entry.path()).unwrap())
                    };
                    result.push(FileState {
                        path: entry.path(),
                        len: metadata.len(),
                        modified: metadata.modified().unwrap(),
                        contents,
                    });
                }
            }
            result.sort_by(|a, b| a.path.cmp(&b.path));
            result
        }

        let before = files(std::path::Path::new(&path));
        assert!(Storage::has_current_format_marker(&path));
        assert_eq!(files(std::path::Path::new(&path)), before);
        assert_eq!(
            storage.get_meta("marker-test").unwrap().as_deref(),
            Some("preserved")
        );
        drop(storage);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn current_format_marker_unknown_headers_require_engine_fallback() {
        let path = temp_path();
        fs::create_dir(&path).unwrap();
        let marker = std::path::Path::new(&path).join("version");
        for bytes in [
            b"".as_slice(),
            b"A",
            b"AD",
            b"ADN",
            b"ADNS",
            b"ADNX\x01",
            b"adns\x01",
            b"ADNS\x00",
            b"ADNS\x02",
            b"ADNS\xff",
            b"FJL\x02",
            b"FJL\x03",
            b"not-a-valid-store-version",
        ] {
            fs::write(&marker, bytes).unwrap();
            assert!(
                !Storage::has_current_format_marker(&path),
                "header {bytes:?}"
            );
            assert_eq!(fs::read(&marker).unwrap(), bytes);
            assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        }
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn current_format_marker_missing_or_unreadable_never_materializes_store() {
        let path = temp_path();
        let root = std::path::Path::new(&path);
        assert!(!Storage::has_current_format_marker(
            root.join("nested/store")
        ));
        assert!(!root.exists());

        fs::create_dir(root).unwrap();
        assert!(!Storage::has_current_format_marker(root));
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);

        // A directory cannot be read as a version header on supported targets.
        fs::create_dir(root.join("version")).unwrap();
        assert!(!Storage::has_current_format_marker(root));
        assert!(root.join("version").is_dir());
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();

        fs::write(root, b"not a directory").unwrap();
        assert!(!Storage::has_current_format_marker(root));
        assert_eq!(fs::read(root).unwrap(), b"not a directory");
        fs::remove_file(root).unwrap();
    }

    #[test]
    fn current_format_marker_ignores_trailing_bytes_like_engine() {
        let path = temp_path();
        drop(Storage::new(&path).unwrap());
        let marker = std::path::Path::new(&path).join("version");
        let mut bytes = fs::read(&marker).unwrap();
        bytes.extend_from_slice(b"trailing bytes");
        fs::write(&marker, &bytes).unwrap();
        assert!(Storage::has_current_format_marker(&path));
        drop(Storage::open_existing(&path).unwrap());
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn non_directory_and_corrupt_db_map_to_io_not_incompatible() {
        // Real filesystem / database I/O errors must stay on `StoreError::Io` so
        // callers never auto-wipe a temporarily unreadable or non-directory path.
        let path = temp_path();
        fs::write(&path, b"regular-file").unwrap();
        let file_err = Storage::new(&path);
        fs::remove_file(&path).ok();
        assert!(
            matches!(file_err, Err(StoreError::Io(_))),
            "a regular file at store path must map to Io"
        );

        let dir = temp_path();
        {
            let _s = Storage::new(&dir).unwrap();
        }
        fs::write(format!("{dir}/graph.sqlite"), b"corrupt-sqlite-header").unwrap();
        let corrupt_err = Storage::new(&dir);
        fs::remove_dir_all(&dir).ok();
        assert!(
            matches!(corrupt_err, Err(StoreError::Io(_))),
            "corrupt sqlite bytes with valid version marker must map to Io"
        );
    }

    #[test]
    fn open_surfaces_incompatible_version_for_unreadable_format() {
        // End-to-end through the real engine: create a valid store, corrupt its
        // on-disk version marker (e.g. simulating an older Fjall store or a
        // future store format), and reopen cleanly as `IncompatibleVersion`.
        let path = temp_path();
        {
            let _s = Storage::new(&path).unwrap();
        }
        fs::write(format!("{path}/version"), b"FJL\x03").unwrap();
        let got_incompatible =
            matches!(Storage::new(&path), Err(StoreError::IncompatibleVersion(_)));
        fs::remove_dir_all(&path).ok();
        assert!(
            got_incompatible,
            "an old or invalid version marker must surface IncompatibleVersion"
        );
    }

    #[test]
    fn base_snapshot_round_trips() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        let text = ":anchor: foo\n\n[generated#foo]\n----\nfn foo() {}\n----\n";
        storage.put_base_snapshot("foo", text).unwrap();
        assert_eq!(
            storage.get_base_snapshot("foo").unwrap().as_deref(),
            Some(text)
        );
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn base_snapshot_missing_is_none() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        assert_eq!(storage.get_base_snapshot("nope").unwrap(), None);
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn base_snapshot_overwrites() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        storage.put_base_snapshot("foo", "v1").unwrap();
        storage.put_base_snapshot("foo", "v2").unwrap();
        assert_eq!(
            storage.get_base_snapshot("foo").unwrap().as_deref(),
            Some("v2")
        );
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn put_documents_bulk_writes_docs_and_snapshots() {
        // The batched ingest path must be observably equivalent to per-item
        // `put_document` + `put_base_snapshot`: every document AND its base
        // snapshot is retrievable after one atomic commit.
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        let batch = vec![
            (note_doc("a"), "snap-a".to_string()),
            (note_doc("b"), "snap-b".to_string()),
            (note_doc("c"), "snap-c".to_string()),
        ];
        storage.put_documents_bulk(&batch).unwrap();
        for (anchor, snap) in [("a", "snap-a"), ("b", "snap-b"), ("c", "snap-c")] {
            assert!(
                storage.get_document(anchor).unwrap().is_some(),
                "doc {anchor} missing after bulk write"
            );
            assert_eq!(
                storage.get_base_snapshot(anchor).unwrap().as_deref(),
                Some(snap),
                "snapshot for {anchor} missing/wrong after bulk write"
            );
        }
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn put_documents_bulk_empty_is_noop() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        storage.put_documents_bulk(&[]).unwrap();
        assert_eq!(storage.count_nodes().unwrap(), 0);
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn delete_node_cascades_base_snapshot() {
        // A pruned symbol must not leave a stale merge base behind — a later
        // re-gen of the same anchor would three-way merge against a ghost.
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        storage.put_document(&note_doc("foo")).unwrap();
        storage.put_base_snapshot("foo", "snapshot text").unwrap();
        storage.delete_node("foo").unwrap();
        assert!(storage.get_document("foo").unwrap().is_none());
        assert_eq!(storage.get_base_snapshot("foo").unwrap(), None);
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn delete_document_cascades_base_snapshot() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        storage.put_document(&note_doc("foo")).unwrap();
        storage.put_base_snapshot("foo", "snapshot text").unwrap();
        storage.delete_document("foo").unwrap();
        assert_eq!(storage.get_base_snapshot("foo").unwrap(), None);
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn test_put_and_get_document() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();

        let doc = Document {
            anchor: "test-anchor".to_string(),
            node_type: aden_core::NodeType::Note,
            attributes: HashMap::new(),
            blocks: vec![],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };

        storage.put_document(&doc).unwrap();
        let retrieved = storage.get_document("test-anchor").unwrap().unwrap();

        assert_eq!(retrieved.anchor, "test-anchor");
        assert_eq!(retrieved.node_type, aden_core::NodeType::Note);

        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn test_put_and_get_edge() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();

        storage
            .put_document(&Document {
                anchor: "src".to_string(),
                node_type: aden_core::NodeType::Note,
                attributes: HashMap::new(),
                blocks: vec![],
                source_span: None,
                metadata: None,
                confidence: 1.0,
            })
            .unwrap();

        storage
            .put_document(&Document {
                anchor: "dst".to_string(),
                node_type: aden_core::NodeType::Note,
                attributes: HashMap::new(),
                blocks: vec![],
                source_span: None,
                metadata: None,
                confidence: 1.0,
            })
            .unwrap();

        storage.put_edge("src", "dst", EdgeType::Uses).unwrap();

        let outgoing = storage.get_outgoing_edges("src").unwrap();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].0, "dst");
        assert_eq!(outgoing[0].1, EdgeType::Uses);

        let incoming = storage.get_incoming_edges("dst").unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].0, "src");
        assert_eq!(incoming[0].1, EdgeType::Uses);

        assert!(storage.edge_exists("src", "dst", &EdgeType::Uses).unwrap());

        storage.delete_edge("src", "dst", &EdgeType::Uses).unwrap();
        assert!(!storage.edge_exists("src", "dst", &EdgeType::Uses).unwrap());

        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn borrowed_edge_batch_preserves_direction_kind_and_duplicate_handling() {
        let path = temp_path();
        let storage =
            Storage::new_bulk_with_retry(&path, std::time::Duration::from_secs(2)).unwrap();
        storage.put_document(&note_doc("src")).unwrap();
        // Exercise the cold ID preload and a destination absent from that cache.
        let target = String::from("dst");
        let mut batch = (0..1025).map(|i| {
            let kind = if i == 1024 {
                EdgeType::Uses
            } else {
                EdgeType::Calls
            };
            ("src", target.as_str(), kind)
        });
        storage.put_edges_bulk_iter(&mut batch).unwrap();
        assert_eq!(batch.len(), 0);
        storage.finish_bulk_load().unwrap();
        storage
            .put_edges_bulk_iter(&mut [("src", target.as_str(), EdgeType::Calls)].into_iter())
            .unwrap();
        assert_eq!(storage.count_edges().unwrap(), 2);
        assert!(storage.edge_exists("src", "dst", &EdgeType::Calls).unwrap());
        assert!(storage.edge_exists("src", "dst", &EdgeType::Uses).unwrap());
        assert!(!storage.edge_exists("dst", "src", &EdgeType::Calls).unwrap());
        drop(storage);
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn put_edges_bulk_updates_canonical_and_mirrored_indexes() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        for anchor in ["src", "left", "right"] {
            storage.put_document(&note_doc(anchor)).unwrap();
        }
        let edges = vec![
            ("src".to_string(), "left".to_string(), EdgeType::Calls),
            ("src".to_string(), "right".to_string(), EdgeType::Uses),
            // Replaying an edge must not grow either adjacency list.
            ("src".to_string(), "left".to_string(), EdgeType::Calls),
        ];
        storage.put_edges_bulk(&edges).unwrap();

        assert_eq!(storage.count_edges().unwrap(), 2);
        assert_eq!(storage.get_outgoing_edges("src").unwrap().len(), 2);
        assert_eq!(storage.get_incoming_edges("left").unwrap().len(), 1);
        assert_eq!(storage.get_incoming_edges("right").unwrap().len(), 1);
        assert_eq!(
            storage
                .incoming_counts_by_target(&[EdgeType::Uses])
                .unwrap(),
            HashMap::from([("right".to_string(), 1)])
        );
        assert_eq!(
            storage.incoming_counts_by_target(&[]).unwrap(),
            HashMap::from([("left".to_string(), 1), ("right".to_string(), 1)])
        );
        assert!(
            storage
                .edge_exists("src", "left", &EdgeType::Calls)
                .unwrap()
        );
        assert!(
            storage
                .edge_exists("src", "right", &EdgeType::Uses)
                .unwrap()
        );
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn test_bfs_traversal() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();

        // Create a chain: A → B → C
        for anchor in &["A", "B", "C"] {
            storage
                .put_document(&Document {
                    anchor: anchor.to_string(),
                    node_type: aden_core::NodeType::Note,
                    attributes: HashMap::new(),
                    blocks: vec![],
                    source_span: None,
                    metadata: None,
                    confidence: 1.0,
                })
                .unwrap();
        }

        storage.put_edge("A", "B", EdgeType::Uses).unwrap();
        storage.put_edge("B", "C", EdgeType::Uses).unwrap();

        let results = storage.bfs("A", 2, None).unwrap();
        assert_eq!(results.len(), 2);

        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn test_neighborhood() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();

        // Create a star: center → A, center → B, center → C
        for anchor in &["center", "A", "B", "C"] {
            storage
                .put_document(&Document {
                    anchor: anchor.to_string(),
                    node_type: aden_core::NodeType::Note,
                    attributes: HashMap::new(),
                    blocks: vec![],
                    source_span: None,
                    metadata: None,
                    confidence: 1.0,
                })
                .unwrap();
        }

        for target in &["A", "B", "C"] {
            storage.put_edge("center", target, EdgeType::Uses).unwrap();
        }

        let neighborhood = storage.neighborhood("center", 1).unwrap();
        assert_eq!(neighborhood.len(), 1); // only "center" at depth 1
        assert_eq!(neighborhood["center"].len(), 3);

        fs::remove_dir_all(&path).ok();
    }

    fn note(anchor: &str) -> Document {
        Document {
            anchor: anchor.to_string(),
            node_type: aden_core::NodeType::Note,
            attributes: HashMap::new(),
            blocks: vec![],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        }
    }

    #[test]
    fn delete_edge_removes_only_the_named_endpoint() {
        // Regression: delete_edge used to match on edge_type only, so removing
        // one (src,A,Uses) edge wiped (src,B,Uses) too. It must remove exactly
        // the named (src,dst,type) edge and leave the sibling intact.
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        for a in &["src", "A", "B"] {
            storage.put_document(&note(a)).unwrap();
        }
        storage.put_edge("src", "A", EdgeType::Uses).unwrap();
        storage.put_edge("src", "B", EdgeType::Uses).unwrap();

        storage.delete_edge("src", "A", &EdgeType::Uses).unwrap();

        let out = storage.get_outgoing_edges("src").unwrap();
        assert_eq!(
            out.len(),
            1,
            "only the (src,A) edge should be gone: {out:?}"
        );
        assert_eq!(out[0].0, "B");
        assert!(!storage.edge_exists("src", "A", &EdgeType::Uses).unwrap());
        assert!(storage.edge_exists("src", "B", &EdgeType::Uses).unwrap());
        // B's incoming mirror must still reference src.
        assert_eq!(storage.get_incoming_edges("B").unwrap().len(), 1);

        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn delete_node_cascades_and_leaves_no_dangling_edges() {
        // center is referenced by `up` and references `down`. Deleting center
        // must remove its doc, its edges in both directions, and the mirror
        // back-references in up.outgoing and down.incoming.
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        for a in &["center", "up", "down"] {
            storage.put_document(&note(a)).unwrap();
        }
        storage
            .put_edges_bulk(&[
                ("up".to_string(), "center".to_string(), EdgeType::Calls),
                ("up".to_string(), "center".to_string(), EdgeType::Uses),
                ("center".to_string(), "down".to_string(), EdgeType::Calls),
                ("center".to_string(), "down".to_string(), EdgeType::Uses),
            ])
            .unwrap();

        storage.delete_node("center").unwrap();

        // Doc gone.
        assert!(storage.get_document("center").unwrap().is_none());
        assert!(!storage.get_all_anchors().unwrap().contains("center"));
        // No dangling edges referencing center in either neighbour's mirror.
        assert!(
            storage.get_outgoing_edges("up").unwrap().is_empty(),
            "up should no longer list center as a callee"
        );
        assert!(
            storage.get_incoming_edges("down").unwrap().is_empty(),
            "down should no longer list center as a caller"
        );
        assert!(
            !storage
                .edge_exists("up", "center", &EdgeType::Calls)
                .unwrap()
        );
        assert!(
            !storage
                .edge_exists("up", "center", &EdgeType::Uses)
                .unwrap()
        );
        assert!(
            !storage
                .edge_exists("center", "down", &EdgeType::Calls)
                .unwrap()
        );
        assert!(
            !storage
                .edge_exists("center", "down", &EdgeType::Uses)
                .unwrap()
        );
        // Neighbours themselves survive.
        assert!(storage.get_document("up").unwrap().is_some());
        assert!(storage.get_document("down").unwrap().is_some());

        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn delete_nodes_bulk_cascades_mutually_connected_and_surviving_neighbors() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        for a in ["A", "B", "C", "D"] {
            storage
                .put_documents_bulk(&[(note(a), "base".into())])
                .unwrap();
        }
        for (src, dst) in [
            ("A", "B"),
            ("B", "A"),
            ("A", "A"),
            ("A", "C"),
            ("B", "C"),
            ("D", "A"),
            ("D", "B"),
            ("D", "C"),
        ] {
            storage.put_edge(src, dst, EdgeType::Calls).unwrap();
        }
        storage.delete_nodes_bulk(&["A", "B", "A"]).unwrap();
        for a in ["A", "B"] {
            assert!(storage.get_document(a).unwrap().is_none());
            assert!(storage.get_base_snapshot(a).unwrap().is_none());
            assert!(storage.get_outgoing_edges(a).unwrap().is_empty());
            assert!(storage.get_incoming_edges(a).unwrap().is_empty());
        }
        assert!(
            storage
                .get_source_spans()
                .unwrap()
                .iter()
                .all(|(a, _)| a != "A" && a != "B")
        );
        for a in ["C", "D"] {
            assert!(storage.get_document(a).unwrap().is_some());
        }
        assert_eq!(
            storage.get_incoming_edges("C").unwrap(),
            vec![("D".into(), EdgeType::Calls)]
        );
        assert_eq!(
            storage.get_outgoing_edges("D").unwrap(),
            vec![("C".into(), EdgeType::Calls)]
        );
        assert_eq!(
            storage.get_edges_by_type(&EdgeType::Calls).unwrap(),
            vec![("D".into(), "C".into())]
        );
        drop(storage);
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn test_meta() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();

        storage.put_meta("version", "1.0").unwrap();
        let version = storage.get_meta("version").unwrap().unwrap();
        assert_eq!(version, "1.0");

        let missing = storage.get_meta("nonexistent").unwrap();
        assert!(missing.is_none());

        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn test_serialization_roundtrip() {
        let doc = Document {
            anchor: "test".to_string(),
            node_type: aden_core::NodeType::Note,
            attributes: {
                let mut m = HashMap::new();
                m.insert("key".to_string(), "value".to_string());
                m
            },
            blocks: vec![],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };

        let bytes = serialize_document(&doc).unwrap();
        let retrieved = deserialize_document(&bytes).unwrap();

        assert_eq!(retrieved.anchor, doc.anchor);
        assert_eq!(retrieved.node_type, doc.node_type);
        assert_eq!(retrieved.attributes.get("key"), doc.attributes.get("key"));
    }

    #[test]
    fn deserialize_rehydrates_source_span_from_attributes() {
        // Symbols persist their span only in attributes — the extractor writes
        // source_file/start_line/end_line/start_byte/end_byte and leaves the
        // `source_span` struct field None on the wire. Deserialization must
        // rebuild the field (the read-side inverse of `Document::with_span`) so
        // consumers that read `.source_span` (e.g. the dead-code linter) get the
        // real file:line instead of degrading.
        let mut attrs = HashMap::new();
        attrs.insert("source_file".to_string(), "/repo/src/lib.rs".to_string());
        attrs.insert("start_line".to_string(), "42".to_string());
        attrs.insert("end_line".to_string(), "99".to_string());
        attrs.insert("start_byte".to_string(), "1000".to_string());
        attrs.insert("end_byte".to_string(), "2500".to_string());

        let doc = Document {
            anchor: "aden://module/src/lib.rs#foo".to_string(),
            node_type: aden_core::NodeType::Function,
            attributes: attrs,
            blocks: vec![],
            source_span: None,
            metadata: None,
            confidence: 1.0,
        };

        let bytes = serialize_document(&doc).unwrap();
        let retrieved = deserialize_document(&bytes).unwrap();

        let span = retrieved
            .source_span
            .expect("source_span must be rehydrated from attributes");
        assert_eq!(span.file, "/repo/src/lib.rs");
        assert_eq!(span.start_line, 42);
        assert_eq!(span.end_line, 99);
        assert_eq!(span.start_byte, 1000);
        assert_eq!(span.end_byte, 2500);
    }

    #[test]
    fn deserialize_leaves_spanless_documents_untouched() {
        // A node with no source attributes (prose/term/note) must stay None,
        // never synthesize a bogus span.
        let doc = note_doc("plain");
        let bytes = serialize_document(&doc).unwrap();
        let retrieved = deserialize_document(&bytes).unwrap();
        assert!(retrieved.source_span.is_none());
    }

    #[test]
    fn source_span_projection_omits_full_bodies_and_spanless_nodes() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();
        let mut attributes = HashMap::new();
        attributes.insert("source_file".to_string(), "/repo/src/lib.rs".to_string());
        attributes.insert("start_line".to_string(), "4".to_string());
        attributes.insert("end_line".to_string(), "9".to_string());
        storage
            .put_document(&Document {
                anchor: "aden://module/app/src/lib.rs#run".to_string(),
                node_type: aden_core::NodeType::Function,
                attributes,
                blocks: vec![],
                source_span: None,
                metadata: None,
                confidence: 1.0,
            })
            .unwrap();
        storage.put_document(&note_doc("spanless")).unwrap();

        let spans = storage.get_source_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].0, "aden://module/app/src/lib.rs#run");
        assert_eq!(spans[0].1.file, "/repo/src/lib.rs");
        assert_eq!(spans[0].1.start_line, 4);
        assert_eq!(spans[0].1.end_line, 9);

        // Replacing a symbol with a spanless node must not leave a stale
        // projection behind, and deleting it must cascade identically.
        let mut replacement = note_doc("replacement");
        replacement.anchor = "aden://module/app/src/lib.rs#run".to_string();
        storage.put_document(&replacement).unwrap();
        assert!(storage.get_source_spans().unwrap().is_empty());
        storage
            .delete_document("aden://module/app/src/lib.rs#run")
            .unwrap();
        assert!(storage.get_source_spans().unwrap().is_empty());
        fs::remove_dir_all(&path).ok();
    }

    #[test]
    fn test_count_nodes_edges() {
        let path = temp_path();
        let storage = Storage::new(&path).unwrap();

        assert_eq!(storage.count_nodes().unwrap(), 0);
        assert_eq!(storage.count_edges().unwrap(), 0);

        storage
            .put_document(&Document {
                anchor: "A".to_string(),
                node_type: aden_core::NodeType::Note,
                attributes: HashMap::new(),
                blocks: vec![],
                source_span: None,
                metadata: None,
                confidence: 1.0,
            })
            .unwrap();

        storage
            .put_document(&Document {
                anchor: "B".to_string(),
                node_type: aden_core::NodeType::Note,
                attributes: HashMap::new(),
                blocks: vec![],
                source_span: None,
                metadata: None,
                confidence: 1.0,
            })
            .unwrap();

        storage.put_edge("A", "B", EdgeType::Uses).unwrap();

        assert_eq!(storage.count_nodes().unwrap(), 2);
        assert_eq!(storage.count_edges().unwrap(), 1);

        fs::remove_dir_all(&path).ok();
    }
}
