// Copyright (c) 2026 RioPlay
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Optional file-keyed source-span trailer inside the atomically published snapshot.

use super::{HEADER_LEN, SnapshotError};
use aden_core::SourceSpan;
use aden_store::Storage;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: &[u8; 8] = b"ADNSPAN2";
const FOOTER_BYTES: usize = 32;
const MAX_INDEX_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIRECTORY_BYTES: usize = 8 * 1024 * 1024;

const MAX_BLOCK_BYTES: usize = 1024 * 1024;

fn checksum(bytes: &[u8]) -> u64 {
    super::fnv1a_update(super::FNV1A_OFFSET, bytes)
}

fn invalid() -> SnapshotError {
    SnapshotError::Decode("invalid source span index".into())
}

// The v1 payload remains unchanged. Each block contains consecutive postcard
// (anchor, coordinates) pairs. The directory stores (path, length, checksum)
// triples in block order. Neither stream needs a count or an offset table.
struct Builder<'a> {
    out: BufWriter<&'a File>,
    hash: u64,
    written: usize,
    directory: Vec<u8>,
    path: String,
    block: Vec<u8>,
}

impl Builder<'_> {
    fn flush_block(&mut self) -> Option<()> {
        if self.block.is_empty() {
            return Some(());
        }
        let entry = (&self.path, self.block.len() as u64, checksum(&self.block));
        postcard::to_io(&entry, &mut self.directory).ok()?;
        self.written += self.block.len();
        if self.directory.len() > MAX_DIRECTORY_BYTES
            || self.written + self.directory.len() + FOOTER_BYTES > MAX_INDEX_BYTES
        {
            return None;
        }
        self.out.write_all(&self.block).ok()?;
        self.hash = super::fnv1a_update(self.hash, &self.block);
        self.block.clear();
        Some(())
    }

    fn push(&mut self, file: &str, anchor: &str, coords: [usize; 4]) -> Option<()> {
        // A very large file can span several independently checked blocks.
        if file.len() > MAX_DIRECTORY_BYTES || anchor.len() > MAX_BLOCK_BYTES - 64 {
            return None;
        }
        if self.path != file || self.block.len() + anchor.len() + 64 > MAX_BLOCK_BYTES {
            self.flush_block()?;
            self.path.clear();
            self.path.push_str(file);
        }
        postcard::to_io(&(anchor, coords), &mut self.block).ok()?;
        Some(())
    }

    fn finish(mut self, start: u64) -> Option<String> {
        self.flush_block()?;
        if self.directory.is_empty() {
            return None;
        }
        let len = self.directory.len() as u64;
        let digest = checksum(&self.directory);
        self.directory.extend(MAGIC);
        self.directory.extend(start.to_le_bytes());
        self.directory.extend(len.to_le_bytes());
        self.directory.extend(digest.to_le_bytes());
        self.out.write_all(&self.directory).ok()?;
        self.out.flush().ok()?;
        Some(format!(
            "{:016x}",
            super::fnv1a_update(self.hash, &self.directory)
        ))
    }
}

pub(super) fn append(
    storage: &Storage,
    path: &Path,
    revision: String,
    minimum: u64,
) -> Result<String, SnapshotError> {
    let start = path.metadata()?.len();
    // Keep small graphs eligible for the verified session cache.
    if start <= minimum {
        return Ok(revision);
    }
    // Windows append handles cannot truncate a partially written trailer.
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut builder = Builder {
        out: BufWriter::with_capacity(64 * 1024, &file),
        hash: u64::from_str_radix(&revision, 16).map_err(|_| invalid())?,
        written: 0,
        directory: Vec::new(),
        path: String::new(),
        block: Vec::new(),
    };
    let mut complete = true;
    let scan = storage.visit_file_spans(|path, anchor, coords| {
        complete = builder.push(path, anchor, coords).is_some();
        complete
    });
    let result = if scan.is_ok() && complete {
        builder.finish(start)
    } else {
        drop(builder);
        None
    };
    // Never publish a partial index. A failed rollback invalidates preparation.
    if let Some(indexed) = result {
        return Ok(indexed);
    }
    file.set_len(start)?;
    Ok(revision)
}

pub(super) fn read(
    path: &Path,
    matches: impl Fn(&str) -> bool,
) -> Result<Option<Vec<(String, SourceSpan)>>, SnapshotError> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(invalid());
    }
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid());
    }
    let mut header = [0; HEADER_LEN];
    file.read_exact(&mut header)?;
    super::validate_header(&header)?;
    let Some(footer_start) = meta.len().checked_sub(FOOTER_BYTES as u64) else {
        return Ok(None);
    };
    file.seek(SeekFrom::Start(footer_start))?;
    let mut footer = [0; FOOTER_BYTES];
    file.read_exact(&mut footer)?;
    if &footer[..8] != MAGIC {
        return Ok(None);
    }
    let index_start = u64::from_le_bytes(footer[8..16].try_into().unwrap());
    let directory_len = u64::from_le_bytes(footer[16..24].try_into().unwrap());
    let directory_checksum = u64::from_le_bytes(footer[24..32].try_into().unwrap());
    let directory_start = footer_start
        .checked_sub(directory_len)
        .ok_or_else(invalid)?;
    let blocks_len = directory_start
        .checked_sub(index_start)
        .ok_or_else(invalid)?;
    if index_start < HEADER_LEN as u64
        || directory_len > MAX_DIRECTORY_BYTES as u64
        || meta.len() - index_start > MAX_INDEX_BYTES as u64
    {
        return Err(invalid());
    }
    file.seek(SeekFrom::Start(directory_start))?;
    let mut bytes = vec![0; directory_len as usize];
    file.read_exact(&mut bytes)?;
    if checksum(&bytes) != directory_checksum {
        return Err(invalid());
    }
    let mut directory = bytes.as_slice();
    let mut block = Vec::new();
    let mut records = Vec::new();
    let mut offset = 0u64;
    // Each original document contains its own file name and anchor. Bound
    // expansion of repeated paths in malformed blocks by the payload size.
    let mut string_budget = index_start;
    while !directory.is_empty() {
        let ((name, len, digest), rest) =
            postcard::take_from_bytes::<(&str, u64, u64)>(directory).map_err(|_| invalid())?;
        directory = rest;
        let start = offset;
        offset = offset.checked_add(len).ok_or_else(invalid)?;
        if len == 0 || len > MAX_BLOCK_BYTES as u64 || offset > blocks_len {
            return Err(invalid());
        }
        if !matches(name) {
            continue;
        }
        file.seek(SeekFrom::Start(index_start + start))?;
        block.resize(len as usize, 0);
        file.read_exact(&mut block)?;
        if checksum(&block) != digest {
            return Err(invalid());
        }
        let mut rows = block.as_slice();
        while !rows.is_empty() {
            let ((anchor, [start_line, end_line, start_byte, end_byte]), rest) =
                postcard::take_from_bytes::<(&str, [usize; 4])>(rows).map_err(|_| invalid())?;
            rows = rest;
            string_budget = string_budget
                .checked_sub((anchor.len() + name.len()) as u64)
                .ok_or_else(invalid)?;
            records.push((
                anchor.to_owned(),
                SourceSpan {
                    file: name.to_owned(),
                    start_line,
                    end_line,
                    start_byte,
                    end_byte,
                },
            ));
        }
    }
    if offset != blocks_len {
        return Err(invalid());
    }
    Ok(Some(records))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{
        decode_snapshot, encode_snapshot, read_snapshot_file, revision_for_bytes,
    };
    use aden_core::{Document, EdgeType};
    use std::collections::HashMap;

    #[test]
    fn empty_projection_leaves_the_original_snapshot_intact() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("graph.snapshot");
        let store = Storage::new(temp.path().join("store").to_str().unwrap()).unwrap();
        let v1 = encode_snapshot(&HashMap::new(), &[]).unwrap();
        std::fs::write(&path, &v1).unwrap();
        let original = revision_for_bytes(&v1);
        assert_eq!(
            append(&store, &path, original.clone(), 0).unwrap(),
            original
        );
        assert_eq!(std::fs::read(&path).unwrap(), v1);
    }

    #[test]
    fn large_file_splits_across_blocks_without_losing_spans() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("graph.snapshot");
        let mut v1 = encode_snapshot(&HashMap::new(), &[]).unwrap();
        v1.resize(MAX_BLOCK_BYTES + 128, 0);
        std::fs::write(&path, &v1).unwrap();
        let file = OpenOptions::new().append(true).open(&path).unwrap();
        let mut builder = Builder {
            out: BufWriter::new(&file),
            hash: checksum(&v1),
            written: 0,
            directory: Vec::new(),
            path: String::new(),
            block: Vec::new(),
        };
        let anchor = "a".repeat(MAX_BLOCK_BYTES / 2);
        builder.push("large.rs", &anchor, [1, 1, 0, 1]).unwrap();
        builder
            .push("large.rs", &format!("b{anchor}"), [2, 2, 2, 3])
            .unwrap();
        assert!(builder.written > 0);
        let revision = builder.finish(v1.len() as u64).unwrap();
        assert_eq!(revision, revision_for_bytes(&std::fs::read(&path).unwrap()));
        let spans = read(&path, |name| name == "large.rs").unwrap().unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].1.start_line, 1);
        assert_eq!(spans[1].1.start_line, 2);
    }

    #[test]
    fn trailer_is_selective_and_preserves_the_v1_payload() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("graph.snapshot");
        let first = SourceSpan {
            file: "a.rs".into(),
            start_line: 2,
            end_line: 3,
            start_byte: 27,
            end_byte: 44,
        };
        let second = SourceSpan {
            file: "b.rs".into(),
            ..first.clone()
        };
        let a = Document {
            anchor: "a".into(),
            source_span: Some(first.clone()),
            ..Document::default()
        };
        let b = Document {
            anchor: "b".into(),
            attributes: second.to_attributes(),
            ..Document::default()
        };
        let docs = HashMap::from([("a".into(), a), ("b".into(), b)]);
        let edges = vec![("a".into(), "b".into(), EdgeType::Calls)];
        let v1 = encode_snapshot(&docs, &edges).unwrap();
        std::fs::write(&path, &v1).unwrap();
        assert!(read(&path, |_| true).unwrap().is_none());

        use aden_store::GraphStorage;
        let store = Storage::new(temp.path().join("store").to_str().unwrap()).unwrap();
        for doc in [&docs["a"], &docs["b"]] {
            store.put_document(doc).unwrap();
        }
        let original = revision_for_bytes(&v1);
        assert_eq!(
            append(
                &store,
                &path,
                original.clone(),
                super::super::session::MAX_ENCODED_BYTES
            )
            .unwrap(),
            original
        );
        assert_eq!(std::fs::read(&path).unwrap(), v1);
        let revision = append(&store, &path, original, 0).unwrap();
        let indexed = std::fs::read(&path).unwrap();
        assert_eq!(revision, revision_for_bytes(&indexed));
        assert_eq!(
            decode_snapshot(&indexed).unwrap(),
            (docs.clone(), edges.clone())
        );
        assert_eq!(read_snapshot_file(&path).unwrap(), (docs, edges));
        assert_eq!(
            read(&path, |file| file == "a.rs").unwrap(),
            Some(vec![("a".into(), first)])
        );
        let legacy = SourceSpan {
            start_byte: 0,
            end_byte: 0,
            ..second
        };
        assert_eq!(
            read(&path, |file| file == "b.rs").unwrap(),
            Some(vec![("b".into(), legacy)])
        );
        assert_eq!(
            read(&path, |file| file == "missing").unwrap(),
            Some(Vec::new())
        );

        let mut corrupt = indexed.clone();
        corrupt[v1.len()] ^= 1;
        std::fs::write(&path, corrupt).unwrap();
        assert_eq!(
            read(&path, |file| file == "b.rs").unwrap().unwrap().len(),
            1
        );
        assert!(read(&path, |file| file == "a.rs").is_err());
        let mut corrupt_directory = indexed;
        let last_dir_byte = corrupt_directory.len() - FOOTER_BYTES - 1;
        corrupt_directory[last_dir_byte] ^= 1;
        std::fs::write(&path, corrupt_directory).unwrap();
        assert!(read(&path, |_| true).is_err());
    }
}
