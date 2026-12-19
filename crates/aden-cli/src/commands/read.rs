// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Direct source evidence. This path deliberately does not open or refresh a graph.

use super::AgentCliError;
use aden_core::source::{SourceError, StoredSourceReader, read_direct_source};
use memchr::memchr_iter;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// Even JSON's worst-case escaping fits comfortably inside MCP's 64 KiB ceiling.
const MAX_TEXT_BYTES: usize = 8192;
const MAX_BATCH_RANGES: usize = 16;
const MAX_BATCH_TEXT_BYTES: usize = 16384;

fn read_error(code: &'static str, message: &str) -> AgentCliError {
    let recovery = match code {
        "invalid_read_root" => "Choose an existing project directory.",
        "invalid_read_range" => "Check the 1-based line range and the byte limit for this read.",
        "invalid_source_cursor" => {
            "Use the byte offset, hash, and end line from the previous continuation, or start a new line-based read."
        }
        "source_boundary" => "Use a relative path to a file inside the selected project directory.",
        "source_changed" => "Start a fresh read without a saved hash or byte offset.",
        "source_encoding" => "Choose a UTF-8 text file.",
        "source_excluded" => "Choose a file allowed by the project's read policy.",
        "source_range_unavailable" => "Choose a start line within the file.",
        "source_size_limit" => "Choose a regular file of at most 16 MiB.",
        "source_unavailable" => {
            "Check the file path relative to the selected project directory and verify that the file is accessible."
        }
        _ => "Check the project directory, file path, and requested source range.",
    };
    AgentCliError::new(code, message, recovery)
}

pub struct ReadOptions {
    pub start_line: usize,
    pub end_line: Option<usize>,
    pub all_lines: bool,
    pub max_bytes: usize,
    pub expected_hash: Option<String>,
    pub start_byte: Option<usize>,
}

pub fn cmd_read(
    file: &Path,
    path: &Path,
    options: ReadOptions,
    json_output: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let ReadOptions {
        mut start_line,
        end_line,
        all_lines,
        max_bytes,
        expected_hash,
        start_byte: cursor,
    } = options;
    if start_line == 0
        || end_line.is_some_and(|end| end < start_line)
        || !(1..=MAX_TEXT_BYTES).contains(&max_bytes)
    {
        return Err(read_error("invalid_read_range", "Invalid source range or byte limit").into());
    }
    let (root, real_path, content) = read_direct_source(path, file).map_err(source_error)?;
    // Change detection, not an authenticity or cryptographic security assertion.
    // Hash literal bytes so CRLF/LF differences remain observable.
    let bytes = content.as_bytes();
    let compute_source_hash = || aden_core::stable_hash(bytes);
    let checked_hash = expected_hash.as_ref().map(|_| compute_source_hash());
    if expected_hash != checked_hash {
        return Err(read_error("source_changed", "Source does not match expected_hash").into());
    }
    let line_breaks = if let Some(offset) = cursor {
        if expected_hash.is_none() || offset > content.len() || !content.is_char_boundary(offset) {
            return Err(read_error(
                "invalid_source_cursor",
                "Byte continuation requires expected_hash and a valid UTF-8 boundary",
            )
            .into());
        }
        let (prefix, suffix) = bytes.split_at(offset);
        let preceding_breaks = memchr_iter(b'\n', prefix).count();
        start_line = preceding_breaks + 1;
        preceding_breaks + memchr_iter(b'\n', suffix).count()
    } else {
        memchr_iter(b'\n', bytes).count()
    };
    if end_line.is_some_and(|end| end < start_line) {
        return Err(read_error(
            "invalid_read_range",
            "End line precedes the byte continuation",
        )
        .into());
    }
    let total_lines = line_breaks + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"));
    if start_line > total_lines
        && !(total_lines == 0 && start_line == 1)
        && cursor != Some(content.len())
    {
        return Err(read_error(
            "source_range_unavailable",
            "Start line is beyond the end of the file",
        )
        .into());
    }
    let end_line = end_line.unwrap_or_else(|| {
        if all_lines {
            total_lines.max(start_line)
        } else {
            start_line.saturating_add(199)
        }
    });
    let selected_end = end_line.min(total_lines);
    let start_byte = cursor.unwrap_or_else(|| line_start(bytes, start_line));
    let mut end_byte = start_byte;
    let mut actual_end =
        (cursor == Some(content.len()) && start_line <= selected_end).then_some(start_line);
    let mut truncated = false;
    let mut last_line_complete = true;
    for (index, line) in content[start_byte..].split_inclusive('\n').enumerate() {
        let number = start_line + index;
        if number > selected_end {
            break;
        }
        let available = max_bytes - (end_byte - start_byte);
        if line.len() > available {
            let mut cut = available;
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            if cut == 0 && end_byte == start_byte {
                return Err(read_error(
                    "invalid_read_range",
                    "max_bytes cannot fit the next UTF-8 character; increase max_bytes to at least 4",
                )
                .into());
            }
            if cut > 0 {
                end_byte += cut;
                actual_end = Some(number);
                last_line_complete = false;
            }
            truncated = true;
            break;
        }
        end_byte += line.len();
        actual_end = Some(number);
    }
    let text = &content[start_byte..end_byte];
    if !json_output {
        print!("{text}");
        if truncated {
            let source_hash = checked_hash.unwrap_or_else(compute_source_hash);
            eprintln!(
                "Source excerpt clipped; use --json for hash-pinned continuation details (next byte {end_byte}, end line {end_line}, expected hash {source_hash}).",
            );
        }
        return Ok(());
    }

    let source_hash = checked_hash.unwrap_or_else(compute_source_hash);
    let file_key = crate::util::project_relative_key(&root, &real_path);
    let root = aden_paths::strip_verbatim(&root);
    let root = root.to_string_lossy();
    let report = json!({
        "schema_version": 1,
        "result_state": if truncated { "truncated" } else { "complete" },
        "root": root,
        "observation": "file_bytes_read",
        "truncated": truncated,
        "next_byte": truncated.then_some(end_byte),
        "continuation": truncated.then(|| json!({
            "file": file.to_string_lossy(),
            "path": root,
            "start_byte": end_byte,
            "end_line": end_line,
            "expected_hash": source_hash,
            "max_bytes": max_bytes,
        })),
        "source": {
            "state": if truncated { "clipped" } else { "complete" },
            "file": file_key,
            "source_hash": source_hash,
            "hash_algorithm": "aden-core-stable-v1",
            "expected_hash_matched": expected_hash.as_ref().map(|_| true),
            "file_bytes": content.len(),
            "total_lines": total_lines,
            "requested_start_line": start_line,
            "requested_end_line": end_line,
            "start_line": actual_end.map(|_| start_line),
            "end_line": actual_end,
            "start_byte": start_byte,
            "end_byte": end_byte,
            "returned_bytes": text.len(),
            "last_line_complete": last_line_complete,
            "text": text,
        },
    });
    crate::read_worker::emit_machine_body(serde_json::to_string(&report)?);
    Ok(())
}

/// Parse a batch range spec `file[:start[-end]]`.
///
/// Splits from the right on `:` only when the trailing segment looks like a
/// line or line-range (`N` or `N-M`, ASCII digits and `-`). That keeps files
/// without a range working (`src/lib.rs`) while surfacing malformed ranges
/// (`src/lib.rs:0-5` or `src/lib.rs:20-10`) as `invalid_read_range`.
fn parse_range_spec(spec: &str) -> Result<(&str, usize, Option<usize>), AgentCliError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(read_error(
            "invalid_read_range",
            "Empty range specification",
        ));
    }
    if let Some((file_part, range_part)) = trimmed.rsplit_once(':')
        && !file_part.is_empty()
        && !range_part.is_empty()
        && range_part.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        if let Some((start_s, end_s)) = range_part.split_once('-') {
            let start = start_s.parse::<usize>().map_err(|_| {
                read_error("invalid_read_range", &format!("Invalid range in '{spec}'"))
            })?;
            let end = end_s.parse::<usize>().map_err(|_| {
                read_error("invalid_read_range", &format!("Invalid range in '{spec}'"))
            })?;
            if start == 0 || end < start {
                return Err(read_error(
                    "invalid_read_range",
                    &format!("Invalid 1-based line range in '{spec}'"),
                ));
            }
            return Ok((file_part, start, Some(end)));
        }
        let start = range_part.parse::<usize>().map_err(|_| {
            read_error(
                "invalid_read_range",
                &format!("Invalid start line in '{spec}'"),
            )
        })?;
        if start == 0 {
            return Err(read_error(
                "invalid_read_range",
                &format!("Start line must be >= 1 in '{spec}'"),
            ));
        }
        return Ok((file_part, start, None));
    }
    Ok((trimmed, 1, None))
}

/// Read up to 16 `file[:start[-end]]` ranges in a single call, deduplicating
/// file reads and enforcing a shared byte budget across the batch.
pub fn cmd_read_batch(
    ranges: &[String],
    path: &Path,
    max_bytes: usize,
    json_output: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if ranges.is_empty() || ranges.len() > MAX_BATCH_RANGES {
        return Err(read_error(
            "invalid_read_range",
            "Batch read requires between 1 and 16 ranges",
        )
        .into());
    }
    if !(1..=MAX_BATCH_TEXT_BYTES).contains(&max_bytes) {
        return Err(read_error(
            "invalid_read_range",
            "Batch max_bytes must be between 1 and 16384",
        )
        .into());
    }

    // Deduplicate file I/O and hashing when multiple ranges reference the same file.
    let mut file_cache: HashMap<String, (PathBuf, PathBuf, String, String, usize)> = HashMap::new();
    let mut root_display: Option<String> = None;
    let mut remaining_bytes = max_bytes;
    let mut batch_truncated = false;
    let mut items: Vec<serde_json::Value> = Vec::with_capacity(ranges.len());

    for spec in ranges {
        if remaining_bytes == 0 {
            batch_truncated = true;
            break;
        }
        let (file_str, start_line, end_line_opt) = parse_range_spec(spec)?;
        if !file_cache.contains_key(file_str) {
            let (root, real_path, content) =
                read_direct_source(path, Path::new(file_str)).map_err(source_error)?;
            let bytes = content.as_bytes();
            let source_hash = aden_core::stable_hash(bytes);
            let line_breaks = memchr_iter(b'\n', bytes).count();
            let total_lines =
                line_breaks + usize::from(!bytes.is_empty() && !bytes.ends_with(b"\n"));
            if root_display.is_none() {
                root_display = Some(
                    aden_paths::strip_verbatim(&root)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            file_cache.insert(
                file_str.to_string(),
                (root, real_path, content, source_hash, total_lines),
            );
        }
        let (root, real_path, content, source_hash, total_lines) = &file_cache[file_str];
        let bytes = content.as_bytes();
        let total_lines = *total_lines;
        if start_line > total_lines && !(total_lines == 0 && start_line == 1) {
            return Err(read_error(
                "source_range_unavailable",
                &format!("Start line is beyond the end of '{file_str}'"),
            )
            .into());
        }
        let end_line = end_line_opt.unwrap_or_else(|| start_line.saturating_add(199));
        let selected_end = end_line.min(total_lines);
        let start_byte = if total_lines == 0 {
            0
        } else {
            line_start(bytes, start_line)
        };
        let mut end_byte = start_byte;
        let mut actual_end: Option<usize> = None;
        let mut truncated = false;
        let mut last_line_complete = true;
        for (index, line) in content[start_byte..].split_inclusive('\n').enumerate() {
            let number = start_line + index;
            if number > selected_end {
                break;
            }
            let available = remaining_bytes - (end_byte - start_byte);
            if line.len() > available {
                let mut cut = available;
                while !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                if cut > 0 {
                    end_byte += cut;
                    actual_end = Some(number);
                    last_line_complete = false;
                }
                truncated = true;
                break;
            }
            end_byte += line.len();
            actual_end = Some(number);
        }
        let text = &content[start_byte..end_byte];
        remaining_bytes = remaining_bytes.saturating_sub(text.len());
        if truncated {
            batch_truncated = true;
        }
        let file_key = crate::util::project_relative_key(root, real_path);
        if !json_output {
            let range_label = match actual_end {
                Some(end) => format!("{file_key}:{start_line}-{end}"),
                None => format!("{file_key}:{start_line}"),
            };
            println!("=== {range_label} ===");
            print!("{text}");
            if !text.ends_with('\n') && !text.is_empty() {
                println!();
            }
            continue;
        }
        let root_str = root_display.as_deref().unwrap_or(".");
        items.push(json!({
            "spec": spec,
            "truncated": truncated,
            "next_byte": truncated.then_some(end_byte),
            "continuation": truncated.then(|| json!({
                "file": file_str,
                "path": root_str,
                "start_byte": end_byte,
                "end_line": end_line,
                "expected_hash": source_hash,
                "max_bytes": MAX_TEXT_BYTES,
            })),
            "source": {
                "state": if truncated { "clipped" } else { "complete" },
                "file": file_key,
                "source_hash": source_hash,
                "hash_algorithm": "aden-core-stable-v1",
                "file_bytes": content.len(),
                "total_lines": total_lines,
                "requested_start_line": start_line,
                "requested_end_line": end_line,
                "start_line": actual_end.map(|_| start_line),
                "end_line": actual_end,
                "start_byte": start_byte,
                "end_byte": end_byte,
                "returned_bytes": text.len(),
                "last_line_complete": last_line_complete,
                "text": text,
            },
        }));
    }

    if !json_output {
        if batch_truncated {
            eprintln!(
                "Batch source excerpt clipped by max_bytes ({max_bytes}); use --json for continuation details."
            );
        }
        return Ok(());
    }

    let report = json!({
        "schema_version": 1,
        "result_state": if batch_truncated { "truncated" } else { "complete" },
        "root": root_display.unwrap_or_else(|| path.to_string_lossy().into_owned()),
        "observation": "file_bytes_read",
        "truncated": batch_truncated,
        "returned": items.len(),
        "total": ranges.len(),
        "items": items,
    });
    crate::read_worker::emit_machine_body(serde_json::to_string(&report)?);
    Ok(())
}

fn line_start(bytes: &[u8], line: usize) -> usize {
    let mut remaining = line - 1;
    if remaining == 0 {
        return 0;
    }

    // Skip blocks using bulk newline counts and locate a single break in the target block.
    const BLOCK_BYTES: usize = 4096;
    for (index, block) in bytes.chunks(BLOCK_BYTES).enumerate() {
        let breaks = memchr_iter(b'\n', block).count();
        if remaining <= breaks {
            let newline = memchr_iter(b'\n', block)
                .nth(remaining - 1)
                .expect("counted newline");
            return index * BLOCK_BYTES + newline + 1;
        }
        remaining -= breaks;
    }
    unreachable!("requested line must be within the source")
}

fn source_error(error: SourceError) -> Box<dyn std::error::Error> {
    match error {
        SourceError::Io(error) => error.into(),
        SourceError::Rejected { code, message } => read_error(code, message).into(),
    }
}

pub(super) fn read_stored_source(
    path: &Path,
    file: &Path,
) -> Result<String, Box<dyn std::error::Error>> {
    StoredSourceReader::new(path)?
        .read(file)
        .map_err(source_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_passage_sources_obey_project_scope_and_read_policy() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let doc = root.join("guide.adoc");
        std::fs::write(&doc, "Crème\r\n").unwrap();
        for path in [Path::new("guide.adoc"), doc.as_path()] {
            assert_eq!(read_stored_source(&root, path).unwrap(), "Crème\r\n");
        }
        #[cfg(windows)]
        {
            let alternate = fixture.path().join("PROJECT").join("guide.adoc");
            if alternate.is_file() {
                assert_eq!(read_stored_source(&root, &alternate).unwrap(), "Crème\r\n");
            }
        }
        let outside = fixture.path().join("other.adoc");
        std::fs::write(&outside, "synthetic-private-marker").unwrap();
        std::fs::write(root.join(".env"), "synthetic-private-marker").unwrap();
        std::fs::write(
            root.join("changed.adoc"),
            concat!(
                "-----BEGIN ",
                "PRIVATE ",
                "KEY-----\nsynthetic-private-marker"
            ),
        )
        .unwrap();
        std::fs::write(root.join("binary.adoc"), [0xff]).unwrap();
        for path in [
            Path::new("../other.adoc"),
            outside.as_path(),
            Path::new(".env"),
            Path::new("changed.adoc"),
            Path::new("binary.adoc"),
            Path::new("missing.adoc"),
        ] {
            let err = read_stored_source(&root, path).unwrap_err();
            assert!(!err.to_string().contains("synthetic-private-marker"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alias = fixture.path().join("root-alias");
            symlink(&root, &alias).unwrap();
            assert_eq!(
                read_stored_source(&alias, &alias.join("guide.adoc")).unwrap(),
                "Crème\r\n"
            );
            symlink(&doc, root.join("allowed.adoc")).unwrap();
            symlink(&outside, root.join("outside.adoc")).unwrap();
            assert_eq!(
                read_stored_source(&root, Path::new("allowed.adoc")).unwrap(),
                "Crème\r\n"
            );
            assert!(read_stored_source(&root, Path::new("outside.adoc")).is_err());
        }
    }

    #[test]
    fn parse_range_spec_handles_valid_and_invalid_specs() {
        assert_eq!(
            parse_range_spec("src/lib.rs").unwrap(),
            ("src/lib.rs", 1, None)
        );
        assert_eq!(
            parse_range_spec("src/lib.rs:15").unwrap(),
            ("src/lib.rs", 15, None)
        );
        assert_eq!(
            parse_range_spec("src/lib.rs:10-25").unwrap(),
            ("src/lib.rs", 10, Some(25))
        );
        assert!(parse_range_spec("").is_err());
        assert!(parse_range_spec("src/lib.rs:0").is_err());
        assert!(parse_range_spec("src/lib.rs:0-5").is_err());
        assert!(parse_range_spec("src/lib.rs:20-10").is_err());
    }

    #[test]
    fn batch_read_handles_multi_file_budget_and_rejects_secrets() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.rs"), "line1\nline2\nline3\nline4\n").unwrap();
        std::fs::write(root.join("b.rs"), "beta1\nbeta2\n").unwrap();
        std::fs::write(fixture.path().join("outside.rs"), "SECRET=1\n").unwrap();

        let ranges = vec![
            "a.rs:1-2".to_string(),
            "a.rs:4-4".to_string(),
            "b.rs:1-2".to_string(),
        ];
        // Normal batch succeeds.
        cmd_read_batch(&ranges, &root, 4096, true).unwrap();
        // Tight byte budget clips cleanly without error.
        cmd_read_batch(&ranges, &root, 10, true).unwrap();
        // Project boundary still enforced in batch mode.
        assert!(cmd_read_batch(&["../outside.rs:1-1".to_string()], &root, 4096, true).is_err());
        assert!(cmd_read_batch(&[], &root, 4096, true).is_err());
    }
}
