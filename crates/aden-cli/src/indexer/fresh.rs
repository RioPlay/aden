// Copyright (c) 2026 RioPlay <rioplay@rioplay.dev>
// SPDX-License-Identifier: AGPL-3.0-or-later

use aden_core::receipt::{ContextReceipt, ReceiptFreshness};
use aden_store::Storage;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::indexer::generation_job;
use crate::util::{discover_source_files_with_relative, find_project_root};
use rayon::prelude::*;

/// How aggressively a read path waits for an in-flight refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FreshPolicy {
    /// Use the last published snapshot when a refresh is already running.
    /// Explore tools (`grep`, `ask`, `asm`, …).
    #[default]
    Explore,
    /// If the index is stale and a writer is busy, wait briefly for the refresh
    /// to finish (blast-radius / decision tools). Never waits longer than
    /// [`DECISION_WAIT`].
    Decision,
}

/// Cap for [`FreshPolicy::Decision`] short-wait (seconds).
pub const DECISION_WAIT: Duration = Duration::from_secs(5);

static REQUIRE_FRESH: AtomicBool = AtomicBool::new(false);
static REFRESH_CAUSE: AtomicU8 = AtomicU8::new(0);
static HUMAN_OUTPUT: AtomicBool = AtomicBool::new(false);

pub fn set_require_fresh(value: bool, human: bool) {
    REQUIRE_FRESH.store(value, Ordering::Relaxed);
    HUMAN_OUTPUT.store(human, Ordering::Relaxed);
}

fn require_fresh() -> bool {
    REQUIRE_FRESH.load(Ordering::Relaxed)
}

struct AuthoritativeDeadline {
    started: Instant,
    human: bool,
    frozen: bool,
    progress: Mutex<Option<String>>,
}

impl AuthoritativeDeadline {
    fn observe(&self, status: &generation_job::JobStatus) {
        if !self.human {
            return;
        }
        // The job ID is validated on load. Never print arbitrary sidecar text
        // (including worker errors or terminal control sequences) here.
        let mut detail = format!("Generation job {}", status.job_id);
        if status.active() {
            detail.push_str(" is still in progress");
        }
        if !status.phase.is_empty()
            && status.phase.len() <= 48
            && status
                .phase
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_')
        {
            detail.push_str(&format!(" (phase {})", status.phase));
        }
        if status.total_files > 0 {
            detail.push_str(&format!(
                ", {}/{} files",
                status.completed_files, status.total_files
            ));
        }
        if let Ok(mut progress) = self.progress.lock() {
            *progress = Some(detail);
        }
    }

    fn reject(&self) -> ! {
        // The polling loop can expire just before the watchdog is scheduled.
        // Report the same elapsed budget once, whichever thread gets here first.
        let _stderr = std::io::stderr().lock();
        if !self.human {
            eprintln!(
                "aden: authoritative freshness required, but refresh did not complete within {}s; retry after the active writer finishes or unset ADEN_SKIP_AUTO_GEN",
                DECISION_WAIT.as_secs()
            );
        } else if self.frozen {
            eprintln!(
                "aden: authoritative freshness required. Unset ADEN_SKIP_AUTO_GEN and retry this command."
            );
        } else {
            // The watchdog must never wait for a metadata read or writer lock.
            let progress = self.progress.try_lock().ok().and_then(|p| p.clone());
            let reason = if self.started.elapsed() >= DECISION_WAIT {
                format!(
                    "refresh did not complete within {}s",
                    DECISION_WAIT.as_secs()
                )
            } else {
                "could not verify a current index".to_owned()
            };
            eprintln!("aden: authoritative freshness required, but {reason}.");
            if let Some(progress) = progress {
                eprintln!("{progress}.");
            }
            eprintln!(
                "Run `aden jobs status` in the project and retry this command after generation completes."
            );
        }
        std::process::exit(2);
    }
}

/// Start the one wall-clock budget for an authoritative read.  It deliberately
/// spans source fingerprinting, silent generation, writer waits, and retries:
/// checking a deadline only between those operations would still let a blocked
/// generation exceed the contract. The generation worker has an independent
/// lifetime and continues when this read process reaches its deadline.
fn begin_authoritative_deadline() -> Option<Arc<AuthoritativeDeadline>> {
    if !require_fresh() {
        return None;
    }
    let started = Instant::now();
    let deadline = Arc::new(AuthoritativeDeadline {
        started,
        human: HUMAN_OUTPUT.load(Ordering::Relaxed),
        frozen: skip_auto_gen_on_read(),
        progress: Mutex::new(None),
    });
    // Returning from the read drops its sole strong reference, disarming
    // this watchdog without affecting subsequent reads in the same process.
    let watch = Arc::downgrade(&deadline);
    std::thread::spawn(move || {
        std::thread::sleep(DECISION_WAIT.saturating_sub(started.elapsed()));
        if let Some(deadline) = watch.upgrade() {
            deadline.reject();
        }
    });
    Some(deadline)
}

fn set_refresh_cause(cause: u8) {
    REFRESH_CAUSE.store(cause, Ordering::Relaxed);
}

fn refresh_cause() -> &'static str {
    match REFRESH_CAUSE.load(Ordering::Relaxed) {
        1 => "source_changed",
        2 => "store_missing",
        3 => "store_incompatible",
        4 => "refresh_in_flight",
        5 => "frozen",
        6 => "refresh_failed",
        _ => "none",
    }
}

/// Increment when a generated store gains a required derived projection.
/// A mismatch makes the next ordinary read run one silent rebuild, so users do
/// not keep an old-but-source-current layout indefinitely after upgrading.
pub const INDEX_LAYOUT_VERSION: u16 = 3;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct FreshnessManifest {
    #[serde(default)]
    pub index_layout_version: u16,
    /// Parser/linker semantics can change without either sources or layout
    /// changing. Upgrades must refresh those otherwise apparently current stores.
    #[serde(default)]
    pub gen_logic_version: u32,
    /// Stable identity of the built-in path exclusion policy used to discover
    /// the sources bound by this manifest.
    #[serde(default)]
    pub filter_fingerprint: u64,
    pub graph_revision: String,
    pub source_fingerprint: String,
}

fn manifest_path(root: &Path) -> PathBuf {
    aden_paths::project_dir(root).join("freshness.json")
}

/// Remove the source-to-graph binding when generation cannot authoritatively
/// fingerprint every candidate source.  Keeping an older manifest would let a
/// later permission recovery compare equal to stale graph content and claim
/// `current` without having indexed the recovered file.
pub(crate) fn clear_freshness_manifest(root: &Path) {
    match std::fs::remove_file(manifest_path(root)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("WARN: Failed to invalidate freshness manifest: {e}"),
    }
}

struct StableFnv(u64);

impl StableFnv {
    fn new() -> Self {
        Self(0xcbf29ce484222325)
    }

    fn write(&mut self, mut bytes: &[u8]) {
        const FNV_PRIME: u64 = 0x100000001b3;
        while bytes.len() >= 8 {
            let chunk = &bytes[..8];
            self.0 ^= u64::from(chunk[0]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            self.0 ^= u64::from(chunk[1]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            self.0 ^= u64::from(chunk[2]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            self.0 ^= u64::from(chunk[3]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            self.0 ^= u64::from(chunk[4]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            self.0 ^= u64::from(chunk[5]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            self.0 ^= u64::from(chunk[6]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            self.0 ^= u64::from(chunk[7]);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
            bytes = &bytes[8..];
        }
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    fn write_len(&mut self, len: u64) {
        self.write(&len.to_le_bytes());
    }

    fn finish_hex(self) -> String {
        format!("{:016x}", self.0)
    }
}

#[cfg(test)]
fn stable_hex(parts: impl IntoIterator<Item = (String, Vec<u8>)>) -> String {
    let mut hash = StableFnv::new();
    for (path, bytes) in parts {
        hash.write_len(path.len() as u64);
        hash.write(path.as_bytes());
        hash.write_len(bytes.len() as u64);
        hash.write(&bytes);
    }
    hash.finish_hex()
}

/// Maximum single-file size read into memory on a worker thread during
/// fingerprinting; larger files stream on the main thread to bound peak RAM.
const FINGERPRINT_INLINE_MAX_BYTES: u64 = 1024 * 1024;
/// Number of files dispatched per parallel batch.
const FINGERPRINT_BATCH_SIZE: usize = 128;

enum FingerprintedBody {
    Loaded { meta_len: u64 },
    Stream { meta_len: u64, file: std::fs::File },
}

struct FingerprintedEntry<'a> {
    c_config: Option<&'a str>,
    python_config: Option<&'a str>,
    ts_config: Option<&'a str>,
    source: &'a Path,
    relative: &'a str,
    body: FingerprintedBody,
}

/// Content-addressed tree fingerprint. Paths and bytes are both included, so
/// same-second edits, rename/delete, and equal-sized rewrites cannot look fresh.
/// Files are read in bounded parallel batches using recycled per-slot buffers,
/// and files larger than 1 MiB stream on the main thread so peak RAM stays bounded.
pub(crate) fn source_fingerprint(root: &Path) -> std::io::Result<String> {
    source_fingerprint_with_python(
        root,
        &mut super::python_imports::PythonImportConfigs::default(),
    )
}

struct HashingReader<'a, R> {
    inner: R,
    hash: &'a mut StableFnv,
    bytes_read: usize,
    eof: bool,
}

impl<R: Read> Read for HashingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        if read == 0 {
            self.eof = true;
        } else {
            self.hash.write(&buf[..read]);
            self.bytes_read = self.bytes_read.saturating_add(read);
        }
        Ok(read)
    }
}

impl<R: Read> HashingReader<'_, R> {
    fn finish_hashing(&mut self, scratch: &mut [u8]) -> std::io::Result<()> {
        while !self.eof {
            match self.read(scratch) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

pub(super) fn source_fingerprint_with_python(
    root: &Path,
    python_imports: &mut super::python_imports::PythonImportConfigs,
) -> std::io::Result<String> {
    let mut trace = crate::read_trace::span(crate::read_trace::Stage::Fingerprint);
    let sources = {
        let _discovery = crate::read_trace::span(crate::read_trace::Stage::FingerprintDiscovery);
        discover_source_files_with_relative(root)
            .map_err(|e| std::io::Error::other(format!("source discovery failed: {e}")))?
    };
    fingerprint_sources(
        root,
        sources,
        |_, _, _| {},
        |_, _, _| {},
        &mut trace,
        python_imports,
    )
}

fn read_fingerprint_chunk<'a>(
    chunk: &'a [(PathBuf, String)],
    pool: &mut [Vec<u8>],
    c_configs: &'a std::collections::HashMap<&'a Path, String>,
    python_imports: &'a super::python_imports::PythonImportConfigs,
    ts_configs: &'a super::link::TsConfigFingerprints,
    visit_inline: &(impl Fn(&Path, &str, &[u8]) + Sync),
) -> std::io::Result<Vec<FingerprintedEntry<'a>>> {
    chunk
        .par_iter()
        .zip(pool[..chunk.len()].par_iter_mut())
        .map(
            |((source, relative), slot_buf)| -> std::io::Result<FingerprintedEntry<'a>> {
                slot_buf.clear();
                let c_config =
                    if matches!(source.extension().and_then(|e| e.to_str()), Some("c" | "h")) {
                        source
                            .parent()
                            .and_then(|parent| c_configs.get(parent))
                            .map(String::as_str)
                    } else {
                        None
                    };

                // A source we cannot read cannot authoritatively match an old manifest.
                // Propagate the error so every caller fails closed rather than hashing a
                // stable synthetic error marker as if it were indexed content.
                let mut reader = std::fs::File::open(source)?;
                let meta_len = reader.metadata()?.len();
                let body = if meta_len <= FINGERPRINT_INLINE_MAX_BYTES {
                    // Reserve meta_len + 1 so read_to_end's final EOF probe never
                    // triggers a 2 * meta_len geometric reallocation.
                    slot_buf.reserve((meta_len as usize).saturating_add(1));
                    reader.read_to_end(slot_buf)?;
                    visit_inline(source, relative, slot_buf);
                    FingerprintedBody::Loaded { meta_len }
                } else {
                    FingerprintedBody::Stream {
                        meta_len,
                        file: reader,
                    }
                };
                Ok(FingerprintedEntry {
                    c_config,
                    python_config: python_imports
                        .for_source(source)
                        .map(|(_, config)| config.fingerprint.as_str()),
                    ts_config: ts_configs.for_source(source),
                    source: source.as_path(),
                    relative: relative.as_str(),
                    body,
                })
            },
        )
        .collect()
}

fn fingerprint_sources(
    root: &Path,
    mut sources: Vec<(PathBuf, String)>,
    visit_inline: impl Fn(&Path, &str, &[u8]) + Sync,
    mut visit_stream: impl FnMut(&Path, &str, &mut dyn std::io::BufRead) + Send,
    trace: &mut crate::read_trace::Span,
    python_imports: &mut super::python_imports::PythonImportConfigs,
) -> std::io::Result<String> {
    {
        let _layout = crate::read_trace::span(crate::read_trace::Stage::FingerprintLayout);
        python_imports.prepare(sources.iter().map(|(path, _)| path.as_path()));
    }
    if let Some(error) = python_imports.unreadable_manifest() {
        return Err(std::io::Error::other(format!(
            "cannot read Python layout: {error}"
        )));
    }
    let ts_configs = super::link::TsConfigFingerprints::load(
        root,
        sources.iter().map(|(path, _)| path.as_path()),
    )?;
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    // C macro config fingerprints depend only on the source file's parent
    // directory; resolve once per unique parent in parallel instead of per file.
    let mut c_parents: Vec<(&Path, &Path)> = Vec::new();
    let mut seen_c_parents: std::collections::HashSet<&Path> = std::collections::HashSet::new();
    for (source, _) in &sources {
        if matches!(source.extension().and_then(|e| e.to_str()), Some("c" | "h"))
            && let Some(parent) = source.parent()
            && seen_c_parents.insert(parent)
        {
            c_parents.push((parent, source.as_path()));
        }
    }
    let c_configs: std::collections::HashMap<&Path, String> = c_parents
        .into_par_iter()
        .map(|(parent, source)| {
            let config = aden_parse::macro_declarations::config_fingerprint(source)
                .map_err(|_| std::io::Error::other("cannot fingerprint C macro configuration"))?;
            Ok((parent, config))
        })
        .collect::<std::io::Result<_>>()?;
    let mut hash = StableFnv::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut hash_batch =
        |batch: Vec<FingerprintedEntry<'_>>, pool: &mut [Vec<u8>]| -> std::io::Result<()> {
            let len = batch.len();
            for (entry, slot_buf) in batch.into_iter().zip(pool[..len].iter_mut()) {
                if let Some(config) = entry
                    .c_config
                    .or(entry.python_config)
                    .or(entry.ts_config)
                {
                    hash.write_len(config.len() as u64);
                    hash.write(config.as_bytes());
                }
                hash.write_len(entry.relative.len() as u64);
                hash.write(entry.relative.as_bytes());
                trace.scanned_file();
                match entry.body {
                    FingerprintedBody::Loaded { meta_len } => {
                        hash.write_len(meta_len);
                        hash.write(slot_buf);
                        trace.scanned_bytes(slot_buf.len());
                        if slot_buf.capacity() > 128 * 1024 {
                            slot_buf.clear();
                            slot_buf.shrink_to(64 * 1024);
                        }
                    }
                    FingerprintedBody::Stream { meta_len, file } => {
                        hash.write_len(meta_len);
                        let mut hashing = HashingReader {
                            inner: file,
                            hash: &mut hash,
                            bytes_read: 0,
                            eof: false,
                        };
                        {
                            let mut buffered =
                                std::io::BufReader::with_capacity(64 * 1024, &mut hashing);
                            visit_stream(entry.source, entry.relative, &mut buffered);
                        }
                        hashing.finish_hashing(&mut buffer)?;
                        trace.scanned_bytes(hashing.bytes_read);
                    }
                }
            }
            Ok(())
        };
    let mut chunks = sources.chunks(FINGERPRINT_BATCH_SIZE);
    if let Some(first) = chunks.next() {
        let mut pool_a: Vec<Vec<u8>> = (0..first.len()).map(|_| Vec::new()).collect();
        let mut pending = read_fingerprint_chunk(
            first,
            &mut pool_a,
            &c_configs,
            python_imports,
            &ts_configs,
            &visit_inline,
        )?;
        let mut pool_b: Vec<Vec<u8>> = Vec::new();
        for next_chunk in chunks {
            if pool_b.len() < next_chunk.len() {
                pool_b.resize_with(next_chunk.len(), Vec::new);
            }
            let (hash_res, next_res) = rayon::join(
                || hash_batch(pending, &mut pool_a),
                || {
                    read_fingerprint_chunk(
                        next_chunk,
                        &mut pool_b,
                        &c_configs,
                        python_imports,
                        &ts_configs,
                        &visit_inline,
                    )
                },
            );
            hash_res?;
            pending = next_res?;
            std::mem::swap(&mut pool_a, &mut pool_b);
        }
        hash_batch(pending, &mut pool_a)?;
    }
    Ok(hash.finish_hex())
}

/// Hash a snapshot file in bounded chunks for the freshness manifest.
#[cfg(test)]
pub(crate) fn snapshot_revision(path: &Path) -> std::io::Result<String> {
    let mut reader = std::fs::File::open(path)?;
    let mut hash = StableFnv::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.write(&buffer[..read]);
    }
    Ok(hash.finish_hex())
}

pub(crate) fn publish_freshness_manifest(
    root: &Path,
    graph_revision: String,
    indexed_source_fingerprint: String,
) -> std::io::Result<()> {
    let manifest = FreshnessManifest {
        index_layout_version: INDEX_LAYOUT_VERSION,
        gen_logic_version: crate::types::GEN_LOGIC_VERSION,
        filter_fingerprint: aden_core::filter::built_in_ignore_fingerprint(),
        graph_revision,
        // Capture this before generation begins. If a file mutates mid-gen,
        // the post-gen observation differs and the next read re-arms refresh.
        source_fingerprint: indexed_source_fingerprint,
    };
    let path = manifest_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&manifest)?)?;
    std::fs::rename(tmp, path)
}

/// Reuse path derivation within one freshness operation, never across requests.
/// Source observations and store existence are deliberately not cached here.
struct FreshnessPaths {
    root: PathBuf,
    project_dir: PathBuf,
}

impl FreshnessPaths {
    fn new(path: &Path) -> Self {
        let root = find_project_root(path);
        let project_dir = aden_paths::project_dir(&root);
        Self { root, project_dir }
    }
}

fn load_manifest(paths: &FreshnessPaths) -> Option<FreshnessManifest> {
    let _trace = crate::read_trace::span(crate::read_trace::Stage::ManifestLoad);
    serde_json::from_slice(&std::fs::read(paths.project_dir.join("freshness.json")).ok()?).ok()
}

pub(crate) fn current_manifest_if_valid(root: &Path) -> Option<FreshnessManifest> {
    let manifest: FreshnessManifest =
        serde_json::from_slice(&std::fs::read(manifest_path(root)).ok()?).ok()?;
    manifest_policy_is_current(&manifest).then_some(manifest)
}

pub(crate) fn published_revision(path: &Path) -> Option<String> {
    load_manifest(&FreshnessPaths::new(path))
        .filter(manifest_policy_is_current)
        .map(|manifest| manifest.graph_revision)
}

pub(crate) fn snapshot_matches_revision(bytes: &[u8], revision: &str) -> bool {
    let mut hash = StableFnv::new();
    hash.write(bytes);
    hash.finish_hex() == revision
}

fn read_store(paths: &FreshnessPaths) -> (PathBuf, bool) {
    let _trace = crate::read_trace::span(crate::read_trace::Stage::StoreResolve);
    // Match aden_paths::resolve_read_store, including a missing pinned store's
    // legacy fallback. Only identity/path derivation is reused, not existence.
    let central = std::env::var_os("ADEN_STORE")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.project_dir.join("store"));
    if central.exists() {
        return (central, false);
    }
    let legacy = paths.root.join(".aden").join("store");
    if legacy.exists() {
        return (legacy, true);
    }
    (central, false)
}

fn manifest_policy_is_current(manifest: &FreshnessManifest) -> bool {
    manifest.index_layout_version == INDEX_LAYOUT_VERSION
        && manifest.gen_logic_version == crate::types::GEN_LOGIC_VERSION
        && manifest.filter_fingerprint == aden_core::filter::built_in_ignore_fingerprint()
}

/// Machine-readable freshness for agents (JSON envelope).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // `Unavailable` reserved for hard store failures in the wire contract
pub enum Freshness {
    /// Graph matches the working tree (or was just refreshed).
    Current,
    /// Answering from last snapshot; tree may have changed or refresh is in flight.
    Snapshot,
    /// Decision tools waited; graph may still lag the tree.
    Lagging,
    /// No store / first build in progress or unavailable.
    Building,
    /// Hard failure / unusable store.
    Unavailable,
}

impl Freshness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Snapshot => "snapshot",
            Self::Lagging => "lagging",
            Self::Building => "building",
            Self::Unavailable => "unavailable",
        }
    }
}

impl From<Freshness> for ReceiptFreshness {
    fn from(value: Freshness) -> Self {
        match value {
            Freshness::Current => Self::Current,
            Freshness::Snapshot => Self::Snapshot,
            Freshness::Lagging => Self::Lagging,
            Freshness::Building => Self::Building,
            Freshness::Unavailable => Self::Unavailable,
        }
    }
}

/// Rebuild the store from source IF (and only if) it exists on disk but is in a
/// storage-engine format this build cannot read (e.g. a legacy Fjall store or schema upgrade).
///
/// Returns `true` when a rebuild was triggered. Unlike [`ensure_fresh`], this
/// does NOT regenerate on mere mtime staleness — it fires solely on the
/// format-mismatch signal.
pub(crate) fn recover_if_incompatible_store(path: &Path) -> bool {
    recover_incompatible_store(&FreshnessPaths::new(path), None)
}

fn recover_incompatible_store(
    paths: &FreshnessPaths,
    deadline: Option<&AuthoritativeDeadline>,
) -> bool {
    let _trace = crate::read_trace::span(crate::read_trace::Stage::StoreCompatibility);
    let (store, _) = read_store(paths);
    // A recognized current engine header answers this format-only question
    // without opening/recovering the entire database. Unknown markers retain
    // the engine's authoritative classification; they never trigger a rebuild
    // based solely on our bounded probe.
    if !store.exists() || Storage::has_current_format_marker(&store) {
        return false;
    }
    let Some(store_str) = store.to_str() else {
        return false;
    };
    crate::read_trace::compatibility_store_open();
    if matches!(
        Storage::open_existing(store_str),
        Err(aden_store::StoreError::IncompatibleVersion(_))
    ) {
        return match traced_refresh(&paths.root, deadline) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("aden: could not rebuild the incompatible store: {e}");
                false
            }
        };
    }
    false
}

/// True when callers opt out of silent incremental regen on every query.
/// Escape hatch for CI freeze / offline snapshot reads — not the MCP default.
pub(crate) fn skip_auto_gen_on_read() -> bool {
    match std::env::var("ADEN_SKIP_AUTO_GEN") {
        Ok(v) => {
            let t = v.trim();
            !t.is_empty() && !matches!(t, "0" | "false" | "no" | "off")
        }
        Err(_) => false,
    }
}

/// Whether the index lags the working tree (presence + per-file mtime).
///
/// Stale when any of:
/// - a live source is missing from the gen-cache (new file)
/// - a live source's mtime is newer than its cache entry (edit)
/// - a cache entry's source is no longer live (delete / rename / ignore)
/// - the store exists, sources exist, but the cache is empty
pub fn index_is_stale(path: &Path) -> bool {
    index_is_stale_for_project(&FreshnessPaths::new(path))
}

pub(crate) fn index_is_stale_for_root(root: &Path) -> bool {
    index_is_stale_for_project(&FreshnessPaths::new(root))
}

fn index_is_stale_for_project(paths: &FreshnessPaths) -> bool {
    let (existing_store, _) = read_store(paths);
    if !existing_store.exists() {
        return false;
    }

    // A valid manifest is the sole authoritative source-to-graph binding.
    // The legacy mtime/cache fallback cannot distinguish same-second,
    // equal-sized rewrites, so absent, corrupt, or unwriteable manifests must
    // never yield a `current` claim.
    let Some(manifest) = load_manifest(paths) else {
        return true;
    };
    if !manifest_policy_is_current(&manifest) {
        return true;
    }
    source_fingerprint(&paths.root)
        .map(|observed| observed != manifest.source_fingerprint)
        .unwrap_or(true)
}

pub const STALE_HINT: &str = "NOTE: index may lag the working tree — refresh in progress or last snapshot served. Blast-radius tools wait briefly; explore tools fail open.";

/// Whether the index is stale for agent-facing read output.
///
/// When auto-gen is on (default), a successful ensure_fresh leaves the graph
/// current; we only report lag when auto-gen was skipped *or* the tree is still
/// dirty after a non-blocking refresh attempt (writer busy).
pub fn read_index_stale(path: &Path) -> bool {
    index_is_stale(path)
}

/// One observation supplies both the classification and its receipt. Re-reading
/// the entire tree for each field doubled output-time I/O on large projects and
/// could attach a different source fingerprint to the classification.
fn observe_freshness(path: &Path) -> (Freshness, ContextReceipt) {
    // This final observation resolves independently of ensure_fresh and always
    // fingerprints the live tree again; never reuse the pre-query observation.
    let paths = FreshnessPaths::new(path);
    let (store, _) = read_store(&paths);
    let manifest = load_manifest(&paths);
    let observed = source_fingerprint(&paths.root).ok();
    classify_freshness(&paths, store, manifest, observed)
}

fn classify_freshness(
    paths: &FreshnessPaths,
    store: PathBuf,
    manifest: Option<FreshnessManifest>,
    observed: Option<String>,
) -> (Freshness, ContextReceipt) {
    let current = manifest.as_ref().is_some_and(|manifest| {
        manifest_policy_is_current(manifest)
            && observed.as_ref() == Some(&manifest.source_fingerprint)
    });
    let freshness = if !store.exists() {
        Freshness::Building
    } else if !current {
        if paths.project_dir.join("graph.snapshot").is_file() {
            Freshness::Lagging
        } else {
            Freshness::Snapshot
        }
    } else {
        Freshness::Current
    };
    let cause =
        if !current && store.exists() && refresh_cause() == "none" && skip_auto_gen_on_read() {
            "frozen"
        } else {
            refresh_cause()
        };
    let receipt = ContextReceipt::new()
        .with_freshness(freshness.into())
        .with_revision(manifest.map(|m| m.graph_revision), observed, cause);
    (freshness, receipt)
}

#[derive(Debug, Clone)]
pub(crate) struct ReadObservation {
    pub freshness: Freshness,
    pub receipt: ContextReceipt,
}

/// Source fingerprint captured during a shared single-pass grep scan, bound to
/// the manifest's `graph_revision` observed before scanning began.
#[derive(Debug, Clone)]
pub(crate) struct SharedScanObservation {
    pub fingerprint: String,
    pub expected_revision: Option<String>,
}

/// Scan and fingerprint every indexed source file in one pass (both inline
/// buffers and streamed >1 MiB files), returning any grep-only secret paths
/// separately.
pub(crate) fn scan_shared_sources(
    path: &Path,
    visit_inline: impl Fn(&Path, &str, &[u8]) + Sync,
    visit_stream: impl FnMut(&Path, &str, &mut dyn std::io::BufRead) + Send,
) -> Option<(SharedScanObservation, Vec<PathBuf>)> {
    let expected_revision = published_revision(path);
    let mut trace = crate::read_trace::span(crate::read_trace::Stage::Fingerprint);
    let (sources, grep_only) = {
        let _discovery = crate::read_trace::span(crate::read_trace::Stage::FingerprintDiscovery);
        crate::util::discover_grep_fingerprint_sources(path).ok()?
    };
    let paths = FreshnessPaths::new(path);
    let fingerprint = fingerprint_sources(
        &paths.root,
        sources,
        visit_inline,
        visit_stream,
        &mut trace,
        &mut super::python_imports::PythonImportConfigs::default(),
    )
    .ok()?;
    Some((
        SharedScanObservation {
            fingerprint,
            expected_revision,
        },
        grep_only,
    ))
}

pub(crate) fn observe_read_freshness_after_scan(
    path: &Path,
    shared: Option<SharedScanObservation>,
) -> ReadObservation {
    if let Some(shared) = shared {
        let paths = FreshnessPaths::new(path);
        let (store, _) = read_store(&paths);
        let manifest = load_manifest(&paths);
        // Recheck the manifest after scanning and span attribution. Reuse the
        // shared fingerprint only when the observed revision matches before
        // and after (or when no manifest existed before or after during an
        // active-writer lagging read).
        match (shared.expected_revision, manifest) {
            (Some(expected_rev), Some(manifest))
                if manifest_policy_is_current(&manifest)
                    && manifest.graph_revision == expected_rev =>
            {
                let (freshness, receipt) =
                    classify_freshness(&paths, store, Some(manifest), Some(shared.fingerprint));
                return ReadObservation { freshness, receipt };
            }
            (None, None)
                if paths.project_dir.join("freshness.json").try_exists().ok() == Some(false)
                    && store.exists()
                    && paths.project_dir.join("graph.snapshot").is_file() =>
            {
                let (freshness, receipt) =
                    classify_freshness(&paths, store, None, Some(shared.fingerprint));
                return ReadObservation { freshness, receipt };
            }
            _ => {}
        }
    }
    observe_read_freshness(path)
}

pub(crate) fn observe_read_freshness(path: &Path) -> ReadObservation {
    let (freshness, receipt) = observe_freshness(path);
    ReadObservation { freshness, receipt }
}

pub(crate) fn augment_read_json_observed(
    value: serde_json::Value,
    observation: &ReadObservation,
) -> serde_json::Value {
    let stale = observation.freshness != Freshness::Current;
    augment_read_json_for_root(
        Some(observation.receipt.clone()),
        stale,
        observation.freshness,
        value,
    )
}

/// Fast pre-check (no source tree walk) for whether an optimistic JSON read
/// may defer `ensure_fresh` until post-query freshness observation. Returns the
/// manifest's expected `graph_revision` so mid-read concurrent regeneration is
/// detected when post-read observation reports a different revision.
fn can_attempt_optimistic_read(path: &Path) -> Option<String> {
    if require_fresh() {
        return None;
    }
    let paths = FreshnessPaths::new(path);
    let (store, _) = read_store(&paths);
    if !store.exists() || !Storage::has_current_format_marker(&store) {
        return None;
    }
    let manifest = load_manifest(&paths)?;
    manifest_policy_is_current(&manifest).then_some(manifest.graph_revision)
}

/// Avoid scanning the source tree twice on warm JSON reads (`ensure_fresh` +
/// `augment_read_json`): when a valid store + manifest already exist, run the
/// read closure first and validate staleness once inside its receipt
/// observation, falling back to `ensure_fresh_with_policy` + one retry if the
/// tree is dirty or the read failed before observation.
pub(crate) fn run_with_optimistic_freshness<T, E, F>(
    path: &Path,
    policy: FreshPolicy,
    use_optimistic: bool,
    op: F,
) -> Result<T, E>
where
    F: FnMut() -> Result<(T, Option<ReadObservation>), E>,
{
    run_with_optimistic_freshness_with(path, use_optimistic, op, |target, already_stale| {
        ensure_fresh_with_policy_known_stale(target, policy, already_stale);
    })
}

fn run_with_optimistic_freshness_with<T, E, F, R>(
    path: &Path,
    use_optimistic: bool,
    mut op: F,
    mut refresh: R,
) -> Result<T, E>
where
    F: FnMut() -> Result<(T, Option<ReadObservation>), E>,
    R: FnMut(&Path, bool),
{
    if use_optimistic && let Some(expected_rev) = can_attempt_optimistic_read(path) {
        set_refresh_cause(0);
        match op() {
            Ok((value, Some(obs)))
                if (obs.freshness == Freshness::Current
                    && obs.receipt.graph_revision.as_deref() == Some(expected_rev.as_str()))
                    || skip_auto_gen_on_read() =>
            {
                return Ok(value);
            }
            Ok((value, None)) if skip_auto_gen_on_read() => {
                return Ok(value);
            }
            Err(err) if skip_auto_gen_on_read() => return Err(err),
            Ok((_, Some(obs))) => {
                // The optimistic read already fingerprinted the live tree and observed
                // staleness — pass that through so ensure_fresh skips a duplicate scan.
                let already_stale = obs.freshness != Freshness::Current;
                refresh(path, already_stale);
                let (value, _) = op()?;
                return Ok(value);
            }
            _ => {
                refresh(path, false);
                let (value, _) = op()?;
                return Ok(value);
            }
        }
    }
    refresh(path, false);
    let (value, _) = op()?;
    Ok(value)
}

/// Add legacy freshness fields and the versioned Context Receipt to read JSON.
///
/// Migration: legacy `freshness`, `index_stale`, `stale_hint`, and `items`
/// fields remain unchanged for the compatibility window. New consumers read the
/// nested `context_receipt` object. The receipt is deliberately nested so its
/// future fields cannot collide with payload fields.
/// Bare arrays retain the established `items` wrapper.
pub fn augment_read_json(path: &Path, value: serde_json::Value) -> serde_json::Value {
    let (freshness, receipt) = observe_freshness(path);
    let stale = freshness != Freshness::Current;
    augment_read_json_for_root(Some(receipt), stale, freshness, value)
}

#[cfg(test)]
fn augment_read_json_with_freshness(
    stale: bool,
    freshness: Freshness,
    value: serde_json::Value,
) -> serde_json::Value {
    augment_read_json_for_root(None, stale, freshness, value)
}

fn augment_read_json_for_root(
    receipt: Option<ContextReceipt>,
    stale: bool,
    freshness: Freshness,
    value: serde_json::Value,
) -> serde_json::Value {
    let insert = |map: &mut serde_json::Map<String, serde_json::Value>| {
        map.insert(
            "freshness".into(),
            serde_json::Value::String(freshness.as_str().into()),
        );
        map.insert("index_stale".into(), serde_json::Value::Bool(stale));
        if stale {
            map.insert(
                "stale_hint".into(),
                serde_json::Value::String(STALE_HINT.into()),
            );
        }
        // A legacy producer may already own this field. Preserve it exactly;
        // changing its shape would be a breaking migration. Aden-generated
        // read envelopes reserve this namespace and therefore receive v1.
        map.entry("context_receipt").or_insert_with(|| {
            serde_json::to_value(
                receipt.unwrap_or_else(|| ContextReceipt::new().with_freshness(freshness.into())),
            )
            .expect("ContextReceipt always serializes")
        });
    };
    match value {
        serde_json::Value::Object(mut map) => {
            insert(&mut map);
            serde_json::Value::Object(map)
        }
        other => {
            let mut map = serde_json::Map::new();
            insert(&mut map);
            map.insert("items".into(), other);
            serde_json::Value::Object(map)
        }
    }
}

/// Print a stale-index hint when the tree lags (JSON uses envelope fields).
pub fn maybe_print_stale_hint(path: &Path, json: bool) {
    if !json && read_index_stale(path) {
        println!("{STALE_HINT}");
    }
}

/// RAII guard: prints [`maybe_print_stale_hint`] when the read command completes.
pub struct StaleHintGuard {
    root: Option<PathBuf>,
}

impl StaleHintGuard {
    pub fn new(path: &Path, json: bool) -> Self {
        Self {
            // JSON receives freshness in its envelope; its terminal guard has
            // nothing to print, so avoid even resolving the project root.
            root: (!json).then(|| find_project_root(path)),
        }
    }
}

impl Drop for StaleHintGuard {
    fn drop(&mut self) {
        if let Some(root) = &self.root {
            maybe_print_stale_hint(root, false);
        }
    }
}

/// Ensure the store is up to date before a read (explore policy: non-blocking).
pub fn ensure_fresh(path: &Path) {
    ensure_fresh_with_policy(path, FreshPolicy::Explore);
}

/// Decision-grade tools: short-wait for an in-flight gen when the index is stale.
pub fn ensure_fresh_decision(path: &Path) {
    ensure_fresh_with_policy(path, FreshPolicy::Decision);
}

pub fn ensure_fresh_with_policy(path: &Path, policy: FreshPolicy) {
    ensure_fresh_with_policy_known_stale(path, policy, false);
}

fn ensure_fresh_with_policy_known_stale(
    path: &Path,
    policy: FreshPolicy,
    already_observed_stale: bool,
) {
    let _trace = crate::read_trace::span(crate::read_trace::Stage::EnsureFresh);
    set_refresh_cause(0);
    let authoritative_deadline = begin_authoritative_deadline();
    let authoritative = authoritative_deadline.as_deref();
    let paths = FreshnessPaths::new(path);
    let root = &paths.root;
    let skip_auto = skip_auto_gen_on_read();
    let (existing_store, legacy) = read_store(&paths);
    if !existing_store.exists() {
        set_refresh_cause(2);
        if !skip_auto && matches!(traced_refresh(root, authoritative), Ok(true)) {
            set_refresh_cause(4);
        }
        enforce_authoritative(&paths, authoritative);
        return;
    }

    if !skip_auto && recover_incompatible_store(&paths, authoritative) {
        set_refresh_cause(3);
        enforce_authoritative(&paths, authoritative);
        return;
    }

    if skip_auto {
        if already_observed_stale || index_is_stale_for_project(&paths) {
            set_refresh_cause(5);
            enforce_authoritative(&paths, authoritative);
        }
        return;
    }
    if !already_observed_stale && !index_is_stale_for_project(&paths) {
        return;
    }
    // A live worker invalidates the manifest while updating the store. Probe
    // the published snapshot directly; the normal reader still validates its
    // payload and any available revision. Never wait on the job's launch gate.
    if policy == FreshPolicy::Explore
        && authoritative.is_none()
        && !legacy
        && std::env::var_os("ADEN_STORE").is_none()
        && generation_job::Paths::for_store(root.clone(), &existing_store).has_running_worker()
    {
        let snapshot = paths.project_dir.join("graph.snapshot");
        if std::fs::symlink_metadata(&snapshot).is_ok_and(|m| m.is_file())
            && aden_graph::snapshot::has_valid_header(&snapshot)
        {
            set_refresh_cause(4);
            return;
        }
    }
    set_refresh_cause(1);
    let decision_deadline = (policy == FreshPolicy::Decision || require_fresh())
        .then(|| Instant::now() + DECISION_WAIT);

    // Silent incremental regen (single-flight inside gen; fail-open if locked).
    // Dirty re-arm: up to two more silent gens when we successfully refreshed but
    // the tree changed again under us.
    for _ in 0..3 {
        let pending = matches!(traced_refresh(root, authoritative), Ok(true));
        if !index_is_stale_for_project(&paths) {
            return;
        }
        // Waiting for this job already used the refresh budget. A stale read
        // can report the pending job without starting or waiting on it again.
        if pending {
            set_refresh_cause(4);
            enforce_authoritative(&paths, authoritative);
            return;
        }
        // Still stale: either lock was contended or more edits landed mid-gen.
        if let Some(deadline) = decision_deadline {
            set_refresh_cause(4);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            wait_for_refresh_or_timeout(root, remaining);
            if !index_is_stale_for_project(&paths) {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            // Continue loop for another silent attempt after the wait.
        } else {
            // Explore: fail-open immediately (serve last snapshot).
            enforce_authoritative(&paths, authoritative);
            return;
        }
    }
    set_refresh_cause(6);
    enforce_authoritative(&paths, authoritative);
}

/// Return whether the generation job was still active when the wait ended.
fn traced_refresh(
    root: &Path,
    deadline: Option<&AuthoritativeDeadline>,
) -> Result<bool, Box<dyn std::error::Error>> {
    let _trace = crate::read_trace::span(crate::read_trace::Stage::Refresh);
    let job = generation_job::start(root)?;
    // Preserve immediate freshness for ordinary small refreshes, with the same
    // bounded wait for large builds. Only this caller waits, never the worker.
    let observe = |status: &generation_job::JobStatus| {
        if let Some(deadline) = deadline {
            deadline.observe(status);
        }
    };
    observe(&job);
    let status = generation_job::wait(root, &job.job_id, DECISION_WAIT, observe)?;
    if status.active() || status.state == "completed" {
        Ok(status.active())
    } else {
        Err(status
            .error
            .unwrap_or_else(|| format!("generation {}", status.state))
            .into())
    }
}

fn enforce_authoritative(paths: &FreshnessPaths, deadline: Option<&AuthoritativeDeadline>) {
    if let Some(deadline) = deadline
        && (!read_store(paths).0.exists() || index_is_stale_for_project(paths))
    {
        deadline.reject();
    }
}

/// Wait for the active writer to release its lock or for the deadline to pass.
///
/// Source freshness is deliberately checked by the caller before and after this
/// wait. Polling it here would rescan and hash a large working tree every 50ms.
fn wait_for_refresh_or_timeout(root: &Path, budget: Duration) {
    let deadline = Instant::now() + budget;
    let lock_path = aden_paths::store_lock_file(root);
    loop {
        match aden_core::lock::inspect_lock(&lock_path) {
            aden_core::lock::LockState::Missing | aden_core::lock::LockState::Stale(_) => return,
            aden_core::lock::LockState::Active(_)
            | aden_core::lock::LockState::Malformed
            | aden_core::lock::LockState::Unreadable(_) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50).min(remaining));
    }
}

#[cfg(test)]
mod skip_auto_gen_tests {
    use super::*;
    use crate::util::discover_source_files;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn with_env(key: &str, value: Option<&str>, f: impl FnOnce()) {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var(key).ok();
        match value {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
        f();
        match prev {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }

    #[test]
    fn manifests_bind_the_builtin_filter_policy() {
        let legacy: FreshnessManifest = serde_json::from_value(serde_json::json!({
            "index_layout_version": INDEX_LAYOUT_VERSION,
            "graph_revision": "old",
            "source_fingerprint": "source"
        }))
        .unwrap();
        assert_eq!(legacy.filter_fingerprint, 0);
        assert!(!manifest_policy_is_current(&legacy));

        let current = FreshnessManifest {
            index_layout_version: INDEX_LAYOUT_VERSION,
            gen_logic_version: crate::types::GEN_LOGIC_VERSION,
            filter_fingerprint: aden_core::filter::built_in_ignore_fingerprint(),
            graph_revision: "current".into(),
            source_fingerprint: "source".into(),
        };
        assert!(manifest_policy_is_current(&current));
        let mut outdated = current;
        outdated.gen_logic_version = 0;
        assert!(!manifest_policy_is_current(&outdated));
    }

    #[test]
    fn streaming_source_fingerprint_matches_collecting_algorithm() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("z.rs"), b"fn z() {}\n").unwrap();
        std::fs::write(dir.path().join("a.rs"), b"fn a() {}\n").unwrap();

        let mut sources = discover_source_files(dir.path()).unwrap();
        sources.sort();
        let records: Vec<_> = sources
            .into_iter()
            .map(|source| {
                let relative = source.strip_prefix(dir.path()).unwrap();
                (
                    relative.to_string_lossy().into_owned(),
                    std::fs::read(source).unwrap(),
                )
            })
            .collect();

        assert_eq!(source_fingerprint(dir.path()).unwrap(), stable_hex(records));
    }

    #[test]
    fn parallel_source_fingerprint_matches_sequential_reference() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/nested/deep")).unwrap();
        std::fs::create_dir_all(root.join("include")).unwrap();
        std::fs::write(root.join("src/empty.rs"), b"").unwrap();
        std::fs::write(root.join("src/nested/deep/mod.rs"), b"pub fn deep() {}\n").unwrap();
        std::fs::write(root.join("include/api.h"), b"#define API_VER 1\n").unwrap();
        std::fs::write(
            root.join("src/nested/impl.c"),
            b"#include \"api.h\"\nint run(void) { return API_VER; }\n",
        )
        .unwrap();
        let medium = format!("// {}\n", "m".repeat(90 * 1024));
        std::fs::write(root.join("src/medium.rs"), medium.as_bytes()).unwrap();
        // Exercise the >1 MiB streaming fallback branch alongside inline batches.
        let streamed = format!("// {}\n", "s".repeat(1024 * 1024 + 128));
        std::fs::write(root.join("src/streamed.rs"), streamed.as_bytes()).unwrap();

        // Sequential reference matching the original algorithm byte-for-byte.
        let mut sources = discover_source_files(root).unwrap();
        sources.sort();
        let mut expected_hash = StableFnv::new();
        let mut buffer = [0_u8; 64 * 1024];
        let relative_root = aden_paths::RelativeRoot::new(root);
        for source in sources {
            if matches!(source.extension().and_then(|e| e.to_str()), Some("c" | "h")) {
                let config = aden_parse::macro_declarations::config_fingerprint(&source).unwrap();
                expected_hash.write_len(config.len() as u64);
                expected_hash.write(config.as_bytes());
            }
            let relative = relative_root
                .relative_to(&source)
                .unwrap_or_else(|| source.strip_prefix(root).unwrap_or(&source).to_path_buf());
            let relative = crate::util::normalize_sep(&relative);
            expected_hash.write_len(relative.len() as u64);
            expected_hash.write(relative.as_bytes());

            let mut reader = std::fs::File::open(&source).unwrap();
            expected_hash.write_len(reader.metadata().unwrap().len());
            loop {
                let read = reader.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                expected_hash.write(&buffer[..read]);
            }
        }
        let expected = expected_hash.finish_hex();
        let actual = source_fingerprint(root).unwrap();

        assert_eq!(actual.len(), 16);
        assert!(actual.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(actual, expected);
    }

    #[test]
    fn snapshot_revision_is_stable_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.snapshot");
        let bytes: Vec<u8> = (0..150_000).map(|index| (index % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let mut expected = StableFnv::new();
        expected.write(&bytes);
        assert_eq!(snapshot_revision(&path).unwrap(), expected.finish_hex());
    }

    #[test]
    fn augment_read_json_wraps_arrays_and_tags_objects() {
        let obj = augment_read_json_with_freshness(
            false,
            Freshness::Current,
            serde_json::json!({"total": 0, "matches": []}),
        );
        assert_eq!(obj["total"], 0);
        assert_eq!(obj["index_stale"].as_bool(), Some(false));
        assert_eq!(obj["freshness"].as_str(), Some("current"));
        assert!(obj.get("stale_hint").is_none());
        assert_eq!(obj["context_receipt"]["schema_version"], 1);
        assert_eq!(obj["context_receipt"]["freshness"], "current");

        let arr =
            augment_read_json_with_freshness(false, Freshness::Current, serde_json::json!(["a"]));
        assert_eq!(arr["items"][0], "a");
        assert_eq!(arr["index_stale"].as_bool(), Some(false));

        let stale = augment_read_json_with_freshness(
            true,
            Freshness::Lagging,
            serde_json::json!({"total": 1}),
        );
        assert_eq!(stale["index_stale"].as_bool(), Some(true));
        assert_eq!(stale["freshness"].as_str(), Some("lagging"));
        assert_eq!(stale["stale_hint"].as_str(), Some(STALE_HINT));
        assert_eq!(stale["context_receipt"]["freshness"], "lagging");

        let legacy = augment_read_json_with_freshness(
            false,
            Freshness::Current,
            serde_json::json!({"context_receipt":{"legacy":true}}),
        );
        assert_eq!(
            legacy["context_receipt"],
            serde_json::json!({"legacy":true})
        );

        let array = augment_read_json_with_freshness(
            false,
            Freshness::Current,
            serde_json::json!([{"context_receipt":{"payload":true}}]),
        );
        assert_eq!(
            array["items"][0]["context_receipt"],
            serde_json::json!({"payload":true})
        );
        assert_eq!(array["context_receipt"]["schema_version"], 1);
    }

    #[test]
    fn skip_auto_gen_env_is_truthy_except_off_values() {
        with_env("ADEN_SKIP_AUTO_GEN", None, || {
            assert!(!skip_auto_gen_on_read());
        });
        with_env("ADEN_SKIP_AUTO_GEN", Some("1"), || {
            assert!(skip_auto_gen_on_read());
        });
        with_env("ADEN_SKIP_AUTO_GEN", Some("true"), || {
            assert!(skip_auto_gen_on_read());
        });
        with_env("ADEN_SKIP_AUTO_GEN", Some("0"), || {
            assert!(!skip_auto_gen_on_read());
        });
        with_env("ADEN_SKIP_AUTO_GEN", Some("false"), || {
            assert!(!skip_auto_gen_on_read());
        });
    }

    #[test]
    fn freshness_as_str_labels() {
        assert_eq!(Freshness::Current.as_str(), "current");
        assert_eq!(Freshness::Lagging.as_str(), "lagging");
        assert_eq!(Freshness::Snapshot.as_str(), "snapshot");
    }

    #[test]
    fn optimistic_read_runs_single_pass_when_current_or_frozen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='opt-read-test'\nversion='0.1.0'\n",
        )
        .unwrap();
        let src = root.join("lib.rs");
        std::fs::write(&src, "pub fn one() {}\n").unwrap();

        crate::indexer::r#gen::cmd_gen_silent(root).unwrap();
        let last_already_stale = std::cell::Cell::new(None);
        let refresh = |p: &Path, already_stale: bool| {
            last_already_stale.set(Some(already_stale));
            crate::indexer::r#gen::cmd_gen_silent(p).unwrap();
        };

        with_env("ADEN_SKIP_AUTO_GEN", None, || {
            let mut calls = 0usize;
            let value = run_with_optimistic_freshness_with(
                root,
                true,
                || -> Result<(serde_json::Value, Option<ReadObservation>), ()> {
                    calls += 1;
                    let obs = observe_read_freshness(root);
                    let json = augment_read_json_observed(serde_json::json!({ "ok": true }), &obs);
                    Ok((json, Some(obs)))
                },
                refresh,
            )
            .unwrap();
            assert_eq!(calls, 1, "clean optimistic read must run in one pass");
            assert_eq!(value["freshness"], "current");

            std::fs::write(&src, "pub fn one() {}\npub fn two() {}\n").unwrap();
            let mut dirty_calls = 0usize;
            let refreshed = run_with_optimistic_freshness_with(
                root,
                true,
                || -> Result<(serde_json::Value, Option<ReadObservation>), ()> {
                    dirty_calls += 1;
                    let obs = observe_read_freshness(root);
                    let json = augment_read_json_observed(serde_json::json!({ "ok": true }), &obs);
                    Ok((json, Some(obs)))
                },
                refresh,
            )
            .unwrap();
            assert_eq!(
                dirty_calls, 2,
                "dirty optimistic read must refresh and retry once"
            );
            assert_eq!(
                last_already_stale.get(),
                Some(true),
                "dirty optimistic read must tell ensure_fresh it already observed staleness"
            );
            assert_eq!(refreshed["freshness"], "current");

            // Concurrent revision bump mid-read on a clean tree must also trigger retry.
            let mut raced_calls = 0usize;
            let raced = run_with_optimistic_freshness_with(
                root,
                true,
                || -> Result<(serde_json::Value, Option<ReadObservation>), ()> {
                    raced_calls += 1;
                    let mut obs = observe_read_freshness(root);
                    if raced_calls == 1 {
                        obs.receipt.graph_revision = Some("0000000000000000".to_string());
                    }
                    let json = augment_read_json_observed(serde_json::json!({ "ok": true }), &obs);
                    Ok((json, Some(obs)))
                },
                refresh,
            )
            .unwrap();
            assert_eq!(
                raced_calls, 2,
                "revision mismatch mid-read must refresh and retry once"
            );
            assert_eq!(
                last_already_stale.get(),
                Some(false),
                "clean tree with revision race must not assert staleness"
            );
            assert_eq!(raced["freshness"], "current");
        });

        std::fs::write(
            &src,
            "pub fn one() {}\npub fn two() {}\npub fn three() {}\n",
        )
        .unwrap();
        with_env("ADEN_SKIP_AUTO_GEN", Some("1"), || {
            let mut frozen_calls = 0usize;
            let frozen = run_with_optimistic_freshness_with(
                root,
                true,
                || -> Result<(serde_json::Value, Option<ReadObservation>), ()> {
                    frozen_calls += 1;
                    let obs = observe_read_freshness(root);
                    let json = augment_read_json_observed(serde_json::json!({ "ok": true }), &obs);
                    Ok((json, Some(obs)))
                },
                refresh,
            )
            .unwrap();
            assert_eq!(frozen_calls, 1, "frozen optimistic read must run once");
            assert_eq!(frozen["context_receipt"]["refresh_cause"], "frozen");
        });
    }
}
