// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::tests::test_store_path;
use super::*;
use std::sync::atomic::AtomicUsize;

fn has_index(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn cold_load_publishes_deferred_indexes_and_recovers_after_reopen() {
    for interrupted in [false, true] {
        let root = test_store_path("deferred-indexes");
        let path = root.to_str().unwrap();
        let store = SqliteStorage::new_bulk_with_retry(path, Duration::ZERO).unwrap();
        let deferred_indexes = [
            "idx_nodes_file_cover",
            "idx_edges_type",
            "idx_nodes_type",
            "idx_edges_dst",
            "idx_symbol_exact_node",
        ];
        for index in deferred_indexes {
            assert!(!has_index(&store.lock_conn(), index));
        }
        let doc = Document {
            anchor: "aden://module/src/example.rs#handle_request".to_string(),
            node_type: NodeType::Function,
            attributes: HashMap::new(),
            blocks: Vec::new(),
            source_span: Some(SourceSpan {
                file: "src/example.rs".to_string(),
                start_line: 1,
                end_line: 2,
                start_byte: 0,
                end_byte: 16,
            }),
            metadata: None,
            confidence: 1.0,
        };
        store
            .put_documents_bulk_canonical(&[doc.clone(), doc.clone()])
            .unwrap();
        if !interrupted {
            store.flush().unwrap();
            assert!(has_index(&store.lock_conn(), "idx_nodes_file_cover"));
        }
        drop(store);
        let store = SqliteStorage::new_bulk_with_retry(path, Duration::ZERO).unwrap();
        for index in deferred_indexes {
            assert!(has_index(&store.lock_conn(), index));
        }
        store.finalize_symbol_lexicon().unwrap();
        let exact = store
            .lookup_symbol_candidates("handle_request")
            .unwrap()
            .unwrap();
        assert!(exact.exact_index_hit);
        assert_eq!(exact.anchors, [doc.anchor.as_str()]);
        assert!(store.get_document(&doc.anchor).unwrap().is_some());

        let conn = store.lock_conn();
        let mut plan = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT n.anchor FROM nodes n \
             JOIN files f ON f.id = n.file_id \
             WHERE f.rel_path = ?1 AND n.file_id IS NOT NULL AND n.has_doc = 1 \
             ORDER BY COALESCE(n.start_line, 0), n.anchor",
            )
            .unwrap();
        let lines: Vec<String> = plan
            .query_map(["src/example.rs"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("COVERING INDEX idx_nodes_file_cover")),
            "{lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("TEMP B-TREE")),
            "{lines:?}"
        );
        drop(plan);
        drop(conn);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn file_sync_skips_identical_rows_and_handles_null_transitions() {
    let root = test_store_path("file-sync");
    let store = SqliteStorage::new(root.to_str().unwrap()).unwrap();
    let mut record = FileRecord {
        rel_path: "source.rs".to_string(),
        mtime: Some(1),
        digest: None,
        disposition: None,
    };
    store
        .sync_file_records(std::slice::from_ref(&record))
        .unwrap();
    let changes = store.lock_conn().total_changes();
    store
        .sync_file_records(std::slice::from_ref(&record))
        .unwrap();
    assert_eq!(store.lock_conn().total_changes(), changes);
    record.mtime = None;
    record.digest = Some("updated".to_string());
    store.sync_file_records(&[record]).unwrap();
    assert_eq!(store.lock_conn().total_changes(), changes + 1);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn pooled_wal_reads_progress_during_write_and_flush_does_not_wait_for_snapshot() {
    static BUSY_CALLS: AtomicUsize = AtomicUsize::new(0);
    let root = test_store_path("pooled-reads");
    let store = SqliteStorage::new(root.to_str().unwrap()).unwrap();
    store.put_edge("source", "first", EdgeType::Calls).unwrap();
    let mut writer = store.lock_conn();
    let tx = writer
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute("DELETE FROM edges", []).unwrap();
    let reader = store.lock_read_conn();
    let query_only: bool = reader
        .query_row("PRAGMA query_only", [], |row| row.get(0))
        .unwrap();
    assert!(query_only);
    let snapshot = reader.unchecked_transaction().unwrap();
    let count = || {
        snapshot
            .query_row("SELECT COUNT(*) FROM edges", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(count(), 1);
    tx.commit().unwrap();
    writer
        .busy_handler(Some(|_| {
            BUSY_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
            false
        }))
        .unwrap();
    drop(writer);
    assert_eq!(store.count_edges().unwrap(), 0);
    store.flush().unwrap();
    assert_eq!(BUSY_CALLS.load(AtomicOrdering::Relaxed), 0);
    assert_eq!(count(), 1);
    drop(snapshot);
    drop(reader);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn auxiliary_reader_rejects_a_replaced_database_path() {
    let root = test_store_path("replaced-store");
    let path = root.join("store");
    let backup = root.join("detached");
    let store = SqliteStorage::new(path.to_str().unwrap()).unwrap();
    std::fs::rename(&path, &backup).unwrap();
    let replacement = SqliteStorage::new(path.to_str().unwrap()).unwrap();
    assert!(store.open_auxiliary_reader().is_err());
    drop(store);
    drop(replacement);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn pinned_revision_reader_isolates_concurrent_writes_and_rejects_missing_or_mismatched() {
    let root = test_store_path("pinned-revision");
    let path = root.to_str().unwrap();
    let writer = SqliteStorage::new(path).unwrap();
    writer.put_edge("a", "b", EdgeType::Calls).unwrap();

    // Missing graph_revision must be rejected.
    assert!(SqliteStorage::open_read_only_pinned_revision(path, "rev-1").is_err());

    writer.put_meta("graph_revision", "rev-1").unwrap();
    // Mismatched graph_revision must be rejected.
    assert!(SqliteStorage::open_read_only_pinned_revision(path, "rev-2").is_err());

    // Matching graph_revision pins a WAL read snapshot across subsequent reads.
    let pinned = SqliteStorage::open_read_only_pinned_revision(path, "rev-1").unwrap();
    assert_eq!(pinned.count_edges().unwrap(), 1);

    // A concurrent rebuild modifying the store must not leak into the pinned reader.
    writer.put_edge("a", "c", EdgeType::Calls).unwrap();
    writer.put_meta("graph_revision", "rev-2").unwrap();
    assert_eq!(pinned.count_edges().unwrap(), 1);
    assert_eq!(
        pinned.get_meta("graph_revision").unwrap().as_deref(),
        Some("rev-1")
    );
    // Multi-statement read helpers (which call with_read_tx) also work inside the pinned tx.
    assert_eq!(pinned.get_source_spans().unwrap().len(), 0);

    drop(pinned);
    // A fresh reader sees the new revision.
    let fresh = SqliteStorage::open_read_only_pinned_revision(path, "rev-2").unwrap();
    assert_eq!(fresh.count_edges().unwrap(), 2);
    drop(fresh);
    drop(writer);
    std::fs::remove_dir_all(root).unwrap();
}
