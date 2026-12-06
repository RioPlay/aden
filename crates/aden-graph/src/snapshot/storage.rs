// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later
//! Stored-document serialization using the unchanged snapshot v1 map layout.

use super::*;
use serde::ser::{Error, SerializeMap};
use std::cell::{Cell, RefCell};

struct StoredDocuments<'a, S> {
    storage: &'a S,
    error: RefCell<Option<StoreError>>,
    collect_anchors: bool,
    // Graph nodes use the embedded document anchor. Normally it equals the
    // store key in ascending order, so only out-of-order mismatches require a resort.
    anchors: RefCell<Vec<String>>,
    needs_resort: Cell<bool>,
}

impl<S: GraphStorage> serde::Serialize for StoredDocuments<'_, S> {
    fn serialize<T: serde::Serializer>(&self, serializer: T) -> Result<T::Ok, T::Error> {
        struct StreamState<Ser, Map, Err> {
            serializer: Option<Ser>,
            map: Option<Map>,
            err: Option<Err>,
        }

        let state = RefCell::new(StreamState {
            serializer: Some(serializer),
            map: None,
            err: None,
        });

        let res = self.storage.visit_documents_ordered(
            &mut |count| {
                let mut st = state.borrow_mut();
                let Some(s) = st.serializer.take() else {
                    return Err(StoreError::Serialization(
                        "visit_documents_ordered invoked on_count more than once".into(),
                    ));
                };
                match s.serialize_map(Some(count)) {
                    Ok(map) => {
                        st.map = Some(map);
                        if self.collect_anchors {
                            self.anchors.borrow_mut().reserve(count);
                        }
                        Ok(())
                    }
                    Err(e) => {
                        st.err = Some(e);
                        Err(StoreError::Serialization(
                            "snapshot map header serialization aborted".into(),
                        ))
                    }
                }
            },
            &mut |anchor, document| {
                let mut st = state.borrow_mut();
                let Some(map) = st.map.as_mut() else {
                    return Err(StoreError::Serialization(
                        "visit_documents_ordered invoked on_doc before on_count".into(),
                    ));
                };
                if let Err(e) = map.serialize_entry(&anchor, &document) {
                    st.err = Some(e);
                    return Err(StoreError::Serialization(
                        "snapshot document serialization aborted".into(),
                    ));
                }
                if self.collect_anchors {
                    if document.anchor != anchor {
                        self.needs_resort.set(true);
                    }
                    self.anchors.borrow_mut().push(document.anchor);
                }
                Ok(())
            },
        );

        let st = state.into_inner();
        if let Some(e) = st.err {
            return Err(e);
        }
        if let Err(error) = res {
            let message = error.to_string();
            *self.error.borrow_mut() = Some(error);
            return Err(T::Error::custom(message));
        }
        match st.map {
            Some(map) => map.end(),
            None => Err(T::Error::custom(
                "snapshot document stream did not initialize",
            )),
        }
    }
}

#[derive(serde::Serialize)]
#[serde(bound(serialize = ""))]
struct StoredPayload<'a, S: GraphStorage> {
    docs: StoredDocuments<'a, S>,
    edges: &'a [(String, String, EdgeType)],
}

struct Fnv1aWriter<W> {
    inner: W,
    hash: u64,
}

impl<W> Fnv1aWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hash: super::FNV1A_OFFSET,
        }
    }

    fn fold_bytes(&mut self, mut buf: &[u8]) {
        while buf.len() >= 8 {
            let (chunk, rest) = buf.split_at(8);
            self.hash = super::fnv1a_update(self.hash, chunk);
            buf = rest;
        }
        self.hash = super::fnv1a_update(self.hash, buf);
    }

    fn finish_hex(self) -> String {
        format!("{:016x}", self.hash)
    }
}

impl<W: Write> Write for Fnv1aWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.fold_bytes(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn write_varint_usize(mut n: usize, out: &mut impl Write) -> io::Result<()> {
    let mut buf = [0_u8; 10];
    let mut i = 0usize;
    while n >= 0x80 {
        buf[i] = (n as u8) | 0x80;
        n >>= 7;
        i += 1;
    }
    buf[i] = n as u8;
    out.write_all(&buf[..=i])
}

fn try_prepare_raw<S: GraphStorage>(
    dest: &Path,
    storage: &S,
    edges: &[(String, String, EdgeType)],
    report_orphans: bool,
) -> Result<Option<(OrphanSummary, String)>, SnapshotError> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = temporary_path(dest);
    let file = std::fs::File::create(&tmp)?;
    let mut writer = Fnv1aWriter::new(BufWriter::with_capacity(64 * 1024, file));
    writer.write_all(MAGIC)?;
    writer.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;

    struct RawStreamState<'a> {
        writer: Fnv1aWriter<BufWriter<std::fs::File>>,
        io_err: Option<io::Error>,
        anchors: Vec<String>,
        _marker: std::marker::PhantomData<&'a ()>,
    }
    let state = RefCell::new(RawStreamState {
        writer,
        io_err: None,
        anchors: Vec::new(),
        _marker: std::marker::PhantomData,
    });
    let stream_res = storage.visit_raw_documents_ordered(
        &mut |count| {
            let mut st = state.borrow_mut();
            if let Err(e) = write_varint_usize(count, &mut st.writer) {
                st.io_err = Some(e);
                return Err(StoreError::Io(
                    "raw snapshot map header write failed".into(),
                ));
            }
            if report_orphans {
                st.anchors.reserve(count);
            }
            Ok(())
        },
        &mut |anchor, raw_doc| {
            let mut st = state.borrow_mut();
            if let Err(e) = write_varint_usize(anchor.len(), &mut st.writer)
                .and_then(|()| st.writer.write_all(anchor.as_bytes()))
                .and_then(|()| st.writer.write_all(raw_doc))
            {
                st.io_err = Some(e);
                return Err(StoreError::Io("raw snapshot entry write failed".into()));
            }
            if report_orphans {
                st.anchors.push(anchor.to_owned());
            }
            Ok(())
        },
    );

    let RawStreamState {
        writer,
        io_err,
        anchors,
        ..
    } = state.into_inner();

    if let Some(e) = io_err {
        drop(writer);
        let _ = std::fs::remove_file(&tmp);
        return Err(SnapshotError::Io(e));
    }
    match stream_res {
        Ok(false) => {
            drop(writer);
            let _ = std::fs::remove_file(&tmp);
            return Ok(None);
        }
        Ok(true) => {}
        Err(e) => {
            drop(writer);
            let _ = std::fs::remove_file(&tmp);
            return Err(SnapshotError::Store(e));
        }
    }

    let finish_res = (|| -> Result<String, SnapshotError> {
        let mut writer =
            postcard::to_io(&edges, writer).map_err(|e| SnapshotError::Encode(e.to_string()))?;
        writer.flush()?;
        Ok(writer.finish_hex())
    })();
    match finish_res {
        Ok(revision) => {
            let orphans = if report_orphans {
                summarize_orphans(anchors, edges)
            } else {
                OrphanSummary::default()
            };
            Ok(Some((orphans, revision)))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

pub(super) fn prepare<S: GraphStorage>(
    dest: &Path,
    storage: &S,
    report_orphans: bool,
) -> Result<(OrphanSummary, String), SnapshotError> {
    let edges = storage.get_all_edges()?;
    if let Some(done) = try_prepare_raw(dest, storage, &edges, report_orphans)? {
        return Ok(done);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = temporary_path(dest);
    let file = std::fs::File::create(&tmp)?;
    let writer = Fnv1aWriter::new(BufWriter::with_capacity(64 * 1024, file));
    let payload = StoredPayload {
        docs: StoredDocuments {
            storage,
            error: RefCell::new(None),
            collect_anchors: report_orphans,
            anchors: RefCell::new(Vec::new()),
            needs_resort: Cell::new(false),
        },
        edges: &edges,
    };
    let result = (|| -> Result<String, SnapshotError> {
        let mut writer = writer;
        writer.write_all(MAGIC)?;
        writer.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
        let mut writer =
            postcard::to_io(&payload, writer).map_err(|e| SnapshotError::Encode(e.to_string()))?;
        writer.flush()?;
        Ok(writer.finish_hex())
    })();
    // Serde's error type cannot carry a StoreError; restore the original error
    // instead of reporting a missing document or failed store read as encoding.
    if let Some(error) = payload.docs.error.into_inner() {
        let _ = std::fs::remove_file(&tmp);
        return Err(SnapshotError::Store(error));
    }
    let revision = match result {
        Ok(revision) => revision,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if !report_orphans {
        return Ok((OrphanSummary::default(), revision));
    }
    let mut anchors = payload.docs.anchors.into_inner();
    if payload.docs.needs_resort.get() {
        anchors.sort_unstable();
        anchors.dedup();
    }
    Ok((summarize_orphans(anchors, &edges), revision))
}

fn summarize_orphans(
    sorted_anchors: Vec<String>,
    edges: &[(String, String, EdgeType)],
) -> OrphanSummary {
    let mut connected = vec![false; sorted_anchors.len()];
    for (source, target, _) in edges {
        // A dangling edge is discarded by the graph builder. Its surviving
        // endpoint still needs another valid edge to count as connected.
        if let (Ok(src), Ok(dst)) = (
            sorted_anchors.binary_search(source),
            sorted_anchors.binary_search(target),
        ) {
            connected[src] = true;
            connected[dst] = true;
        }
    }
    let mut isolated = sorted_anchors
        .into_iter()
        .zip(connected)
        .filter_map(|(anchor, linked)| (!linked).then_some(anchor));
    let examples: Vec<_> = isolated.by_ref().take(5).collect();
    OrphanSummary {
        total: examples.len() + isolated.count(),
        examples,
    }
}

#[cfg(test)]
mod tests;
