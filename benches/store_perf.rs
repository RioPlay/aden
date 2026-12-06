// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Storage performance benchmarks.
//!
//! SQLite cold-open, filtered graph reads, symbol lookup, and incremental writes.

use aden_core::{Document, EdgeType, NodeType, SourceSpan};
use aden_store::{FileRecord, GraphStorage, Storage};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use std::collections::HashMap;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct ScratchStore(PathBuf);

impl ScratchStore {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(std::env::temp_dir().join(format!(
            "aden_bench_store_{label}_{}_{nonce}",
            std::process::id()
        )))
    }

    fn path(&self) -> &str {
        self.0.to_str().expect("Unicode temp path")
    }
}

impl Drop for ScratchStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn seed_store(path: &str, n_docs: usize, edges_per_type: usize) {
    let storage = Storage::new(path).expect("create store");
    populate_store(&storage, n_docs, edges_per_type);
}

fn populate_store(storage: &Storage, n_docs: usize, edges_per_type: usize) {
    let documents: Vec<_> = (0..n_docs)
        .map(|i| Document {
            anchor: format!("aden://module/src/file{}.rs#symbol_{i:05}", i / 100),
            node_type: NodeType::Function,
            attributes: HashMap::new(),
            blocks: vec![],
            source_span: Some(SourceSpan {
                file: format!("src/file{}.rs", i / 100),
                start_line: i % 100 + 1,
                end_line: i % 100 + 1,
                start_byte: i % 100 * 10,
                end_byte: i % 100 * 10 + 7,
            }),
            metadata: None,
            confidence: 1.0,
        })
        .collect();
    storage
        .put_documents_bulk_canonical(&documents)
        .expect("put docs");
    storage.finalize_symbol_lexicon().expect("finalize symbols");

    // Insert a handful of edges of every type so get_all_edges has real work.
    let mut bulk: Vec<(String, String, EdgeType)> = Vec::new();
    for et in &EdgeType::ALL {
        for j in 0..edges_per_type {
            let src = &documents[j % n_docs].anchor;
            let dst = &documents[(j + 1) % n_docs].anchor;
            bulk.push((src.clone(), dst.clone(), *et));
        }
    }
    storage.put_edges_bulk(&bulk).expect("put edges");
    storage.flush().expect("flush");
}

fn bench_store_open_drop(c: &mut Criterion) {
    let path = ScratchStore::new("open_drop");
    let path_str = path.path();
    seed_store(path_str, 50, 3);

    c.bench_function("store_open_drop", |b| {
        b.iter(|| {
            let s = Storage::open_existing(black_box(path_str)).expect("open");
            drop(black_box(s));
        })
    });
    c.bench_function("store_open_read_only", |b| {
        b.iter(|| {
            drop(black_box(
                Storage::open_read_only(black_box(path_str)).expect("open"),
            ))
        })
    });
}

fn bench_get_all_edges(c: &mut Criterion) {
    let path = ScratchStore::new("get_all_edges");
    seed_store(path.path(), 200, 5);
    let storage = Storage::open_existing(path.path()).expect("open");

    let mut g = c.benchmark_group("edge_load");

    // New: single scan bucketing by type embedded in the key.
    g.bench_function("single_scan", |b| {
        b.iter(|| {
            let edges = storage.get_all_edges().expect("get_all_edges");
            black_box(edges);
        })
    });

    // Compare all typed reads with the unfiltered bulk path.
    g.bench_with_input(
        BenchmarkId::new("per_type_loop", EdgeType::ALL.len()),
        &EdgeType::ALL.len(),
        |b, _| {
            b.iter(|| {
                let mut edges = Vec::new();
                for et in &EdgeType::ALL {
                    for (src, dst) in storage.get_edges_by_type(et).expect("get_edges_by_type") {
                        edges.push((src, dst, *et));
                    }
                }
                black_box(edges);
            })
        },
    );

    g.finish();
}

fn bench_selective_and_incremental(c: &mut Criterion) {
    let path = ScratchStore::new("selective");
    seed_store(path.path(), 15_000, 100);
    let storage = Storage::open_existing(path.path()).expect("open");
    let mut reads = c.benchmark_group("selective_read_15k_nodes");
    reads.bench_function("typed_edges", |b| {
        b.iter(|| {
            black_box(
                storage
                    .get_edges_by_type(&EdgeType::Calls)
                    .expect("typed edges"),
            )
        })
    });
    reads.bench_function("incoming_counts", |b| {
        b.iter(|| {
            black_box(
                storage
                    .incoming_counts_by_target(&[EdgeType::Calls])
                    .expect("incoming counts"),
            )
        })
    });
    reads.bench_function("bfs_5", |b| {
        b.iter(|| {
            black_box(
                storage
                    .bfs(
                        "aden://module/src/file0.rs#symbol_00000",
                        5,
                        Some(&EdgeType::Calls),
                    )
                    .expect("bfs"),
            )
        })
    });
    reads.bench_function("file_nodes", |b| {
        b.iter(|| {
            black_box(
                storage
                    .get_nodes_in_file("src/file0.rs")
                    .expect("file nodes"),
            )
        })
    });
    reads.bench_function("symbol_substring", |b| {
        b.iter(|| {
            black_box(
                storage
                    .lookup_symbol_candidates("bol_00987")
                    .expect("symbol candidates"),
            )
        })
    });
    reads.finish();

    let mut records: Vec<_> = (0..150)
        .map(|i| FileRecord {
            rel_path: format!("src/file{i}.rs"),
            mtime: Some(0),
            digest: None,
            disposition: None,
        })
        .collect();
    storage.sync_file_records(&records).expect("seed records");
    let mut version = 0;
    c.bench_function("incremental_sync_five_of_150_files", |b| {
        b.iter(|| {
            version += 1;
            for record in &mut records[..5] {
                record.mtime = Some(version);
            }
            storage
                .sync_file_records(black_box(&records))
                .expect("sync records");
            storage.flush().expect("flush");
        })
    });
}

fn bench_cold_bulk(c: &mut Criterion) {
    c.bench_function("cold_bulk_15k_nodes", |b| {
        b.iter_batched_ref(
            || ScratchStore::new("cold_bulk"),
            |path| {
                let storage = Storage::new_bulk_with_retry(path.path(), Duration::ZERO)
                    .expect("create bulk store");
                populate_store(&storage, 15_000, 100);
            },
            BatchSize::PerIteration,
        )
    });
}

criterion_group!(
    benches,
    bench_store_open_drop,
    bench_get_all_edges,
    bench_selective_and_incremental,
    bench_cold_bulk
);
criterion_main!(benches);
