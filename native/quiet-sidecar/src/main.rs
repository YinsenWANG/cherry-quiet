mod asset;
mod duplicate;
mod format;
mod import;
mod journal;
mod locks;
mod tree;

use std::collections::{BTreeMap, VecDeque};
#[cfg(test)]
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use fdl_core::markdown;
use fdl_core::store::{DocKind, INTERNAL, Store, file_name_for};
use fdl_core::whiteboard::Board;
use serde::{Deserialize, Serialize};

use crate::import::ImportResultFields;
use crate::journal::{
    AssetResultFields, DuplicateResultFields, JournalState, OpJournal, OpReceipt, RecoveryItem,
    RecoveryReport, cleanup_stale_tmp_files, host_ops_dir, journal_path, list_journal_files,
    load_journal, load_receipts, now_iso8601_utc, record_receipt_atomic, remove_file_durable,
    save_journal_atomic, sha256_hex, validate_op_id, write_bytes_atomic, write_json_atomic,
};
use crate::locks::{LibraryLocks, LockManager, global_locks, normalize_doc_key};

const ID_MAP_FILE: &str = "sidecar-ids.json";

#[derive(Debug, Deserialize)]
pub(crate) struct Request {
    #[serde(default)]
    request_id: Option<String>,
    op: String,
    library: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    op_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default, alias = "name", alias = "new_title")]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    expected_sha256: Option<String>,
    #[serde(default, alias = "target_parent", alias = "dest_folder")]
    parent: Option<String>,
    #[serde(default, alias = "src_path", alias = "file_path", alias = "asset_source")]
    source_path: Option<String>,
    #[serde(default, alias = "file_name", alias = "asset_name")]
    filename: Option<String>,
    #[serde(default)]
    alt: Option<String>,
    #[serde(default, alias = "target_id")]
    dest_id: Option<String>,
    #[serde(default)]
    now_ms: Option<u64>,
    #[serde(default)]
    paths: Option<Vec<String>>,
    #[serde(default, alias = "importKind")]
    import_kind: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct OkResponse {
    pub(crate) ok: bool,
    pub(crate) id: String,
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rel: Option<String>,
    pub(crate) sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) op_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) replayed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recovered: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rewritten_docs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trashed: Option<bool>,
    #[serde(flatten)]
    pub(crate) asset: AssetResultFields,
    #[serde(flatten)]
    pub(crate) duplicate: DuplicateResultFields,
    #[serde(flatten)]
    pub(crate) import: ImportResultFields,
}

#[derive(Debug, Serialize)]
struct TaggedOkResponse<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: &'a Option<String>,
    #[serde(flatten)]
    body: &'a OkResponse,
}

#[derive(Debug, Serialize)]
struct ErrResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    error: String,
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    op_id: Option<String>,
}

#[derive(Debug)]
pub(crate) struct SidecarError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) op_id: Option<String>,
}

impl SidecarError {
    pub(crate) fn not_found(msg: impl Into<String>) -> Self {
        Self {
            code: "NOT_FOUND",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn conflict_modified(msg: impl Into<String>) -> Self {
        Self {
            code: "CONFLICT_MODIFIED",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn conflict_exists(msg: impl Into<String>) -> Self {
        Self {
            code: "CONFLICT_EXISTS",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn unsupported_table_op(msg: impl Into<String>) -> Self {
        Self {
            code: "UNSUPPORTED_TABLE_OP",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn asset_too_large(msg: impl Into<String>) -> Self {
        Self {
            code: "ASSET_TOO_LARGE",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn invalid_path(msg: impl Into<String>) -> Self {
        Self {
            code: "INVALID_PATH",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn invalid_format(msg: impl Into<String>) -> Self {
        Self {
            code: "INVALID_FORMAT",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn unsupported_construct(msg: impl Into<String>) -> Self {
        Self {
            code: "UNSUPPORTED_CONSTRUCT",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn io(msg: impl Into<String>) -> Self {
        Self {
            code: "IO_ERROR",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn permission_denied(msg: impl Into<String>) -> Self {
        Self {
            code: "PERMISSION_DENIED",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn library_busy(msg: impl Into<String>) -> Self {
        Self {
            code: "LIBRARY_BUSY",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn write_verify_failed(msg: impl Into<String>) -> Self {
        Self {
            code: "WRITE_VERIFY_FAILED",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        Self {
            code: "INVALID_REQUEST",
            message: msg.into(),
            op_id: None,
        }
    }

    pub(crate) fn with_op_id(mut self, op_id: impl Into<String>) -> Self {
        self.op_id = Some(op_id.into());
        self
    }

    pub(crate) fn from_io(err: io::Error, context: &str) -> Self {
        if err.kind() == io::ErrorKind::NotFound {
            Self::not_found(format!("{context}: {err}"))
        } else {
            Self::io(format!("{context}: {err}"))
        }
    }

    pub(crate) fn from_store_error(err: anyhow::Error, context: &str) -> Self {
        let msg = format!("{err:#}");
        if msg.contains("已存在同名文件") {
            return Self::conflict_exists(format!("{context}: {msg}"));
        }
        if msg.contains("已被另一个实例修改") || msg.contains("已在别处被修改") {
            return Self::conflict_modified(format!("{context}: {msg}"));
        }
        if msg.contains("文档不存在") || msg.contains("文档或文件夹不存在") || msg.contains("已不在原处") {
            return Self::not_found(format!("{context}: {msg}"));
        }
        for cause in err.chain() {
            if let Some(io_err) = cause.downcast_ref::<io::Error>() {
                if io_err.kind() == io::ErrorKind::NotFound {
                    return Self::not_found(format!("{context}: {msg}"));
                }
            }
        }
        Self::io(format!("{context}: {msg}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReqKind {
    Md,
    Doc,
    Board,
}

impl ReqKind {
    fn parse(raw: Option<&str>) -> Result<Self, SidecarError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("md" | "markdown") => Ok(Self::Md),
            Some("doc" | "xml") => Ok(Self::Doc),
            Some("board" | "excalidraw") => Ok(Self::Board),
            Some("table" | "sqlite") => Err(SidecarError::unsupported_table_op(
                "SQLite table operations are not supported by sidecar",
            )),
            Some(other) => Err(SidecarError::invalid(format!(
                "unsupported kind {other:?}; expected \"md\", \"doc\", or \"board\""
            ))),
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Doc => "xml",
            Self::Board => "excalidraw",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Doc => "doc",
            Self::Board => "board",
        }
    }
}

fn detect_doc_kind(
    store: &Store,
    quiet_id: &str,
    file_path: &Path,
) -> Result<ReqKind, SidecarError> {
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if store.kind(quiet_id) == DocKind::Table || tree::is_sqlite_path(file_path) {
        return Err(SidecarError::unsupported_table_op(format!(
            "SQLite table {} is not supported by sidecar",
            file_path.display()
        )));
    }
    if store.kind(quiet_id) == DocKind::Board || ext.eq_ignore_ascii_case("excalidraw") {
        return Ok(ReqKind::Board);
    }
    if store.is_markdown(quiet_id)
        || ext.eq_ignore_ascii_case("md")
        || ext.eq_ignore_ascii_case("markdown")
        || ext.eq_ignore_ascii_case("mdown")
    {
        return Ok(ReqKind::Md);
    }
    Ok(ReqKind::Doc)
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct IdMap {
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) docs: BTreeMap<String, IdEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct IdEntry {
    pub(crate) quiet_id: String,
    pub(crate) rel: String,
}

fn id_map_path(library: &Path) -> PathBuf {
    library.join(INTERNAL).join(ID_MAP_FILE)
}

pub(crate) fn load_id_map(library: &Path) -> Result<IdMap, SidecarError> {
    let path = id_map_path(library);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<IdMap>(&bytes)
            .map_err(|e| SidecarError::io(format!("failed to parse {}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(IdMap {
            version: 1,
            docs: BTreeMap::new(),
        }),
        Err(e) => Err(SidecarError::io(format!(
            "failed to read {}: {e}",
            path.display()
        ))),
    }
}

pub(crate) fn save_id_map_atomic(library: &Path, map: &IdMap) -> Result<(), SidecarError> {
    let path = id_map_path(library);
    write_json_atomic(&path, map)
        .map_err(|e| SidecarError::io(format!("atomic write {}: {e}", path.display())))
}

pub(crate) fn library_initialized(lib_path: &Path) -> bool {
    lib_path.is_dir() && (Store::is_library(lib_path) || lib_path.join(INTERNAL).is_dir())
}

/// Resolve caller `id` (external id, Quiet UUID, or library-relative path) to `(quiet_id, disk_path)`.
/// Returns `None` if not registered or no longer present on disk.
fn resolve_doc(
    store: &Store,
    library: &Path,
    id: &str,
) -> Result<Option<(String, PathBuf)>, SidecarError> {
    let map = load_id_map(library)?;
    if let Some(entry) = map.docs.get(id) {
        if let Some(p) = store.file_path(&entry.quiet_id) {
            return Ok(Some((entry.quiet_id.clone(), p)));
        }
        let fallback = library.join(&entry.rel);
        if !entry.rel.is_empty() && fallback.exists() {
            return Ok(Some((entry.quiet_id.clone(), fallback)));
        }
        return Ok(None);
    }
    if let Some(p) = store.file_path(id) {
        return Ok(Some((id.to_string(), p)));
    }
    let trimmed = id.trim().trim_start_matches("./").trim_matches('/');
    if !trimmed.is_empty() {
        for qid in store.ids_at(trimmed) {
            if !store.is_folder(&qid) {
                if let Some(p) = store.file_path(&qid) {
                    return Ok(Some((qid, p)));
                }
            }
        }
    }
    Ok(None)
}

fn detect_doc_kind_from_path(file_path: &Path) -> Option<Result<ReqKind, SidecarError>> {
    if tree::is_sqlite_path(file_path) {
        return Some(Err(SidecarError::unsupported_table_op(format!(
            "SQLite table {} is not supported by sidecar",
            file_path.display()
        ))));
    }
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if ext.eq_ignore_ascii_case("excalidraw") {
        return Some(Ok(ReqKind::Board));
    }
    if ext.eq_ignore_ascii_case("md")
        || ext.eq_ignore_ascii_case("markdown")
        || ext.eq_ignore_ascii_case("mdown")
    {
        return Some(Ok(ReqKind::Md));
    }
    if ext.eq_ignore_ascii_case("xml") {
        return Some(Ok(ReqKind::Doc));
    }
    None
}

/// Fast read-only resolution using `sidecar-ids.json` without scanning the whole library.
/// Falls back to `Store::open_for_tools` if the id is not cached or the cached file moved.
fn resolve_doc_fast(library: &Path, id: &str) -> Result<Option<(String, PathBuf)>, SidecarError> {
    let map = load_id_map(library)?;
    if let Some(entry) = map.docs.get(id) {
        if !entry.rel.is_empty() && !entry.quiet_id.is_empty() {
            let candidate = library.join(&entry.rel);
            if candidate.is_file() {
                return Ok(Some((entry.quiet_id.clone(), candidate)));
            }
        }
    }
    let mut store = Store::open_for_tools(library.to_path_buf())
        .map_err(|e| SidecarError::from_store_error(e, "open library"))?;
    match resolve_doc(&store, library, id)? {
        Some(pair) => Ok(Some(pair)),
        None => {
            let _ = store.list();
            resolve_doc(&store, library, id)
        }
    }
}

/// Render exact Markdown bytes matching `fdl_core::Store::save` (front matter, BOM, original
/// formatting preservation, and semantic no-op detection) without requiring a library write lock.
fn render_markdown_save_bytes(
    lib_path: &Path,
    file_path: &Path,
    effective_title: &str,
    body: &str,
    disk_bytes: &[u8],
) -> Vec<u8> {
    let disk_text = std::str::from_utf8(disk_bytes).ok();
    let front = disk_text
        .map(|d| markdown::front_matter(d.trim_start_matches('\u{feff}')).0)
        .unwrap_or_default();
    let bom = if disk_text.is_some_and(|d| d.starts_with('\u{feff}')) {
        "\u{feff}"
    } else {
        ""
    };
    let doc = markdown::parse_file(body, effective_title, None);
    let opts = markdown::Options {
        library_dir: Some(lib_path),
        original: disk_text,
        dir: file_path.parent(),
        ..Default::default()
    };
    let rendered = format!("{bom}{}", markdown::write_file_with(&doc, front, &opts).text);
    if let Some(d) = disk_text {
        if d == rendered {
            return disk_bytes.to_vec();
        }
        let was = markdown::parse_file(d, effective_title, None);
        let was_rendered = format!("{bom}{}", markdown::write_file_with(&was, front, &opts).text);
        if was_rendered == rendered {
            return disk_bytes.to_vec();
        }
    }
    rendered.into_bytes()
}

/// Reuse `fdl_core::versions::snapshot` directly with the library's `history_limit`
/// so fast-path and recovery Markdown saves match `fdl_core::Store::save` verbatim.
fn snapshot_markdown_before_overwrite(
    lib_path: &Path,
    quiet_id: &str,
    previous_bytes: &[u8],
    snapshot_ms: u64,
) {
    if quiet_id.is_empty() || previous_bytes.is_empty() {
        return;
    }
    let Ok(previous) = std::str::from_utf8(previous_bytes) else {
        return;
    };
    let quiet_dir = lib_path.join(INTERNAL);
    let limit = Store::history_limit_in(lib_path);
    if let Err(err) = fdl_core::versions::snapshot(
        &quiet_dir,
        quiet_id,
        "md",
        previous,
        snapshot_ms,
        limit,
        false,
    ) {
        log_stderr_line(&format!(
            "warn: markdown history snapshot failed for quiet_id={quiet_id}: {err}"
        ));
    }
}

/// Gate 2: independently read back a persisted file from disk and verify its SHA-256 matches
/// the expected written digest before any write path may return `ok: true`.
pub(crate) fn verify_disk_readback(
    op: &str,
    op_id: &str,
    doc_id: &str,
    path: &Path,
    expected_sha256: &str,
) -> Result<String, SidecarError> {
    let expected_lower = expected_sha256.trim().to_ascii_lowercase();
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            let se = SidecarError::from_io(e, &format!("readback verify {}", path.display()))
                .with_op_id(op_id);
            let log_line = serde_json::json!({
                "event": "readback_verify",
                "ok": false,
                "code": se.code,
                "op": op,
                "op_id": op_id,
                "doc_id": doc_id,
                "path": path.to_string_lossy(),
                "expected_sha256": expected_lower,
                "actual_sha256": serde_json::Value::Null,
                "error": se.message,
            });
            log_stderr_line(&log_line.to_string());
            return Err(se);
        }
    };
    let actual_sha = sha256_hex(&bytes);
    if !actual_sha.eq_ignore_ascii_case(&expected_lower) {
        let msg = format!(
            "post-write readback verification failed for {doc_id:?} at {}: expected sha256 {expected_lower}, read back {actual_sha}",
            path.display()
        );
        let log_line = serde_json::json!({
            "event": "readback_verify",
            "ok": false,
            "code": "WRITE_VERIFY_FAILED",
            "op": op,
            "op_id": op_id,
            "doc_id": doc_id,
            "path": path.to_string_lossy(),
            "expected_sha256": expected_lower,
            "actual_sha256": actual_sha,
            "bytes": bytes.len(),
            "error": msg,
        });
        log_stderr_line(&log_line.to_string());
        return Err(SidecarError::write_verify_failed(msg).with_op_id(op_id));
    }
    let log_line = serde_json::json!({
        "event": "readback_verify",
        "ok": true,
        "op": op,
        "op_id": op_id,
        "doc_id": doc_id,
        "path": path.to_string_lossy(),
        "expected_sha256": expected_lower,
        "actual_sha256": actual_sha,
        "bytes": bytes.len(),
    });
    log_stderr_line(&log_line.to_string());
    Ok(actual_sha)
}

/// Streaming variant of [`verify_disk_readback`] for large asset files (up to 100 MiB).
pub(crate) fn verify_disk_readback_stream(
    op: &str,
    op_id: &str,
    doc_id: &str,
    path: &Path,
    expected_sha256: &str,
) -> Result<String, SidecarError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let expected_lower = expected_sha256.trim().to_ascii_lowercase();
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            let se = SidecarError::from_io(e, &format!("readback verify {}", path.display()))
                .with_op_id(op_id);
            let log_line = serde_json::json!({
                "event": "readback_verify",
                "ok": false,
                "code": se.code,
                "op": op,
                "op_id": op_id,
                "doc_id": doc_id,
                "path": path.to_string_lossy(),
                "expected_sha256": expected_lower,
                "actual_sha256": serde_json::Value::Null,
                "error": se.message,
            });
            log_stderr_line(&log_line.to_string());
            return Err(se);
        }
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total = total.saturating_add(n as u64);
            }
            Err(e) => {
                let se = SidecarError::from_io(e, &format!("readback verify {}", path.display()))
                    .with_op_id(op_id);
                let log_line = serde_json::json!({
                    "event": "readback_verify",
                    "ok": false,
                    "code": se.code,
                    "op": op,
                    "op_id": op_id,
                    "doc_id": doc_id,
                    "path": path.to_string_lossy(),
                    "expected_sha256": expected_lower,
                    "actual_sha256": serde_json::Value::Null,
                    "error": se.message,
                });
                log_stderr_line(&log_line.to_string());
                return Err(se);
            }
        }
    }
    let digest = hasher.finalize();
    let mut actual_sha = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut actual_sha, "{b:02x}");
    }
    if !actual_sha.eq_ignore_ascii_case(&expected_lower) {
        let msg = format!(
            "post-write readback verification failed for {doc_id:?} at {}: expected sha256 {expected_lower}, read back {actual_sha}",
            path.display()
        );
        let log_line = serde_json::json!({
            "event": "readback_verify",
            "ok": false,
            "code": "WRITE_VERIFY_FAILED",
            "op": op,
            "op_id": op_id,
            "doc_id": doc_id,
            "path": path.to_string_lossy(),
            "expected_sha256": expected_lower,
            "actual_sha256": actual_sha,
            "bytes": total,
            "error": msg,
        });
        log_stderr_line(&log_line.to_string());
        return Err(SidecarError::write_verify_failed(msg).with_op_id(op_id));
    }
    let log_line = serde_json::json!({
        "event": "readback_verify",
        "ok": true,
        "op": op,
        "op_id": op_id,
        "doc_id": doc_id,
        "path": path.to_string_lossy(),
        "expected_sha256": expected_lower,
        "actual_sha256": actual_sha,
        "bytes": total,
    });
    log_stderr_line(&log_line.to_string());
    Ok(actual_sha)
}

/// Optional test-only delay hook for deterministic crash-recovery tests (`kill -9` mid-flight).
/// Controlled by `QUIET_SIDECAR_TEST_HOLD_MS` (e.g. `preparing:500` or `body_committed:500`);
/// zero overhead when unset.
fn maybe_test_hold_stage(stage: &str) {
    static CONFIG: OnceLock<Option<(String, u64)>> = OnceLock::new();
    let cfg = CONFIG.get_or_init(|| {
        let raw = env::var("QUIET_SIDECAR_TEST_HOLD_MS").ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some((s, ms)) = trimmed.split_once(':') {
            let delay = ms.trim().parse::<u64>().ok()?;
            (delay > 0).then(|| (s.trim().to_string(), delay))
        } else {
            let delay = trimmed.parse::<u64>().ok()?;
            (delay > 0).then(|| ("preparing".to_string(), delay))
        }
    });
    if let Some((target, ms)) = cfg {
        if target == stage {
            thread::sleep(Duration::from_millis(*ms));
        }
    }
}

pub(crate) fn find_quiet_id_by_path(store: &Store, target: &Path) -> Option<String> {
    store
        .ids()
        .find(|qid| store.file_path(qid).as_deref() == Some(target))
        .cloned()
}

pub(crate) fn rel_of(library: &Path, path: &Path) -> String {
    path.strip_prefix(library)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

pub(crate) fn resolve_journal_path(library: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        library.join(p)
    }
}

fn compute_planned_sha256(
    lib_path: &Path,
    planned_path: &Path,
    kind: ReqKind,
    title: &str,
    body: &str,
    existing_disk_text: Option<&str>,
) -> String {
    match kind {
        ReqKind::Md => {
            let doc = markdown::parse_file(body, title, None);
            let front = match existing_disk_text {
                Some(disk) => markdown::front_matter(disk.trim_start_matches('\u{feff}')).0,
                None => markdown::front_matter(body).0,
            };
            let exported = markdown::write_file_with(
                &doc,
                "",
                &markdown::Options {
                    library_dir: Some(lib_path),
                    dir: planned_path.parent(),
                    ..Default::default()
                },
            );
            let planned = format!("{front}{}", exported.text);
            sha256_hex(planned.as_bytes())
        }
        ReqKind::Doc => {
            if existing_disk_text.is_some() || format::looks_like_xml(body) {
                sha256_hex(body.as_bytes())
            } else {
                let doc = markdown::parse_file(body, title, None);
                let xml = fdl_core::docxml::serialize(&doc);
                sha256_hex(xml.as_bytes())
            }
        }
        ReqKind::Board => {
            if existing_disk_text.is_none() && body.trim().is_empty() {
                let empty_json = Board::default().file_json();
                sha256_hex(empty_json.as_bytes())
            } else {
                sha256_hex(body.as_bytes())
            }
        }
    }
}

/// Validate a `create` payload before writing any journal or touching disk.
fn validate_create_body(kind: ReqKind, body: &str) -> Result<(), SidecarError> {
    match kind {
        ReqKind::Md => Ok(()),
        ReqKind::Doc => {
            if format::looks_like_xml(body) {
                format::validate_docxml(body)?;
            }
            Ok(())
        }
        ReqKind::Board => {
            if !body.trim().is_empty() {
                format::validate_board_json(body)?;
            }
            Ok(())
        }
    }
}

/// Create a new document inside `store.batch` using lossless raw writes for DocxXML / Board JSON.
fn create_doc_in_batch(
    store: &mut Store,
    lib_path: &Path,
    kind: ReqKind,
    title: &str,
    body: &str,
    parent_qid: Option<&str>,
    planned_path: &Path,
) -> Result<(String, PathBuf), SidecarError> {
    match kind {
        ReqKind::Md => {
            let (front, _) = markdown::front_matter(body);
            let doc = markdown::parse_file(body, title, None);
            let quiet_id = store
                .create_markdown_in(&doc, front, parent_qid)
                .map_err(|e| SidecarError::from_store_error(e, "create_markdown_in"))?;
            let actual_path = store.file_path(&quiet_id).ok_or_else(|| {
                SidecarError::io(format!("created quiet_id {quiet_id:?} has no file_path in store"))
            })?;
            Ok((quiet_id, actual_path))
        }
        ReqKind::Doc => {
            if format::looks_like_xml(body) {
                format::validate_docxml(body)?;
                write_bytes_atomic(planned_path, body.as_bytes()).map_err(|e| {
                    SidecarError::io(format!("atomic write {}: {e}", planned_path.display()))
                })?;
                let _ = store.list();
                let planned_rel = rel_of(lib_path, planned_path);
                let quiet_id = find_quiet_id_by_path(store, planned_path)
                    .or_else(|| store.ids_at(&planned_rel).into_iter().next())
                    .ok_or_else(|| {
                        SidecarError::io(format!(
                            "created DocxXML {} was not indexed by store",
                            planned_path.display()
                        ))
                    })?;
                let actual_path = store
                    .file_path(&quiet_id)
                    .unwrap_or_else(|| planned_path.to_path_buf());
                Ok((quiet_id, actual_path))
            } else {
                let doc = markdown::parse_file(body, title, None);
                let quiet_id = store
                    .create_from_in(&doc, parent_qid)
                    .map_err(|e| SidecarError::from_store_error(e, "create_from_in"))?;
                let actual_path = store.file_path(&quiet_id).ok_or_else(|| {
                    SidecarError::io(format!(
                        "created quiet_id {quiet_id:?} has no file_path in store"
                    ))
                })?;
                Ok((quiet_id, actual_path))
            }
        }
        ReqKind::Board => {
            if body.trim().is_empty() {
                let quiet_id = store
                    .create_board_in(title, &Board::default(), parent_qid)
                    .map_err(|e| SidecarError::from_store_error(e, "create_board_in"))?;
                let actual_path = store.file_path(&quiet_id).ok_or_else(|| {
                    SidecarError::io(format!(
                        "created board quiet_id {quiet_id:?} has no file_path in store"
                    ))
                })?;
                Ok((quiet_id, actual_path))
            } else {
                format::validate_board_json(body)?;
                write_bytes_atomic(planned_path, body.as_bytes()).map_err(|e| {
                    SidecarError::io(format!("atomic write {}: {e}", planned_path.display()))
                })?;
                let _ = store.list();
                let planned_rel = rel_of(lib_path, planned_path);
                let quiet_id = find_quiet_id_by_path(store, planned_path)
                    .or_else(|| store.ids_at(&planned_rel).into_iter().next())
                    .ok_or_else(|| {
                        SidecarError::io(format!(
                            "created board {} was not indexed by store",
                            planned_path.display()
                        ))
                    })?;
                let actual_path = store
                    .file_path(&quiet_id)
                    .unwrap_or_else(|| planned_path.to_path_buf());
                Ok((quiet_id, actual_path))
            }
        }
    }
}

/// Prepare validated lossless bytes for saving an existing DocxXML or Board document.
/// Returns `(final_bytes, effective_title, title_changed)`.
fn prepare_lossless_save_payload(
    kind: ReqKind,
    file_path: &Path,
    disk_bytes: &[u8],
    body: &str,
    req_title: Option<&str>,
) -> Result<(Vec<u8>, String, bool), SidecarError> {
    let file_stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();

    match kind {
        ReqKind::Doc => {
            let info = format::validate_docxml(body)?;
            let existing_title = std::str::from_utf8(disk_bytes)
                .ok()
                .and_then(|s| fdl_core::docxml::parse(s).ok())
                .map(|d| d.title.text)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| file_stem.clone());

            let requested = req_title.map(str::trim).filter(|s| !s.is_empty());
            let body_title = info.title.as_deref().unwrap_or(&existing_title);

            if let Some(new_title) = requested {
                if new_title != body_title {
                    let updated_xml = format::replace_docxml_title_text(body, new_title)?;
                    // Re-validate after surgical title update.
                    format::validate_docxml(&updated_xml)?;
                    let title_changed = new_title != existing_title;
                    return Ok((
                        updated_xml.into_bytes(),
                        new_title.to_string(),
                        title_changed,
                    ));
                }
            }

            let effective_title = requested
                .map(str::to_string)
                .or(info.title)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| existing_title.clone());
            let title_changed = effective_title != existing_title;
            Ok((body.as_bytes().to_vec(), effective_title, title_changed))
        }
        ReqKind::Board => {
            format::validate_board_json(body)?;
            let requested = req_title.map(str::trim).filter(|s| !s.is_empty());
            let effective_title = requested
                .map(str::to_string)
                .unwrap_or_else(|| file_stem.clone());
            let title_changed = effective_title != file_stem;
            Ok((body.as_bytes().to_vec(), effective_title, title_changed))
        }
        ReqKind::Md => unreachable!("Markdown save goes through Store::save"),
    }
}

pub(crate) fn ensure_id_map_entry(
    store: &Store,
    lib_path: &Path,
    doc_id: &str,
    file_path: &Path,
    hint_quiet_id: Option<&str>,
) -> Result<(), SidecarError> {
    let lib_locks = global_locks().library(lib_path);
    let _guard = lib_locks
        .id_map_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut map = load_id_map(lib_path)?;
    let new_rel = rel_of(lib_path, file_path);
    let qid = hint_quiet_id
        .map(str::to_string)
        .or_else(|| find_quiet_id_by_path(store, file_path))
        .or_else(|| store.ids_at(&new_rel).into_iter().next())
        .or_else(|| map.docs.get(doc_id).map(|e| e.quiet_id.clone()));

    let Some(quiet_id) = qid else {
        return Ok(());
    };

    let needs_update = match map.docs.get(doc_id) {
        Some(existing) => existing.quiet_id != quiet_id || existing.rel != new_rel,
        None => true,
    };
    if needs_update {
        map.version = 1;
        map.docs
            .insert(doc_id.to_string(), IdEntry { quiet_id, rel: new_rel });
        save_id_map_atomic(lib_path, &map)?;
    }
    Ok(())
}

/// Finalize a journal entry once disk body is durable without acquiring a library-wide Store lock:
/// 1) Persist idempotency receipt into `.quiet/sidecar-op-receipts.json` (under short `receipts_lock`)
/// 2) Advance per-op journal state -> `committed` (unlocked, per-op file)
/// 3) Durably remove `.quiet/host-ops/<op_id>.json` (unlocked, per-op file)
pub(crate) fn finalize_committed_no_store(
    lib_path: &Path,
    journal: &mut OpJournal,
    final_path: &Path,
    final_sha256: &str,
) -> Result<(), SidecarError> {
    let now = now_iso8601_utc();
    let is_delete = journal.op.as_deref() == Some("delete");
    let receipt = OpReceipt {
        op_id: journal.op_id.clone(),
        doc_id: journal.doc_id.clone(),
        kind: journal.kind.clone(),
        expected_sha256: journal.expected_sha256.clone(),
        payload_sha256: final_sha256.to_string(),
        raw_body_sha256: journal.raw_body_sha256.clone(),
        op: journal.op.clone(),
        rewritten_docs: journal.rewritten_docs.clone(),
        trashed: is_delete.then_some(true),
        asset: Default::default(),
        duplicate: Default::default(),
        path: final_path.to_string_lossy().into_owned(),
        sha256: final_sha256.to_string(),
        committed_at: now.clone(),
    };
    record_receipt_atomic(lib_path, receipt)
        .map_err(|e| SidecarError::io(format!("record receipt {}: {e}", journal.op_id)))?;

    journal.state = JournalState::Committed;
    journal.payload_sha256 = final_sha256.to_string();
    journal.actual_path = Some(final_path.to_string_lossy().into_owned());
    journal.updated_at = now;
    save_journal_atomic(lib_path, journal)
        .map_err(|e| SidecarError::io(format!("update journal committed {}: {e}", journal.op_id)))?;

    let jpath = journal_path(lib_path, &journal.op_id);
    remove_file_durable(&jpath)
        .map_err(|e| SidecarError::io(format!("remove journal {}: {e}", jpath.display())))?;
    Ok(())
}

/// Finalize a journal entry once disk body & Quiet index are durable.
pub(crate) fn finalize_committed(
    _store: &mut Store,
    lib_path: &Path,
    journal: &mut OpJournal,
    final_path: &Path,
    final_sha256: &str,
) -> Result<(), SidecarError> {
    finalize_committed_no_store(lib_path, journal, final_path, final_sha256)
}

fn check_replay_receipt(
    lib_path: &Path,
    op_id: &str,
    doc_id: &str,
    expected_lower: Option<&str>,
    req_body: Option<&str>,
    req_title: Option<&str>,
    req_planned_sha: Option<&str>,
) -> Result<Option<OkResponse>, SidecarError> {
    let receipts = load_receipts(lib_path)
        .map_err(|e| SidecarError::io(format!("load op receipts: {e}")))?;
    let Some(receipt) = receipts.ops.get(op_id) else {
        return Ok(None);
    };

    if receipt.doc_id != doc_id {
        return Err(SidecarError::conflict_modified(format!(
            "op_id {op_id:?} was already committed for doc_id {:?}, cannot reuse for {doc_id:?}",
            receipt.doc_id
        ))
        .with_op_id(op_id));
    }

    let receipt_expected_lower = receipt
        .expected_sha256
        .as_deref()
        .map(str::to_ascii_lowercase);
    if receipt_expected_lower.as_deref() != expected_lower {
        return Err(SidecarError::conflict_modified(format!(
            "op_id {op_id:?} was already committed with different expected_sha256"
        ))
        .with_op_id(op_id));
    }

    let req_raw_body_sha = req_body.map(|b| sha256_hex(b.as_bytes()));
    let computed_planned_sha = req_planned_sha.map(str::to_string).or_else(|| {
        let body_text = req_body?;
        let receipt_path = PathBuf::from(&receipt.path);
        let kind = ReqKind::parse(Some(&receipt.kind)).unwrap_or(ReqKind::Md);
        let title = req_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                receipt_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| doc_id.to_string());
        Some(compute_planned_sha256(
            lib_path,
            &receipt_path,
            kind,
            &title,
            body_text,
            None,
        ))
    });

    let payload_matches = match (req_raw_body_sha.as_deref(), computed_planned_sha.as_deref()) {
        (Some(raw), Some(planned)) => {
            receipt.raw_body_sha256.as_deref() == Some(raw)
                || receipt.payload_sha256.eq_ignore_ascii_case(planned)
                || receipt.payload_sha256.eq_ignore_ascii_case(raw)
        }
        (Some(raw), None) => {
            receipt.raw_body_sha256.as_deref() == Some(raw)
                || receipt.payload_sha256.eq_ignore_ascii_case(raw)
        }
        (None, Some(planned)) => receipt.payload_sha256.eq_ignore_ascii_case(planned),
        (None, None) => true,
    };

    if !payload_matches {
        return Err(SidecarError::conflict_modified(format!(
            "op_id {op_id:?} was already committed with a different payload"
        ))
        .with_op_id(op_id));
    }

    Ok(Some(OkResponse {
        ok: true,
        id: receipt.doc_id.clone(),
        path: receipt.path.clone(),
        rel: None,
        sha256: receipt.sha256.clone(),
        op_id: Some(op_id.to_string()),
        replayed: Some(true),
        recovered: None,
        title: None,
        kind: None,
        body: None,
        rewritten_docs: receipt.rewritten_docs.clone(),
        trashed: receipt.trashed,
        asset: receipt.asset.clone(),
        duplicate: Default::default(),
        import: Default::default(),
    }))
}

fn find_existing_target_for_journal(
    store: &Store,
    lib_path: &Path,
    journal: &OpJournal,
) -> Result<Option<(Option<String>, PathBuf)>, SidecarError> {
    if let Some(actual) = journal.actual_path.as_deref().filter(|s| !s.is_empty()) {
        let p = resolve_journal_path(lib_path, actual);
        if p.is_file() {
            let qid = journal
                .quiet_id
                .clone()
                .or_else(|| find_quiet_id_by_path(store, &p));
            return Ok(Some((qid, p)));
        }
    }

    if let Some((qid, p)) = resolve_doc(store, lib_path, &journal.doc_id)? {
        if p.is_file() {
            return Ok(Some((Some(qid), p)));
        }
    }

    if !journal.planned_path.trim().is_empty() {
        let p = resolve_journal_path(lib_path, &journal.planned_path);
        if p.is_file() {
            let qid = journal
                .quiet_id
                .clone()
                .or_else(|| find_quiet_id_by_path(store, &p));
            return Ok(Some((qid, p)));
        }
    }

    if let Some(source) = journal.source_path.as_deref().filter(|s| !s.is_empty()) {
        let p = resolve_journal_path(lib_path, source);
        if p.is_file() {
            let qid = journal
                .quiet_id
                .clone()
                .or_else(|| find_quiet_id_by_path(store, &p));
            return Ok(Some((qid, p)));
        }
    }

    Ok(None)
}

fn recover_single_op(
    store: &mut Store,
    lib_path: &Path,
    mut journal: OpJournal,
    body_override: Option<&str>,
    title_override: Option<&str>,
) -> RecoveryItem {
    if duplicate::is_duplicate_journal(&journal) {
        return duplicate::recover_duplicate_op(store, lib_path, journal);
    }
    if asset::is_asset_journal(&journal) {
        return asset::recover_import_asset_op(store, lib_path, journal);
    }
    if tree::is_tree_journal(&journal) {
        return tree::recover_tree_op(store, lib_path, journal);
    }

    let initial_state = journal.state;
    let op_id = journal.op_id.clone();
    let doc_id = journal.doc_id.clone();

    match journal.state {
        JournalState::Copying => duplicate::recover_duplicate_op(store, lib_path, journal),
        JournalState::FilesMoved | JournalState::LinksRewritten => {
            tree::recover_tree_op(store, lib_path, journal)
        }
        JournalState::AssetCopied | JournalState::ReferenceWritten => {
            asset::recover_import_asset_op(store, lib_path, journal)
        }
        JournalState::Committed => {
            let target_path = journal
                .actual_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|p| resolve_journal_path(lib_path, p))
                .unwrap_or_else(|| resolve_journal_path(lib_path, &journal.planned_path));

            let final_sha = journal.payload_sha256.to_ascii_lowercase();
            let res = store
                .batch(|_| -> Result<(), SidecarError> {
                    let receipts = load_receipts(lib_path)
                        .map_err(|e| SidecarError::io(format!("load receipts: {e}")))?;
                    if !receipts.ops.contains_key(&op_id) {
                        let receipt = OpReceipt {
                            op_id: op_id.clone(),
                            doc_id: doc_id.clone(),
                            kind: journal.kind.clone(),
                            expected_sha256: journal.expected_sha256.clone(),
                            payload_sha256: final_sha.clone(),
                            raw_body_sha256: journal.raw_body_sha256.clone(),
                            op: journal.op.clone(),
                            rewritten_docs: journal.rewritten_docs.clone(),
                            trashed: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            path: target_path.to_string_lossy().into_owned(),
                            sha256: final_sha.clone(),
                            committed_at: now_iso8601_utc(),
                        };
                        record_receipt_atomic(lib_path, receipt)
                            .map_err(|e| SidecarError::io(format!("record receipt: {e}")))?;
                    }
                    let jpath = journal_path(lib_path, &op_id);
                    remove_file_durable(&jpath)
                        .map_err(|e| SidecarError::io(format!("remove committed journal: {e}")))?;
                    Ok(())
                })
                .map_err(|e| SidecarError::from_store_error(e, "cleanup committed journal"));

            match res {
                Ok(Ok(())) => RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "cleaned_committed",
                    path: Some(target_path.to_string_lossy().into_owned()),
                    sha256: Some(final_sha),
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: None,
                    message: None,
                },
                Ok(Err(e)) | Err(e) => RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "conflict",
                    path: Some(target_path.to_string_lossy().into_owned()),
                    sha256: None,
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: Some(e.code),
                    message: Some(e.message),
                },
            }
        }

        JournalState::BodyCommitted => {
            let found = match find_existing_target_for_journal(store, lib_path, &journal) {
                Ok(f) => f,
                Err(e) => {
                    return RecoveryItem {
                        op_id,
                        doc_id,
                        initial_state: Some(initial_state),
                        action: "conflict",
                        path: None,
                        sha256: None,
                        rewritten_docs: None,
                        asset: Default::default(),
                        duplicate: Default::default(),
                        code: Some(e.code),
                        message: Some(e.message),
                    };
                }
            };

            let Some((hint_qid, file_path)) = found else {
                return RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "conflict",
                    path: Some(journal.planned_path.clone()),
                    sha256: None,
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: Some("CONFLICT_MODIFIED"),
                    message: Some(format!(
                        "body_committed journal target missing on disk ({}); journal preserved",
                        journal.planned_path
                    )),
                };
            };

            let disk_bytes = match fs::read(&file_path) {
                Ok(b) => b,
                Err(e) => {
                    let se = SidecarError::from_io(e, &format!("read {}", file_path.display()));
                    return RecoveryItem {
                        op_id,
                        doc_id,
                        initial_state: Some(initial_state),
                        action: "conflict",
                        path: Some(file_path.to_string_lossy().into_owned()),
                        sha256: None,
                        rewritten_docs: None,
                        asset: Default::default(),
                        duplicate: Default::default(),
                        code: Some(se.code),
                        message: Some(se.message),
                    };
                }
            };

            let disk_sha = sha256_hex(&disk_bytes);
            let expected_payload = journal.payload_sha256.to_ascii_lowercase();

            if disk_sha != expected_payload {
                return RecoveryItem {
                    op_id,
                    doc_id: doc_id.clone(),
                    initial_state: Some(initial_state),
                    action: "conflict",
                    path: Some(file_path.to_string_lossy().into_owned()),
                    sha256: Some(disk_sha.clone()),
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: Some("CONFLICT_MODIFIED"),
                    message: Some(format!(
                        "body_committed sha256 mismatch for {doc_id:?}: disk {disk_sha} != payload_sha256 {expected_payload}; journal preserved and file untouched"
                    )),
                };
            }

            // Disk content matches payload_sha256: write already succeeded!
            // Do NOT touch/rewrite the document file (preserves mtime & inode).
            if let Err(e) =
                ensure_id_map_entry(store, lib_path, &doc_id, &file_path, hint_qid.as_deref())
            {
                return RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "conflict",
                    path: Some(file_path.to_string_lossy().into_owned()),
                    sha256: Some(disk_sha),
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: Some(e.code),
                    message: Some(e.message),
                };
            }

            match finalize_committed(store, lib_path, &mut journal, &file_path, &disk_sha) {
                Ok(()) => RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "finalized_body_committed",
                    path: Some(file_path.to_string_lossy().into_owned()),
                    sha256: Some(disk_sha),
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: None,
                    message: Some(
                        "disk sha256 matched payload_sha256; marked committed and cleaned journal without rewriting file"
                            .to_string(),
                    ),
                },
                Err(e) => RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "conflict",
                    path: Some(file_path.to_string_lossy().into_owned()),
                    sha256: Some(disk_sha),
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: Some(e.code),
                    message: Some(e.message),
                },
            }
        }

        JournalState::Preparing => {
            let expected_baseline = journal
                .expected_sha256
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase);
            let payload_sha_lower = journal.payload_sha256.to_ascii_lowercase();

            match expected_baseline {
                None => {
                    // Exclusive CREATE op in `preparing` state.
                    let found = match find_existing_target_for_journal(store, lib_path, &journal) {
                        Ok(f) => f,
                        Err(e) => {
                            return RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: None,
                                sha256: None,
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some(e.code),
                                message: Some(e.message),
                            };
                        }
                    };

                    if let Some((hint_qid, existing_path)) = found {
                        // File already exists on disk. Did our write actually finish right before crash?
                        let disk_bytes = match fs::read(&existing_path) {
                            Ok(b) => b,
                            Err(e) => {
                                let se = SidecarError::from_io(
                                    e,
                                    &format!("read {}", existing_path.display()),
                                );
                                return RecoveryItem {
                                    op_id,
                                    doc_id,
                                    initial_state: Some(initial_state),
                                    action: "conflict",
                                    path: Some(existing_path.to_string_lossy().into_owned()),
                                    sha256: None,
                                    rewritten_docs: None,
                                    asset: Default::default(),
                                    duplicate: Default::default(),
                                    code: Some(se.code),
                                    message: Some(se.message),
                                };
                            }
                        };
                        let disk_sha = sha256_hex(&disk_bytes);
                        if !payload_sha_lower.is_empty() && disk_sha == payload_sha_lower {
                            let _ = ensure_id_map_entry(
                                store,
                                lib_path,
                                &doc_id,
                                &existing_path,
                                hint_qid.as_deref(),
                            );
                            return match finalize_committed(
                                store,
                                lib_path,
                                &mut journal,
                                &existing_path,
                                &disk_sha,
                            ) {
                                Ok(()) => RecoveryItem {
                                    op_id,
                                    doc_id,
                                    initial_state: Some(initial_state),
                                    action: "adopted_preparing",
                                    path: Some(existing_path.to_string_lossy().into_owned()),
                                    sha256: Some(disk_sha),
                                    rewritten_docs: None,
                                    asset: Default::default(),
                                    duplicate: Default::default(),
                                    code: None,
                                    message: Some(
                                        "preparing create already landed with matching payload_sha256; finalized without rewriting"
                                            .to_string(),
                                    ),
                                },
                                Err(e) => RecoveryItem {
                                    op_id,
                                    doc_id,
                                    initial_state: Some(initial_state),
                                    action: "conflict",
                                    path: Some(existing_path.to_string_lossy().into_owned()),
                                    sha256: Some(disk_sha),
                                    rewritten_docs: None,
                                    asset: Default::default(),
                                    duplicate: Default::default(),
                                    code: Some(e.code),
                                    message: Some(e.message),
                                },
                            };
                        } else {
                            return RecoveryItem {
                                op_id,
                                doc_id: doc_id.clone(),
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: Some(existing_path.to_string_lossy().into_owned()),
                                sha256: Some(disk_sha.clone()),
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some("CONFLICT_MODIFIED"),
                                message: Some(format!(
                                    "preparing create conflict for {doc_id:?}: file already exists with sha256 {disk_sha} != payload_sha256 {payload_sha_lower}; journal preserved and file untouched"
                                )),
                            };
                        }
                    }

                    // File does NOT exist on disk -> previous attempt hadn't written the body yet.
                    let effective_body = body_override
                        .map(str::to_string)
                        .or_else(|| journal.body.clone());
                    let Some(body_text) = effective_body else {
                        // Minimal preparing journal without embedded body: no file side effect happened,
                        // so do not create/destroy any files; clean up the unstarted journal safely.
                        let jpath = journal_path(lib_path, &op_id);
                        return match remove_file_durable(&jpath) {
                            Ok(()) => RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "aborted_preparing_no_payload",
                                path: Some(journal.planned_path.clone()),
                                sha256: None,
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: None,
                                message: Some(
                                    "preparing create had no body payload and target file was never created; cleaned journal without touching disk files"
                                        .to_string(),
                                ),
                            },
                            Err(e) => RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: Some(journal.planned_path.clone()),
                                sha256: None,
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some("IO_ERROR"),
                                message: Some(format!("remove unstarted preparing journal: {e}")),
                            },
                        };
                    };

                    // Redo create safely!
                    let kind = match ReqKind::parse(Some(&journal.kind)) {
                        Ok(k) => k,
                        Err(e) => {
                            return RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: None,
                                sha256: None,
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some(e.code),
                                message: Some(e.message),
                            };
                        }
                    };
                    let planned_pb = resolve_journal_path(lib_path, &journal.planned_path);
                    let title = title_override
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| {
                            journal
                                .title
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .or_else(|| {
                            planned_pb
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| doc_id.clone());

                    let redo_parent = journal.target_parent.clone();
                    let redo_res = store
                        .batch(|store| -> Result<(PathBuf, String), SidecarError> {
                            // Double check under lock that target path is still absent.
                            let target_name = format!("{}.{}", file_name_for(&title), kind.ext());
                            let target_path = match redo_parent
                                .as_deref()
                                .and_then(|p| store.folder_dir(Some(p)))
                            {
                                Some(dir) => dir.join(&target_name),
                                None => lib_path.join(&target_name),
                            };
                            if target_path.symlink_metadata().is_ok() {
                                return Err(SidecarError::conflict_exists(format!(
                                    "target file appeared concurrently before redo: {}",
                                    target_path.display()
                                )));
                            }

                            let (quiet_id, actual_path) = create_doc_in_batch(
                                store,
                                lib_path,
                                kind,
                                &title,
                                &body_text,
                                redo_parent.as_deref(),
                                &target_path,
                            )?;

                            let mut map = load_id_map(lib_path)?;
                            map.version = 1;
                            map.docs.insert(
                                doc_id.clone(),
                                IdEntry {
                                    quiet_id: quiet_id.clone(),
                                    rel: rel_of(lib_path, &actual_path),
                                },
                            );
                            save_id_map_atomic(lib_path, &map)?;

                            let expected_create_sha = compute_planned_sha256(
                                lib_path,
                                &actual_path,
                                kind,
                                &title,
                                &body_text,
                                None,
                            );
                            let actual_sha = verify_disk_readback(
                                "recover_create",
                                &op_id,
                                &doc_id,
                                &actual_path,
                                &expected_create_sha,
                            )?;

                            journal.state = JournalState::BodyCommitted;
                            journal.payload_sha256 = actual_sha.clone();
                            journal.actual_path =
                                Some(actual_path.to_string_lossy().into_owned());
                            journal.quiet_id = Some(quiet_id);
                            journal.updated_at = now_iso8601_utc();
                            save_journal_atomic(lib_path, &journal).map_err(|e| {
                                SidecarError::io(format!("update journal body_committed: {e}"))
                            })?;

                            Ok((actual_path, actual_sha))
                        })
                        .map_err(|e| SidecarError::from_store_error(e, "redo create batch"));

                    match redo_res {
                        Ok(Ok((actual_path, actual_sha))) => {
                            match finalize_committed(
                                store,
                                lib_path,
                                &mut journal,
                                &actual_path,
                                &actual_sha,
                            ) {
                                Ok(()) => RecoveryItem {
                                    op_id,
                                    doc_id,
                                    initial_state: Some(initial_state),
                                    action: "redone_preparing",
                                    path: Some(actual_path.to_string_lossy().into_owned()),
                                    sha256: Some(actual_sha),
                                    rewritten_docs: None,
                                    asset: Default::default(),
                                    duplicate: Default::default(),
                                    code: None,
                                    message: Some(
                                        "preparing create safely redone and committed".to_string(),
                                    ),
                                },
                                Err(e) => RecoveryItem {
                                    op_id,
                                    doc_id,
                                    initial_state: Some(initial_state),
                                    action: "conflict",
                                    path: Some(actual_path.to_string_lossy().into_owned()),
                                    sha256: Some(actual_sha),
                                    rewritten_docs: None,
                                    asset: Default::default(),
                                    duplicate: Default::default(),
                                    code: Some(e.code),
                                    message: Some(e.message),
                                },
                            }
                        }
                        Ok(Err(e)) | Err(e) => RecoveryItem {
                            op_id,
                            doc_id,
                            initial_state: Some(initial_state),
                            action: "conflict",
                            path: Some(journal.planned_path.clone()),
                            sha256: None,
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: Some(e.code),
                            message: Some(e.message),
                        },
                    }
                }

                Some(expected_sha) => {
                    // CAS SAVE op in `preparing` state.
                    let found = match find_existing_target_for_journal(store, lib_path, &journal) {
                        Ok(f) => f,
                        Err(e) => {
                            return RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: None,
                                sha256: None,
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some(e.code),
                                message: Some(e.message),
                            };
                        }
                    };

                    let Some((hint_qid, file_path)) = found else {
                        return RecoveryItem {
                            op_id,
                            doc_id: doc_id.clone(),
                            initial_state: Some(initial_state),
                            action: "conflict",
                            path: Some(journal.planned_path.clone()),
                            sha256: None,
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: Some("NOT_FOUND"),
                            message: Some(format!(
                                "preparing save target missing on disk for {doc_id:?}; journal preserved"
                            )),
                        };
                    };

                    let disk_bytes = match fs::read(&file_path) {
                        Ok(b) => b,
                        Err(e) => {
                            let se =
                                SidecarError::from_io(e, &format!("read {}", file_path.display()));
                            return RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: Some(file_path.to_string_lossy().into_owned()),
                                sha256: None,
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some(se.code),
                                message: Some(se.message),
                            };
                        }
                    };
                    let disk_sha = sha256_hex(&disk_bytes);

                    // 1) Did the body actually land with payload_sha256 before crash?
                    if !payload_sha_lower.is_empty() && disk_sha == payload_sha_lower {
                        let _ = ensure_id_map_entry(
                            store,
                            lib_path,
                            &doc_id,
                            &file_path,
                            hint_qid.as_deref(),
                        );
                        return match finalize_committed(
                            store,
                            lib_path,
                            &mut journal,
                            &file_path,
                            &disk_sha,
                        ) {
                            Ok(()) => RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "adopted_preparing",
                                path: Some(file_path.to_string_lossy().into_owned()),
                                sha256: Some(disk_sha),
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: None,
                                message: Some(
                                    "preparing save already landed with matching payload_sha256; finalized without rewriting"
                                        .to_string(),
                                ),
                            },
                            Err(e) => RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: Some(file_path.to_string_lossy().into_owned()),
                                sha256: Some(disk_sha),
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some(e.code),
                                message: Some(e.message),
                            },
                        };
                    }

                    // 2) Is disk still at original baseline `expected_sha`?
                    if disk_sha != expected_sha {
                        return RecoveryItem {
                            op_id,
                            doc_id: doc_id.clone(),
                            initial_state: Some(initial_state),
                            action: "conflict",
                            path: Some(file_path.to_string_lossy().into_owned()),
                            sha256: Some(disk_sha.clone()),
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: Some("CONFLICT_MODIFIED"),
                            message: Some(format!(
                                "preparing save conflict for {doc_id:?}: disk sha256 {disk_sha} matches neither expected_sha256 {expected_sha} nor payload_sha256 {payload_sha_lower}; journal preserved and file untouched"
                            )),
                        };
                    }

                    let effective_body = body_override
                        .map(str::to_string)
                        .or_else(|| journal.body.clone());
                    let Some(body_text) = effective_body else {
                        let jpath = journal_path(lib_path, &op_id);
                        return match remove_file_durable(&jpath) {
                            Ok(()) => RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "aborted_preparing_no_payload",
                                path: Some(file_path.to_string_lossy().into_owned()),
                                sha256: Some(disk_sha),
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: None,
                                message: Some(
                                    "preparing save had no body payload and baseline is intact; cleaned journal without touching file"
                                        .to_string(),
                                ),
                            },
                            Err(e) => RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "conflict",
                                path: Some(file_path.to_string_lossy().into_owned()),
                                sha256: Some(disk_sha),
                                rewritten_docs: None,
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: Some("IO_ERROR"),
                                message: Some(format!("remove unstarted preparing journal: {e}")),
                            },
                        };
                    };

                    let Some(quiet_id) =
                        hint_qid.or_else(|| find_quiet_id_by_path(store, &file_path))
                    else {
                        return RecoveryItem {
                            op_id,
                            doc_id,
                            initial_state: Some(initial_state),
                            action: "conflict",
                            path: Some(file_path.to_string_lossy().into_owned()),
                            sha256: Some(disk_sha),
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: Some("NOT_FOUND"),
                            message: Some(format!(
                                "cannot resolve quiet_id for {} during preparing save redo",
                                file_path.display()
                            )),
                        };
                    };

                    let redo_res = store
                        .batch(|store| -> Result<(PathBuf, String), SidecarError> {
                            let cur_bytes = fs::read(&file_path).map_err(|e| {
                                SidecarError::from_io(e, &format!("read {}", file_path.display()))
                            })?;
                            let cur_sha = sha256_hex(&cur_bytes);
                            if cur_sha != expected_sha {
                                return Err(SidecarError::conflict_modified(format!(
                                    "disk modified concurrently before redo: expected {expected_sha}, actual {cur_sha}"
                                )));
                            }

                            let kind = detect_doc_kind(store, &quiet_id, &file_path)?;
                            let req_title_opt = title_override
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    journal
                                        .title
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                });

                            let expected_redo_sha = match kind {
                                ReqKind::Md => {
                                    let file_stem = file_path
                                        .file_stem()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or_default()
                                        .to_string();
                                    let title_changed = req_title_opt
                                        .is_some_and(|t| file_name_for(t) != file_stem);

                                    if !title_changed {
                                        let effective_title = req_title_opt
                                            .map(str::to_string)
                                            .unwrap_or_else(|| file_stem.clone());
                                        let final_bytes = render_markdown_save_bytes(
                                            lib_path,
                                            &file_path,
                                            &effective_title,
                                            &body_text,
                                            &cur_bytes,
                                        );
                                        let exp = sha256_hex(&final_bytes);
                                        if final_bytes != cur_bytes {
                                            write_bytes_atomic(&file_path, &final_bytes).map_err(
                                                |e| {
                                                    SidecarError::io(format!(
                                                        "atomic write {}: {e}",
                                                        file_path.display()
                                                    ))
                                                },
                                            )?;
                                            snapshot_markdown_before_overwrite(
                                                lib_path,
                                                &quiet_id,
                                                &cur_bytes,
                                                fdl_core::time::now_ms(),
                                            );
                                        }
                                        exp
                                    } else {
                                        let existing_doc = store
                                            .load_for_edit(&quiet_id, false)
                                            .map_err(|e| {
                                                SidecarError::from_store_error(e, "load_for_edit")
                                            })?;

                                        let recheck_bytes = fs::read(&file_path).map_err(|e| {
                                            SidecarError::from_io(
                                                e,
                                                &format!("recheck {}", file_path.display()),
                                            )
                                        })?;
                                        if sha256_hex(&recheck_bytes) != expected_sha {
                                            return Err(SidecarError::conflict_modified(format!(
                                                "document {doc_id:?} was modified concurrently during redo"
                                            )));
                                        }

                                        let effective_title = req_title_opt
                                            .map(str::to_string)
                                            .unwrap_or_else(|| existing_doc.title.text.clone());

                                        let exp = sha256_hex(&render_markdown_save_bytes(
                                            lib_path,
                                            &file_path,
                                            &effective_title,
                                            &body_text,
                                            &recheck_bytes,
                                        ));
                                        let new_doc = markdown::parse_file(
                                            &body_text,
                                            &effective_title,
                                            None,
                                        );
                                        store.save(&quiet_id, &new_doc).map_err(|e| {
                                            SidecarError::from_store_error(e, "redo store.save")
                                        })?;
                                        exp
                                    }
                                }
                                ReqKind::Doc | ReqKind::Board => {
                                    let (final_bytes, effective_title, title_changed) =
                                        prepare_lossless_save_payload(
                                            kind,
                                            &file_path,
                                            &cur_bytes,
                                            &body_text,
                                            req_title_opt,
                                        )?;
                                    let exp = sha256_hex(&final_bytes);
                                    if final_bytes != cur_bytes {
                                        write_bytes_atomic(&file_path, &final_bytes).map_err(
                                            |e| {
                                                SidecarError::io(format!(
                                                    "atomic write {}: {e}",
                                                    file_path.display()
                                                ))
                                            },
                                        )?;
                                        let _ = store.list();
                                    }
                                    if title_changed && !effective_title.is_empty() {
                                        let _ = store.follow_name(&quiet_id, &effective_title);
                                    }
                                    exp
                                }
                            };

                            let updated_path = store.file_path(&quiet_id).ok_or_else(|| {
                                SidecarError::io(format!(
                                    "redone quiet_id {quiet_id:?} has no file_path"
                                ))
                            })?;

                            ensure_id_map_entry(
                                store,
                                lib_path,
                                &doc_id,
                                &updated_path,
                                Some(&quiet_id),
                            )?;

                            let actual_sha = verify_disk_readback(
                                "recover_save",
                                &op_id,
                                &doc_id,
                                &updated_path,
                                &expected_redo_sha,
                            )?;

                            journal.state = JournalState::BodyCommitted;
                            journal.payload_sha256 = actual_sha.clone();
                            journal.actual_path =
                                Some(updated_path.to_string_lossy().into_owned());
                            journal.quiet_id = Some(quiet_id.clone());
                            journal.updated_at = now_iso8601_utc();
                            save_journal_atomic(lib_path, &journal).map_err(|e| {
                                SidecarError::io(format!("update journal body_committed: {e}"))
                            })?;

                            Ok((updated_path, actual_sha))
                        })
                        .map_err(|e| SidecarError::from_store_error(e, "redo save batch"));

                    match redo_res {
                        Ok(Ok((updated_path, actual_sha))) => {
                            match finalize_committed(
                                store,
                                lib_path,
                                &mut journal,
                                &updated_path,
                                &actual_sha,
                            ) {
                                Ok(()) => RecoveryItem {
                                    op_id,
                                    doc_id,
                                    initial_state: Some(initial_state),
                                    action: "redone_preparing",
                                    path: Some(updated_path.to_string_lossy().into_owned()),
                                    sha256: Some(actual_sha),
                                    rewritten_docs: None,
                                    asset: Default::default(),
                                    duplicate: Default::default(),
                                    code: None,
                                    message: Some(
                                        "preparing save safely redone with original baseline and committed"
                                            .to_string(),
                                    ),
                                },
                                Err(e) => RecoveryItem {
                                    op_id,
                                    doc_id,
                                    initial_state: Some(initial_state),
                                    action: "conflict",
                                    path: Some(updated_path.to_string_lossy().into_owned()),
                                    sha256: Some(actual_sha),
                                    rewritten_docs: None,
                                    asset: Default::default(),
                                    duplicate: Default::default(),
                                    code: Some(e.code),
                                    message: Some(e.message),
                                },
                            }
                        }
                        Ok(Err(e)) | Err(e) => RecoveryItem {
                            op_id,
                            doc_id,
                            initial_state: Some(initial_state),
                            action: "conflict",
                            path: Some(file_path.to_string_lossy().into_owned()),
                            sha256: Some(disk_sha),
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: Some(e.code),
                            message: Some(e.message),
                        },
                    }
                }
            }
        }
    }
}

fn recover_library(lib_path: &Path, event_tag: Option<&'static str>) -> RecoveryReport {
    let lib_str = lib_path.to_string_lossy().into_owned();
    // Always sweep leftover `.sidecar.tmp` / `.tmp` artifacts before inspecting journals,
    // even if a crash happened before any journal was renamed into `host-ops/`.
    let _ = cleanup_stale_tmp_files(lib_path);

    let ops_dir = host_ops_dir(lib_path);
    if !ops_dir.is_dir() {
        return RecoveryReport {
            ok: true,
            request_id: None,
            event: event_tag,
            library: lib_str,
            scanned: 0,
            recovered: 0,
            conflicts: 0,
            code: None,
            items: Vec::new(),
        };
    }

    let files = match list_journal_files(lib_path) {
        Ok(f) => f,
        Err(e) => {
            return RecoveryReport {
                ok: false,
                request_id: None,
                event: event_tag,
                library: lib_str,
                scanned: 0,
                recovered: 0,
                conflicts: 1,
                code: Some("IO_ERROR"),
                items: vec![RecoveryItem {
                    op_id: String::new(),
                    doc_id: String::new(),
                    initial_state: None,
                    action: "conflict",
                    path: Some(ops_dir.to_string_lossy().into_owned()),
                    sha256: None,
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: Some("IO_ERROR"),
                    message: Some(format!("failed to scan {}: {e}", ops_dir.display())),
                }],
            };
        }
    };

    if files.is_empty() {
        return RecoveryReport {
            ok: true,
            request_id: None,
            event: event_tag,
            library: lib_str,
            scanned: 0,
            recovered: 0,
            conflicts: 0,
            code: None,
            items: Vec::new(),
        };
    }

    let mut store = match Store::open_for_tools(lib_path.to_path_buf()) {
        Ok(s) => s,
        Err(e) => {
            let se = SidecarError::from_store_error(e, "open library for recovery");
            return RecoveryReport {
                ok: false,
                request_id: None,
                event: event_tag,
                library: lib_str.clone(),
                scanned: files.len(),
                recovered: 0,
                conflicts: files.len(),
                code: Some(se.code),
                items: vec![RecoveryItem {
                    op_id: String::new(),
                    doc_id: String::new(),
                    initial_state: None,
                    action: "conflict",
                    path: Some(lib_str),
                    sha256: None,
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: Some(se.code),
                    message: Some(se.message),
                }],
            };
        }
    };

    // Parse all journals so we can sort deterministically by (started_at, op_id).
    let mut parsed: Vec<(String, String, PathBuf, Option<OpJournal>, Option<String>)> = Vec::new();
    for path in files {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        match load_journal(&path) {
            Ok(Some(j)) => {
                parsed.push((j.started_at.clone(), j.op_id.clone(), path, Some(j), None));
            }
            Ok(None) => {}
            Err(e) => {
                parsed.push((String::new(), stem, path, None, Some(e.to_string())));
            }
        }
    }
    parsed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let scanned = parsed.len();
    let mut items = Vec::with_capacity(scanned);
    let mut recovered = 0usize;
    let mut conflicts = 0usize;

    for (_, stem_op_id, path, journal_opt, parse_err) in parsed {
        let item = match journal_opt {
            Some(j) => recover_single_op(&mut store, lib_path, j, None, None),
            None => RecoveryItem {
                op_id: stem_op_id,
                doc_id: String::new(),
                initial_state: None,
                action: "conflict",
                path: Some(path.to_string_lossy().into_owned()),
                sha256: None,
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
                code: Some("IO_ERROR"),
                message: parse_err,
            },
        };
        if item.action == "conflict" {
            conflicts += 1;
        } else {
            recovered += 1;
        }
        items.push(item);
    }

    let ok = conflicts == 0;
    let code = if ok {
        None
    } else {
        items
            .iter()
            .find(|i| i.action == "conflict")
            .and_then(|i| i.code)
            .or(Some("CONFLICT_MODIFIED"))
    };

    RecoveryReport {
        ok,
        request_id: None,
        event: event_tag,
        library: lib_str,
        scanned,
        recovered,
        conflicts,
        code,
        items,
    }
}

pub(crate) fn recovery_item_to_response(item: RecoveryItem) -> Result<OkResponse, SidecarError> {
    if item.action == "conflict" {
        let code = item.code.unwrap_or("CONFLICT_MODIFIED");
        let msg = item
            .message
            .unwrap_or_else(|| format!("recovery conflict for op_id {:?}", item.op_id));
        return Err(SidecarError {
            code,
            message: msg,
            op_id: Some(item.op_id),
        });
    }
    Ok(OkResponse {
        ok: true,
        id: item
            .duplicate
            .result_root_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or(item.doc_id),
        path: item.path.unwrap_or_default(),
        rel: None,
        sha256: item.sha256.unwrap_or_default(),
        op_id: Some(item.op_id),
        replayed: Some(true),
        recovered: Some(true),
        title: None,
        kind: None,
        body: None,
        rewritten_docs: item.rewritten_docs,
        trashed: None,
        asset: item.asset,
        duplicate: item.duplicate,
        import: Default::default(),
    })
}

/// Check whether `op_id` already has an active journal on disk or a committed receipt.
/// Returns `Ok(Some(OkResponse))` if replay/recovery completed idempotently,
/// `Err(SidecarError)` on conflict/mismatch, or `Ok(None)` if this is a brand-new op.
fn check_idempotent_or_recover_active(
    lib_path: &Path,
    op_id: &str,
    doc_id: &str,
    expected_lower: Option<&str>,
    body: Option<&str>,
    title: Option<&str>,
    planned_sha: Option<&str>,
) -> Result<Option<OkResponse>, SidecarError> {
    // 1. Check active journal `<library>/.quiet/host-ops/<op_id>.json` first.
    let jpath = journal_path(lib_path, op_id);
    if let Some(existing_journal) = load_journal(&jpath)
        .map_err(|e| SidecarError::io(format!("load journal {}: {e}", jpath.display())).with_op_id(op_id))?
    {
        if existing_journal.doc_id != doc_id {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} already exists in journal for doc_id {:?}, cannot reuse for {doc_id:?}",
                existing_journal.doc_id
            ))
            .with_op_id(op_id));
        }
        // Gate 1: freeze the original baseline in the journal — never allow a replay to swap in a
        // freshly re-read baseline SHA-256.
        if let (Some(orig_exp), Some(req_exp)) = (
            existing_journal
                .expected_sha256
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            expected_lower,
        ) {
            if !orig_exp.eq_ignore_ascii_case(req_exp) {
                return Err(SidecarError::conflict_modified(format!(
                    "op_id {op_id:?} already has active journal frozen at original expected_sha256 {orig_exp}, refusing re-baselined expected_sha256 {req_exp}"
                ))
                .with_op_id(op_id));
            }
        }
        let mut store = Store::open_for_tools(lib_path.to_path_buf())
            .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(op_id))?;
        let item = recover_single_op(&mut store, lib_path, existing_journal, body, title);
        return recovery_item_to_response(item).map(Some);
    }

    // 2. Check committed receipts in `.quiet/sidecar-op-receipts.json`.
    check_replay_receipt(
        lib_path,
        op_id,
        doc_id,
        expected_lower,
        body,
        title,
        planned_sha,
    )
}

fn handle_create(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_path = PathBuf::from(req.library.trim());
    let id = req.id.trim();
    if id.is_empty() {
        return Err(SidecarError::invalid("`id` must not be empty"));
    }
    if req.library.trim().is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SidecarError::invalid("`title` is required for create").with_op_id(&op_id))?;
    if tree::is_sqlite_name(id) || tree::is_sqlite_name(title) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to create SQLite table or companion file ({id:?}, {title:?})"
        ))
        .with_op_id(&op_id));
    }
    let kind = ReqKind::parse(req.kind.as_deref()).map_err(|e| e.with_op_id(&op_id))?;
    let body = req.body.as_deref().unwrap_or("");
    validate_create_body(kind, body).map_err(|e| e.with_op_id(&op_id))?;
    let raw_body_sha = sha256_hex(body.as_bytes());

    let target_name = format!("{}.{}", file_name_for(title), kind.ext());
    let root_planned_path = lib_path.join(&target_name);
    let root_planned_sha256 =
        compute_planned_sha256(&lib_path, &root_planned_path, kind, title, body, None);

    // Idempotency check BEFORE opening/mutating anything.
    if let Some(replayed) = check_idempotent_or_recover_active(
        &lib_path,
        &op_id,
        id,
        None,
        Some(body),
        Some(title),
        Some(&root_planned_sha256),
    )? {
        return Ok(replayed);
    }

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    let (created_path, actual_sha256, mut journal) = store
        .batch(|store| -> Result<(PathBuf, String, OpJournal), SidecarError> {
            // Re-check idempotency under cross-process batch lock.
            if let Some(_) = load_receipts(&lib_path)
                .map_err(|e| SidecarError::io(format!("load receipts: {e}")))?
                .ops
                .get(&op_id)
            {
                // Handled right after batch or by caller; abort duplicate write safely.
                return Err(SidecarError::conflict_exists(format!(
                    "concurrent duplicate op_id {op_id:?} already committed"
                )));
            }

            let parent_entry = match req.parent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => Some(tree::resolve_folder(store, &lib_path, p)?.ok_or_else(|| {
                    SidecarError::not_found(format!("parent folder {p:?} not found"))
                })?),
                None => None,
            };

            let planned_rel = tree::join_rel(
                parent_entry.as_ref().map(|e| e.rel.as_str()).unwrap_or(""),
                &target_name,
            );
            let planned_path = lib_path.join(&planned_rel);
            let planned_sha256 =
                compute_planned_sha256(&lib_path, &planned_path, kind, title, body, None);

            // 1. Exclusive check on caller `id`: if mapped and file exists, CONFLICT_EXISTS.
            if let Some((_, existing_path)) = resolve_doc(store, &lib_path, id)? {
                if existing_path.symlink_metadata().is_ok() {
                    return Err(SidecarError::conflict_exists(format!(
                        "document id {id:?} already exists at {}",
                        existing_path.display()
                    )));
                }
            }

            // 2. Exclusive check on target file path: prevent fdl_core::Store::free_name from
            //    silently numbering `title (2).md` when the file already exists on disk.
            if planned_path.symlink_metadata().is_ok() {
                return Err(SidecarError::conflict_exists(format!(
                    "target file already exists: {}",
                    planned_path.display()
                )));
            }

            // 3. Write-Ahead Op Journal: atomically write `preparing` BEFORE touching any doc file.
            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.clone(),
                doc_id: id.to_string(),
                kind: kind.as_str().to_string(),
                expected_sha256: None,
                payload_sha256: planned_sha256.clone(),
                planned_path: planned_path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("create".to_string()),
                title: Some(title.to_string()),
                body: Some(body.to_string()),
                raw_body_sha256: Some(raw_body_sha.clone()),
                source_path: None,
                source_rel: None,
                planned_rel: Some(planned_rel),
                target_parent: parent_entry.as_ref().map(|e| e.quiet_id.clone()),
                actual_path: None,
                quiet_id: None,
                file_moves: None,
                dir_moves: None,
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
            };
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write preparing journal: {e}")))?;

            // 4. Write document atomically (lossless raw write for DocxXML / Board JSON).
            let parent_qid = parent_entry.as_ref().map(|e| e.quiet_id.as_str());
            let (quiet_id, actual_path) = match create_doc_in_batch(
                store,
                &lib_path,
                kind,
                title,
                body,
                parent_qid,
                &planned_path,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    if planned_path.symlink_metadata().is_err() {
                        let _ = remove_file_durable(&journal_path(&lib_path, &op_id));
                    }
                    return Err(err);
                }
            };

            // 5. Persist external `id` -> `quiet_id` mapping while holding Store's batch lock.
            let mut map = load_id_map(&lib_path)?;
            map.version = 1;
            map.docs.insert(
                id.to_string(),
                IdEntry {
                    quiet_id: quiet_id.clone(),
                    rel: rel_of(&lib_path, &actual_path),
                },
            );
            save_id_map_atomic(&lib_path, &map)?;

            maybe_test_hold_stage("after_write");

            // 6. Gate 2: independently read back disk bytes and verify SHA-256 matches planned digest
            //    before advancing journal -> `body_committed`.
            let actual_sha =
                verify_disk_readback("create", &op_id, id, &actual_path, &planned_sha256)?;

            journal.state = JournalState::BodyCommitted;
            journal.payload_sha256 = actual_sha.clone();
            journal.actual_path = Some(actual_path.to_string_lossy().into_owned());
            journal.quiet_id = Some(quiet_id);
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write body_committed journal: {e}")))?;

            Ok((actual_path, actual_sha, journal))
        })
        .map_err(|e| SidecarError::from_store_error(e, "batch commit").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    // 7. After `end_batch` flushed dirs & Quiet index: record receipt, mark `committed`, delete journal.
    finalize_committed(&mut store, &lib_path, &mut journal, &created_path, &actual_sha256)
        .map_err(|e| e.with_op_id(&op_id))?;

    let created_rel = rel_of(&lib_path, &created_path);
    Ok(OkResponse {
        ok: true,
        id: id.to_string(),
        path: created_path.to_string_lossy().into_owned(),
        rel: (!created_rel.is_empty()).then_some(created_rel),
        sha256: actual_sha256,
        op_id: Some(op_id),
        replayed: None,
        recovered: None,
        title: None,
        kind: None,
        body: None,
        rewritten_docs: None,
        trashed: None,
        asset: Default::default(),
        duplicate: Default::default(),
        import: Default::default(),
    })
}

/// Slow path for `save` when a title change requires renaming the file and rewriting cross-doc
/// links. Caller MUST hold `lib_locks.tree_rw.write()` (never called while holding `tree_rw.read()`).
fn handle_save_with_rename(
    req: &Request,
    lib_path: &Path,
    id: &str,
    op_id: &str,
    body: &str,
    expected_lower: &str,
    raw_body_sha: &str,
) -> Result<OkResponse, SidecarError> {
    if let Some(replayed) = check_idempotent_or_recover_active(
        lib_path,
        op_id,
        id,
        Some(expected_lower),
        Some(body),
        req.title.as_deref(),
        None,
    )? {
        return Ok(replayed);
    }

    let mut store = Store::open_for_tools(lib_path.to_path_buf())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(op_id))?;

    let (final_path, actual_sha256, mut journal) = store
        .batch(|store| -> Result<(PathBuf, String, OpJournal), SidecarError> {
            let resolved = match resolve_doc(store, lib_path, id)? {
                Some(pair) => Some(pair),
                None => {
                    let _ = store.list();
                    resolve_doc(store, lib_path, id)?
                }
            };
            let Some((quiet_id, file_path)) = resolved else {
                return Err(SidecarError::not_found(format!(
                    "document id {id:?} not found in {}",
                    lib_path.display()
                )));
            };

            let kind = detect_doc_kind(store, &quiet_id, &file_path)?;

            // 1. Read exact disk bytes under exclusive lock and re-verify CAS baseline.
            let disk_bytes = fs::read(&file_path)
                .map_err(|e| SidecarError::from_io(e, &format!("read {}", file_path.display())))?;
            let actual_disk_sha = sha256_hex(&disk_bytes);
            if actual_disk_sha != expected_lower {
                return Err(SidecarError::conflict_modified(format!(
                    "sha256 mismatch for {id:?}: expected {expected_lower}, actual {actual_disk_sha}"
                )));
            }

            // 2. Validate payload & compute planned path/sha256 BEFORE writing journal or touching disk.
            let (effective_title, title_changed, planned_sha256, lossless_bytes) = match kind {
                ReqKind::Md => {
                    let existing_doc = store
                        .load_for_edit(&quiet_id, false)
                        .map_err(|e| SidecarError::from_store_error(e, "load_for_edit"))?;

                    let recheck_bytes = fs::read(&file_path).map_err(|e| {
                        SidecarError::from_io(e, &format!("recheck {}", file_path.display()))
                    })?;
                    if sha256_hex(&recheck_bytes) != expected_lower {
                        return Err(SidecarError::conflict_modified(format!(
                            "document {id:?} was modified concurrently during save"
                        )));
                    }

                    let effective_title = req
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| existing_doc.title.text.clone());
                    let title_changed = effective_title != existing_doc.title.text;
                    let planned_bytes = render_markdown_save_bytes(
                        lib_path,
                        &file_path,
                        &effective_title,
                        body,
                        &recheck_bytes,
                    );
                    let planned_sha256 = sha256_hex(&planned_bytes);
                    (effective_title, title_changed, planned_sha256, None)
                }
                ReqKind::Doc | ReqKind::Board => {
                    let (final_bytes, effective_title, title_changed) =
                        prepare_lossless_save_payload(
                            kind,
                            &file_path,
                            &disk_bytes,
                            body,
                            req.title.as_deref(),
                        )?;
                    let planned_sha256 = sha256_hex(&final_bytes);
                    (
                        effective_title,
                        title_changed,
                        planned_sha256,
                        Some(final_bytes),
                    )
                }
            };

            let planned_path = if title_changed {
                let parent = file_path.parent().unwrap_or(lib_path);
                parent.join(format!("{}.{}", file_name_for(&effective_title), kind.ext()))
            } else {
                file_path.clone()
            };

            // 3. Write-Ahead Op Journal: atomically write `preparing` BEFORE touching any doc file.
            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.to_string(),
                doc_id: id.to_string(),
                kind: kind.as_str().to_string(),
                expected_sha256: Some(expected_lower.to_string()),
                payload_sha256: planned_sha256.clone(),
                planned_path: planned_path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("save".to_string()),
                title: Some(effective_title.clone()),
                body: Some(body.to_string()),
                raw_body_sha256: Some(raw_body_sha.to_string()),
                source_path: Some(file_path.to_string_lossy().into_owned()),
                source_rel: Some(rel_of(lib_path, &file_path)),
                planned_rel: Some(rel_of(lib_path, &planned_path)),
                target_parent: None,
                actual_path: None,
                quiet_id: Some(quiet_id.clone()),
                file_moves: None,
                dir_moves: None,
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
            };
            save_journal_atomic(lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write preparing journal: {e}")))?;

            maybe_test_hold_stage("preparing");

            // Gate 1: re-verify frozen baseline right before touching disk (protects delayed saves).
            let prewrite_bytes = fs::read(&file_path).map_err(|e| {
                SidecarError::from_io(e, &format!("recheck {}", file_path.display()))
            })?;
            let prewrite_sha = sha256_hex(&prewrite_bytes);
            if prewrite_sha != expected_lower {
                return Err(SidecarError::conflict_modified(format!(
                    "document {id:?} was modified before write: expected {expected_lower}, actual {prewrite_sha}; journal preserved"
                )));
            }

            // 4. Atomic write + title-following rename.
            let snapshot_ms = req.now_ms.unwrap_or_else(fdl_core::time::now_ms);
            match kind {
                ReqKind::Md => {
                    let new_doc = markdown::parse_file(body, &effective_title, None);
                    store
                        .save_at(&quiet_id, &new_doc, snapshot_ms)
                        .map_err(|e| SidecarError::from_store_error(e, "store.save"))?;
                }
                ReqKind::Doc | ReqKind::Board => {
                    let final_bytes = lossless_bytes.expect("lossless payload prepared");
                    if final_bytes != disk_bytes {
                        write_bytes_atomic(&file_path, &final_bytes).map_err(|e| {
                            SidecarError::io(format!("atomic write {}: {e}", file_path.display()))
                        })?;
                        let _ = store.list();
                    }
                    if title_changed && !effective_title.is_empty() {
                        store
                            .follow_name(&quiet_id, &effective_title)
                            .map_err(|e| SidecarError::from_store_error(e, "store.follow_name"))?;
                    }
                }
            }

            let updated_path = store
                .file_path(&quiet_id)
                .unwrap_or_else(|| file_path.clone());

            ensure_id_map_entry(store, lib_path, id, &updated_path, Some(&quiet_id))?;

            maybe_test_hold_stage("after_write");

            // 5. Gate 2: independently read back disk bytes and verify SHA-256 matches planned digest
            //    before advancing journal -> `body_committed`.
            let actual_sha =
                verify_disk_readback("save", op_id, id, &updated_path, &planned_sha256)?;

            journal.state = JournalState::BodyCommitted;
            journal.payload_sha256 = actual_sha.clone();
            journal.actual_path = Some(updated_path.to_string_lossy().into_owned());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write body_committed journal: {e}")))?;

            maybe_test_hold_stage("body_committed");

            Ok((updated_path, actual_sha, journal))
        })
        .map_err(|e| SidecarError::from_store_error(e, "batch commit").with_op_id(op_id))?
        .map_err(|e| e.with_op_id(op_id))?;

    finalize_committed(&mut store, lib_path, &mut journal, &final_path, &actual_sha256)
        .map_err(|e| e.with_op_id(op_id))?;

    let final_rel = rel_of(lib_path, &final_path);
    Ok(OkResponse {
        ok: true,
        id: id.to_string(),
        path: final_path.to_string_lossy().into_owned(),
        rel: (!final_rel.is_empty()).then_some(final_rel),
        sha256: actual_sha256,
        op_id: Some(op_id.to_string()),
        replayed: None,
        recovered: None,
        title: None,
        kind: None,
        body: None,
        rewritten_docs: None,
        trashed: None,
        asset: Default::default(),
        duplicate: Default::default(),
        import: Default::default(),
    })
}

fn handle_save(req: &Request, lib_locks: &Arc<LibraryLocks>) -> Result<OkResponse, SidecarError> {
    let expected = req
        .expected_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Empty/missing `expected_sha256` means exclusive creation: run under library write lock.
    let Some(expected_sha256) = expected else {
        let _tree_write = lib_locks
            .tree_rw
            .write()
            .unwrap_or_else(|e| e.into_inner());
        return handle_create(req);
    };

    let lib_path = PathBuf::from(req.library.trim());
    let id = req.id.trim();
    if id.is_empty() {
        return Err(SidecarError::invalid("`id` must not be empty"));
    }
    if req.library.trim().is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    if tree::is_sqlite_name(id) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to save SQLite table or companion file {id:?}"
        ))
        .with_op_id(&op_id));
    }
    let body = req
        .body
        .as_deref()
        .ok_or_else(|| SidecarError::invalid("`body` is required for save").with_op_id(&op_id))?;
    let expected_lower = expected_sha256.to_ascii_lowercase();
    let raw_body_sha = sha256_hex(body.as_bytes());

    if !library_initialized(&lib_path) {
        return Err(SidecarError::not_found(format!(
            "library does not exist or is not initialized: {}",
            lib_path.display()
        ))
        .with_op_id(&op_id));
    }

    // Fast path: acquire `tree_rw.read()` (allows parallel saves of different docs) + per-doc lock.
    // If `title_changed`, exit this scope to drop both locks before acquiring `tree_rw.write()`.
    {
        let _tree_read = lib_locks
            .tree_rw
            .read()
            .unwrap_or_else(|e| e.into_inner());

        let resolved = resolve_doc_fast(&lib_path, id).map_err(|e| e.with_op_id(&op_id))?;
        let Some((quiet_id, file_path)) = resolved else {
            // Check idempotent receipt before returning NOT_FOUND (e.g. replayed op on deleted doc).
            if let Some(replayed) = check_idempotent_or_recover_active(
                &lib_path,
                &op_id,
                id,
                Some(&expected_lower),
                Some(body),
                req.title.as_deref(),
                None,
            )? {
                return Ok(replayed);
            }
            return Err(SidecarError::not_found(format!(
                "document id {id:?} not found in {}",
                lib_path.display()
            ))
            .with_op_id(&op_id));
        };

        let doc_key = normalize_doc_key(&rel_of(&lib_path, &file_path));
        let doc_mutex = lib_locks.doc_lock(&doc_key);
        let _doc_guard = doc_mutex.lock().unwrap_or_else(|e| e.into_inner());

        // Idempotency check under per-doc lock so concurrent replays of the same op_id never race.
        if let Some(replayed) = check_idempotent_or_recover_active(
            &lib_path,
            &op_id,
            id,
            Some(&expected_lower),
            Some(body),
            req.title.as_deref(),
            None,
        )? {
            return Ok(replayed);
        }

        let kind = match detect_doc_kind_from_path(&file_path) {
            Some(res) => res.map_err(|e| e.with_op_id(&op_id))?,
            None => {
                let store = Store::open_for_tools(lib_path.clone()).map_err(|e| {
                    SidecarError::from_store_error(e, "open library").with_op_id(&op_id)
                })?;
                detect_doc_kind(&store, &quiet_id, &file_path).map_err(|e| e.with_op_id(&op_id))?
            }
        };

        // 1. Read exact disk bytes under per-document lock and verify CAS baseline.
        let disk_bytes = fs::read(&file_path).map_err(|e| {
            SidecarError::from_io(e, &format!("read {}", file_path.display())).with_op_id(&op_id)
        })?;
        let actual_disk_sha = sha256_hex(&disk_bytes);
        if actual_disk_sha != expected_lower {
            return Err(SidecarError::conflict_modified(format!(
                "sha256 mismatch for {id:?}: expected {expected_lower}, actual {actual_disk_sha}"
            ))
            .with_op_id(&op_id));
        }

        // 2. Validate payload & compute exact target bytes without touching disk.
        let (effective_title, title_changed, final_bytes) = match kind {
            ReqKind::Md => {
                let file_stem = file_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                let requested = req.title.as_deref().map(str::trim).filter(|s| !s.is_empty());
                let title_changed = requested.is_some_and(|t| file_name_for(t) != file_stem);
                if title_changed {
                    (
                        requested.unwrap_or(&file_stem).to_string(),
                        true,
                        Vec::new(),
                    )
                } else {
                    let effective_title = requested
                        .map(str::to_string)
                        .unwrap_or_else(|| file_stem.clone());
                    let rendered = render_markdown_save_bytes(
                        &lib_path,
                        &file_path,
                        &effective_title,
                        body,
                        &disk_bytes,
                    );
                    (effective_title, false, rendered)
                }
            }
            ReqKind::Doc | ReqKind::Board => {
                let (bytes, effective_title, title_changed) = prepare_lossless_save_payload(
                    kind,
                    &file_path,
                    &disk_bytes,
                    body,
                    req.title.as_deref(),
                )
                .map_err(|e| e.with_op_id(&op_id))?;
                (effective_title, title_changed, bytes)
            }
        };

        if !title_changed {
            let planned_sha256 = sha256_hex(&final_bytes);
            let rel = rel_of(&lib_path, &file_path);

            // 3. Write-Ahead Op Journal: atomically write `preparing` BEFORE touching the doc file.
            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.clone(),
                doc_id: id.to_string(),
                kind: kind.as_str().to_string(),
                expected_sha256: Some(expected_lower.clone()),
                payload_sha256: planned_sha256.clone(),
                planned_path: file_path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("save".to_string()),
                title: Some(effective_title),
                body: Some(body.to_string()),
                raw_body_sha256: Some(raw_body_sha.clone()),
                source_path: Some(file_path.to_string_lossy().into_owned()),
                source_rel: Some(rel.clone()),
                planned_rel: Some(rel),
                target_parent: None,
                actual_path: None,
                quiet_id: Some(quiet_id),
                file_moves: None,
                dir_moves: None,
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
            };
            save_journal_atomic(&lib_path, &journal).map_err(|e| {
                SidecarError::io(format!("write preparing journal: {e}")).with_op_id(&op_id)
            })?;

            maybe_test_hold_stage("preparing");

            // Gate 1: re-verify frozen baseline right before writing (protects delayed saves).
            let prewrite_bytes = fs::read(&file_path).map_err(|e| {
                SidecarError::from_io(e, &format!("recheck {}", file_path.display()))
                    .with_op_id(&op_id)
            })?;
            let prewrite_sha = sha256_hex(&prewrite_bytes);
            if prewrite_sha != expected_lower {
                return Err(SidecarError::conflict_modified(format!(
                    "document {id:?} was modified before write: expected {expected_lower}, actual {prewrite_sha}; journal preserved"
                ))
                .with_op_id(&op_id));
            }

            // 4. Atomic per-document write (hidden temp file -> fsync -> rename -> fsync dir).
            let snapshot_ms = req.now_ms.unwrap_or_else(fdl_core::time::now_ms);
            let quiet_id_for_history = journal.quiet_id.clone().unwrap_or_default();
            if final_bytes != disk_bytes {
                write_bytes_atomic(&file_path, &final_bytes).map_err(|e| {
                    SidecarError::io(format!("atomic write {}: {e}", file_path.display()))
                        .with_op_id(&op_id)
                })?;
                if kind == ReqKind::Md {
                    snapshot_markdown_before_overwrite(
                        &lib_path,
                        &quiet_id_for_history,
                        &disk_bytes,
                        snapshot_ms,
                    );
                }
            }

            maybe_test_hold_stage("after_write");

            // 5. Gate 2: independently read back disk bytes and verify SHA-256 matches planned digest
            //    before advancing journal -> `body_committed`.
            let actual_sha =
                verify_disk_readback("save", &op_id, id, &file_path, &planned_sha256)?;

            journal.state = JournalState::BodyCommitted;
            journal.payload_sha256 = actual_sha.clone();
            journal.actual_path = Some(file_path.to_string_lossy().into_owned());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal).map_err(|e| {
                SidecarError::io(format!("write body_committed journal: {e}")).with_op_id(&op_id)
            })?;

            maybe_test_hold_stage("body_committed");

            // 6. Persist receipt (short `receipts_lock`), mark `committed`, delete per-op journal.
            finalize_committed_no_store(&lib_path, &mut journal, &file_path, &actual_sha)
                .map_err(|e| e.with_op_id(&op_id))?;

            let file_rel = rel_of(&lib_path, &file_path);
            return Ok(OkResponse {
                ok: true,
                id: id.to_string(),
                path: file_path.to_string_lossy().into_owned(),
                rel: (!file_rel.is_empty()).then_some(file_rel),
                sha256: actual_sha,
                op_id: Some(op_id),
                replayed: None,
                recovered: None,
                title: None,
                kind: None,
                body: None,
                rewritten_docs: None,
                trashed: None,
                asset: Default::default(),
                duplicate: Default::default(),
                import: Default::default(),
            });
        }
    }

    let _tree_write = lib_locks
        .tree_rw
        .write()
        .unwrap_or_else(|e| e.into_inner());
    handle_save_with_rename(
        req,
        &lib_path,
        id,
        &op_id,
        body,
        &expected_lower,
        &raw_body_sha,
    )
}

fn handle_read(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_path = PathBuf::from(req.library.trim());
    let id = req.id.trim();
    if id.is_empty() {
        return Err(SidecarError::invalid("`id` must not be empty"));
    }
    if req.library.trim().is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    if tree::is_sqlite_name(id) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to read SQLite table or companion file {id:?}"
        )));
    }

    // Never create the library directory on a read of a missing library.
    if !library_initialized(&lib_path) {
        return Err(SidecarError::not_found(format!(
            "library does not exist or is not initialized: {}",
            lib_path.display()
        )));
    }

    let Some((quiet_id, file_path)) = resolve_doc_fast(&lib_path, id)? else {
        return Err(SidecarError::not_found(format!(
            "document id {id:?} not found in {}",
            lib_path.display()
        )));
    };

    let kind = match detect_doc_kind_from_path(&file_path) {
        Some(res) => res?,
        None => {
            let store = Store::open_for_tools(lib_path.clone())
                .map_err(|e| SidecarError::from_store_error(e, "open library"))?;
            detect_doc_kind(&store, &quiet_id, &file_path)?
        }
    };

    let disk_bytes = fs::read(&file_path)
        .map_err(|e| SidecarError::from_io(e, &format!("read {}", file_path.display())))?;
    let sha256 = sha256_hex(&disk_bytes);

    let raw_text = String::from_utf8(disk_bytes).map_err(|e| {
        SidecarError::invalid_format(format!(
            "file {} is not valid UTF-8: {e}",
            file_path.display()
        ))
    })?;
    let file_stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();

    let (kind_str, title, body) = match kind {
        ReqKind::Md => ("md".to_string(), file_stem, raw_text),
        ReqKind::Doc => {
            let info = format::validate_docxml(&raw_text)?;
            let title = info
                .title
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(file_stem);
            ("doc".to_string(), title, raw_text)
        }
        ReqKind::Board => {
            format::validate_board_json(&raw_text)?;
            ("board".to_string(), file_stem, raw_text)
        }
    };

    let file_rel = rel_of(&lib_path, &file_path);
    Ok(OkResponse {
        ok: true,
        id: id.to_string(),
        path: file_path.to_string_lossy().into_owned(),
        rel: (!file_rel.is_empty()).then_some(file_rel),
        sha256,
        op_id: None,
        replayed: None,
        recovered: None,
        title: Some(title),
        kind: Some(kind_str),
        body: Some(body),
        rewritten_docs: None,
        trashed: None,
        asset: Default::default(),
        duplicate: Default::default(),
        import: Default::default(),
    })
}

static STDERR_LOCK: Mutex<()> = Mutex::new(());

fn log_stderr_line(msg: &str) {
    let _guard = STDERR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(io::stderr(), "{msg}");
}

fn ensure_startup_recovered(lib_path: &Path, locks: &LockManager) {
    if lib_path.as_os_str().is_empty() {
        return;
    }
    let lib_locks = locks.library(lib_path);
    if lib_locks.startup_recovered.load(Ordering::Acquire) {
        return;
    }
    // Hold exclusive library write lock so concurrent requests wait until recovery finishes.
    let _tree_write = lib_locks
        .tree_rw
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if lib_locks.startup_recovered.load(Ordering::Acquire) {
        return;
    }
    let report = recover_library(lib_path, Some("startup_recovery"));
    lib_locks.startup_recovered.store(true, Ordering::Release);
    if report.scanned > 0 || !report.ok {
        if let Ok(json) = serde_json::to_string(&report) {
            log_stderr_line(&json);
        }
    }
}

fn extract_request_id_fallback(line: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("request_id")?.as_str().map(str::to_string))
}

fn dispatch_with_locks(line: &str, locks: &LockManager) -> String {
    let req: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            return serde_json::to_string(&ErrResponse {
                ok: false,
                request_id: extract_request_id_fallback(line),
                error: format!("invalid JSON request: {e}"),
                code: "INVALID_REQUEST",
                op_id: None,
            })
            .unwrap();
        }
    };

    let req_id = req.request_id.clone();
    let lib_trimmed = req.library.trim();

    if req.op == "recover" {
        if lib_trimmed.is_empty() {
            return serde_json::to_string(&ErrResponse {
                ok: false,
                request_id: req_id,
                error: "`library` must not be empty".to_string(),
                code: "INVALID_REQUEST",
                op_id: None,
            })
            .unwrap();
        }
        let lib_path = PathBuf::from(lib_trimmed);
        let lib_locks = locks.library(&lib_path);
        let _tree_write = lib_locks
            .tree_rw
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let mut report = recover_library(&lib_path, None);
        lib_locks.startup_recovered.store(true, Ordering::Release);
        report.request_id = req_id;
        return serde_json::to_string(&report).unwrap();
    }

    if !lib_trimmed.is_empty() {
        ensure_startup_recovered(Path::new(lib_trimmed), locks);
    }

    let result = match req.op.as_str() {
        "create" => {
            if req
                .expected_sha256
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                Err(SidecarError::invalid(
                    "`create` does not accept non-empty `expected_sha256`; use `save` to update",
                ))
            } else if lib_trimmed.is_empty() {
                handle_create(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                handle_create(&req)
            }
        }
        "create_folder" => {
            if lib_trimmed.is_empty() {
                tree::handle_create_folder(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                tree::handle_create_folder(&req)
            }
        }
        "save" => {
            if lib_trimmed.is_empty() {
                Err(SidecarError::invalid("`library` must not be empty"))
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                handle_save(&req, &lib_locks)
            }
        }
        "read" => {
            if lib_trimmed.is_empty() {
                handle_read(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_read = lib_locks
                    .tree_rw
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                handle_read(&req)
            }
        }
        "rename" => {
            if lib_trimmed.is_empty() {
                tree::handle_rename(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                tree::handle_rename(&req)
            }
        }
        "move" => {
            if lib_trimmed.is_empty() {
                tree::handle_move(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                tree::handle_move(&req)
            }
        }
        "delete" => {
            if lib_trimmed.is_empty() {
                tree::handle_delete(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                tree::handle_delete(&req)
            }
        }
        "duplicate" => {
            if lib_trimmed.is_empty() {
                duplicate::handle_duplicate(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                duplicate::handle_duplicate(&req)
            }
        }
        "import_asset" => {
            if lib_trimmed.is_empty() {
                asset::handle_import_asset(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                asset::handle_import_asset(&req)
            }
        }
        "import_paths" => {
            if lib_trimmed.is_empty() {
                import::handle_import_paths(&req)
            } else {
                let lib_locks = locks.library(Path::new(lib_trimmed));
                let _tree_write = lib_locks
                    .tree_rw
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                import::handle_import_paths(&req)
            }
        }
        "init_library" => {
            if lib_trimmed.is_empty() {
                Err(SidecarError::invalid("`library` must not be empty"))
            } else {
                let lib_path = PathBuf::from(lib_trimmed);
                if !lib_path.is_dir() {
                    Err(SidecarError::invalid_path(format!(
                        "library directory does not exist: {}",
                        lib_path.display()
                    )))
                } else if let Err(err) = fs::read_dir(&lib_path) {
                    if err.kind() == io::ErrorKind::PermissionDenied {
                        Err(SidecarError::permission_denied(format!(
                            "library directory is not readable: {} ({err})",
                            lib_path.display()
                        )))
                    } else {
                        Err(SidecarError::io(format!(
                            "failed to read library directory {}: {err}",
                            lib_path.display()
                        )))
                    }
                } else {
                    let lib_locks = locks.library(&lib_path);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let mut tree_write_guard = None;
                    loop {
                        match lib_locks.tree_rw.try_write() {
                            Ok(guard) => {
                                tree_write_guard = Some(guard);
                                break;
                            }
                            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                                tree_write_guard = Some(poisoned.into_inner());
                                break;
                            }
                            Err(std::sync::TryLockError::WouldBlock) => {
                                if std::time::Instant::now() >= deadline {
                                    break;
                                }
                                thread::sleep(std::time::Duration::from_millis(10));
                            }
                        }
                    }
                    match tree_write_guard {
                        None => Err(SidecarError::library_busy(format!(
                            "timed out waiting for exclusive lock on library {}",
                            lib_path.display()
                        ))),
                        Some(_tree_write) => match Store::open_for_tools(lib_path.clone()) {
                            Ok(mut store) => {
                                let _ = store.list();
                                Ok(OkResponse {
                                    ok: true,
                                    id: String::new(),
                                    path: lib_path.to_string_lossy().into_owned(),
                                    rel: None,
                                    sha256: String::new(),
                                    op_id: None,
                                    replayed: None,
                                    recovered: None,
                                    title: None,
                                    kind: None,
                                    body: None,
                                    rewritten_docs: None,
                                    trashed: None,
                                    asset: AssetResultFields::default(),
                                    duplicate: DuplicateResultFields::default(),
                                    import: Default::default(),
                                })
                            }
                            Err(e) => Err(SidecarError::from_store_error(e, "open library")),
                        },
                    }
                }
            }
        }
        other => Err(SidecarError::invalid(format!(
            "unknown op {other:?}; expected \"create\", \"create_folder\", \"save\", \"read\", \"rename\", \"move\", \"delete\", \"duplicate\", \"import_asset\", \"import_paths\", \"init_library\", or \"recover\""
        ))),
    };

    match result {
        Ok(resp) => serde_json::to_string(&TaggedOkResponse {
            request_id: &req_id,
            body: &resp,
        })
        .unwrap(),
        Err(err) => serde_json::to_string(&ErrResponse {
            ok: false,
            request_id: req_id,
            error: err.message,
            code: err.code,
            op_id: err.op_id,
        })
        .unwrap(),
    }
}

#[cfg(test)]
fn dispatch(line: &str, recovered_libs: &mut HashSet<PathBuf>) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
        if let Some(lib_str) = v.get("library").and_then(|x| x.as_str()).map(str::trim) {
            if !lib_str.is_empty() {
                let lib_path = PathBuf::from(lib_str);
                let lib_locks = global_locks().library(&lib_path);
                if !recovered_libs.contains(&lib_path) {
                    lib_locks.startup_recovered.store(false, Ordering::Release);
                    recovered_libs.insert(lib_path);
                }
            }
        }
    }
    dispatch_with_locks(line, global_locks())
}

struct CliArgs {
    libraries: Vec<PathBuf>,
    recover_only: bool,
}

fn parse_cli_args() -> Result<CliArgs, String> {
    let mut args = env::args().skip(1);
    let mut libraries = Vec::new();
    let mut recover_only = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--library" | "-l" => {
                let val = args
                    .next()
                    .ok_or_else(|| "missing path after --library".to_string())?;
                libraries.push(PathBuf::from(val));
            }
            "--recover" | "--recover-only" => {
                recover_only = true;
            }
            other => {
                return Err(format!(
                    "unknown argument {other:?}; usage: quiet-sidecar [--library <path>] [--recover]"
                ));
            }
        }
    }

    Ok(CliArgs {
        libraries,
        recover_only,
    })
}

fn worker_pool_size() -> usize {
    thread::available_parallelism()
        .map(|n| n.get().clamp(16, 32))
        .unwrap_or(16)
}

fn main() {
    let cli = match parse_cli_args() {
        Ok(c) => c,
        Err(msg) => {
            let err_json = serde_json::to_string(&ErrResponse {
                ok: false,
                request_id: None,
                error: msg,
                code: "INVALID_REQUEST",
                op_id: None,
            })
            .unwrap();
            log_stderr_line(&err_json);
            std::process::exit(2);
        }
    };

    let locks = global_locks();
    let stdout_writer = Arc::new(Mutex::new(io::BufWriter::new(io::stdout())));

    // Startup recovery for any libraries specified via `--library`.
    for lib in &cli.libraries {
        let lib_locks = locks.library(lib);
        let _tree_write = lib_locks
            .tree_rw
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let report = recover_library(
            lib,
            if cli.recover_only {
                None
            } else {
                Some("startup_recovery")
            },
        );
        lib_locks.startup_recovered.store(true, Ordering::Release);
        if let Ok(json) = serde_json::to_string(&report) {
            if cli.recover_only {
                let mut out = stdout_writer.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(out, "{json}");
                let _ = out.flush();
            } else {
                log_stderr_line(&json);
            }
        }
    }

    if cli.recover_only {
        return;
    }

    // Concurrent worker pool: reads NDJSON lines without blocking on disk I/O, executes
    // requests across worker threads with hierarchical locking, and serializes stdout lines.
    let queue: Arc<(Mutex<(VecDeque<String>, bool)>, Condvar)> =
        Arc::new((Mutex::new((VecDeque::new(), false)), Condvar::new()));
    let num_workers = worker_pool_size();
    let mut workers = Vec::with_capacity(num_workers);

    for _ in 0..num_workers {
        let q = Arc::clone(&queue);
        let out_writer = Arc::clone(&stdout_writer);
        workers.push(thread::spawn(move || {
            let (lock, cvar) = &*q;
            loop {
                let line = {
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while state.0.is_empty() && !state.1 {
                        state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                    }
                    match state.0.pop_front() {
                        Some(l) => l,
                        None => break,
                    }
                };

                let resp = dispatch_with_locks(&line, global_locks());
                let mut out = out_writer.lock().unwrap_or_else(|e| e.into_inner());
                if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
                    break;
                }
            }
        }));
    }

    let stdin = io::stdin();
    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(e) => {
                let err_json = serde_json::to_string(&ErrResponse {
                    ok: false,
                    request_id: None,
                    error: format!("failed reading stdin: {e}"),
                    code: "IO_ERROR",
                    op_id: None,
                })
                .unwrap();
                let mut out = stdout_writer.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(out, "{err_json}");
                let _ = out.flush();
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (lock, cvar) = &*queue;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.0.push_back(trimmed.to_string());
        cvar.notify_one();
    }

    // Drain all in-flight and queued requests cleanly before process exit.
    {
        let (lock, cvar) = &*queue;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.1 = true;
        cvar.notify_all();
    }
    for handle in workers {
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn temp_lib(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "quiet-sidecar-test-{}-{}",
            name,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normal_create_and_save_cleans_host_ops() {
        let lib = temp_lib("normal");
        let mut recovered = HashSet::new();

        let create_req = serde_json::json!({
            "op": "create",
            "op_id": "op-create-1",
            "library": lib,
            "id": "doc-1",
            "kind": "md",
            "title": "NormalDoc",
            "body": "# Title\n\nV1"
        })
        .to_string();
        let create_resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_req, &mut recovered)).unwrap();
        assert_eq!(create_resp["ok"], true);
        let sha1 = create_resp["sha256"].as_str().unwrap().to_string();

        let save_req = serde_json::json!({
            "op": "save",
            "op_id": "op-save-1",
            "library": lib,
            "id": "doc-1",
            "kind": "md",
            "title": "NormalDoc",
            "body": "# Title\n\nV2",
            "expected_sha256": sha1
        })
        .to_string();
        let save_resp: serde_json::Value =
            serde_json::from_str(&dispatch(&save_req, &mut recovered)).unwrap();
        assert_eq!(save_resp["ok"], true);

        assert!(list_journal_files(&lib).unwrap().is_empty());
        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn recover_body_committed_cleans_journal_without_rewriting_file() {
        let lib = temp_lib("body-committed");
        let mut recovered = HashSet::new();

        let create_req = serde_json::json!({
            "op": "create",
            "op_id": "op-init",
            "library": lib,
            "id": "doc-b",
            "kind": "md",
            "title": "CrashDoc",
            "body": "# CrashDoc\n\nFinal Body"
        })
        .to_string();
        let resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_req, &mut recovered)).unwrap();
        assert_eq!(resp["ok"], true);
        let file_path = PathBuf::from(resp["path"].as_str().unwrap());
        let disk_sha = resp["sha256"].as_str().unwrap().to_string();

        let meta_before = fs::metadata(&file_path).unwrap();
        let ino_before = meta_before.ino();
        let mtime_before = meta_before.modified().unwrap();

        // Manually plant a body_committed journal whose payload_sha256 == disk_sha.
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-crash-body".to_string(),
            doc_id: "doc-b".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some("0000".to_string()),
            payload_sha256: disk_sha.clone(),
            planned_path: file_path.to_string_lossy().into_owned(),
            state: JournalState::BodyCommitted,
            started_at: now.clone(),
            updated_at: now,
            op: None,
            title: None,
            body: None,
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: None,
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(report.ok);
        assert_eq!(report.recovered, 1);
        assert_eq!(report.conflicts, 0);
        assert_eq!(report.items[0].action, "finalized_body_committed");
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let meta_after = fs::metadata(&file_path).unwrap();
        assert_eq!(meta_after.ino(), ino_before);
        assert_eq!(meta_after.modified().unwrap(), mtime_before);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn recover_preparing_redoes_missing_create() {
        let lib = temp_lib("preparing");
        let planned = lib.join("RedoDoc.md");
        let body = "# RedoDoc\n\nRecovered body\n";
        let payload_sha = sha256_hex(body.as_bytes());
        let now = now_iso8601_utc();

        let j = OpJournal {
            op_id: "op-prep-1".to_string(),
            doc_id: "doc-prep".to_string(),
            kind: "md".to_string(),
            expected_sha256: None,
            payload_sha256: payload_sha.clone(),
            planned_path: planned.to_string_lossy().into_owned(),
            state: JournalState::Preparing,
            started_at: now.clone(),
            updated_at: now,
            op: Some("create".to_string()),
            title: Some("RedoDoc".to_string()),
            body: Some(body.to_string()),
            raw_body_sha256: Some(payload_sha.clone()),
            source_path: None,
            source_rel: None,
            planned_rel: None,
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();
        assert!(!planned.exists());

        let report = recover_library(&lib, None);
        assert!(report.ok, "report: {report:?}");
        assert_eq!(report.recovered, 1);
        assert_eq!(report.items[0].action, "redone_preparing");
        assert!(planned.exists());
        assert_eq!(sha256_hex(&fs::read(&planned).unwrap()), payload_sha);
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn idempotent_double_save_same_op_id() {
        let lib = temp_lib("idempotent");
        let mut recovered = HashSet::new();

        let create_req = serde_json::json!({
            "op": "create",
            "op_id": "op-c",
            "library": lib,
            "id": "doc-d",
            "kind": "md",
            "title": "IdemDoc",
            "body": "# Idem\n\nV1"
        })
        .to_string();
        let create_resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_req, &mut recovered)).unwrap();
        let sha1 = create_resp["sha256"].as_str().unwrap().to_string();
        let path = PathBuf::from(create_resp["path"].as_str().unwrap());

        let save_req = serde_json::json!({
            "op": "save",
            "op_id": "op-same-save",
            "library": lib,
            "id": "doc-d",
            "kind": "md",
            "title": "IdemDoc",
            "body": "# Idem\n\nV2",
            "expected_sha256": sha1
        })
        .to_string();

        let r1: serde_json::Value =
            serde_json::from_str(&dispatch(&save_req, &mut recovered)).unwrap();
        assert_eq!(r1["ok"], true);
        let meta1 = fs::metadata(&path).unwrap();

        let r2: serde_json::Value =
            serde_json::from_str(&dispatch(&save_req, &mut recovered)).unwrap();
        assert_eq!(r2["ok"], true);
        assert_eq!(r2["replayed"], true);
        assert_eq!(r2["sha256"], r1["sha256"]);
        assert_eq!(r2["path"], r1["path"]);

        let meta2 = fs::metadata(&path).unwrap();
        assert_eq!(meta1.ino(), meta2.ino());
        assert_eq!(meta1.modified().unwrap(), meta2.modified().unwrap());

        let md_files: Vec<_> = fs::read_dir(&lib)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("md"))
            .collect();
        assert_eq!(md_files.len(), 1);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn recovery_reports_conflict_on_third_external_content() {
        let lib = temp_lib("conflict");
        let mut recovered = HashSet::new();

        let create_req = serde_json::json!({
            "op": "create",
            "op_id": "op-c",
            "library": lib,
            "id": "doc-e",
            "kind": "md",
            "title": "ConflictDoc",
            "body": "# Conflict\n\nV1"
        })
        .to_string();
        let resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_req, &mut recovered)).unwrap();
        let file_path = PathBuf::from(resp["path"].as_str().unwrap());
        let sha_v1 = resp["sha256"].as_str().unwrap().to_string();

        // Externally modify disk to a third content V3.
        let v3_content = "# Conflict\n\nExternal Third Content V3\n";
        fs::write(&file_path, v3_content).unwrap();
        let sha_v3 = sha256_hex(v3_content.as_bytes());

        // Plant a body_committed journal expecting V2.
        let sha_v2 = sha256_hex(b"# Conflict\n\nIntended V2\n");
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-conflict-1".to_string(),
            doc_id: "doc-e".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some(sha_v1),
            payload_sha256: sha_v2,
            planned_path: file_path.to_string_lossy().into_owned(),
            state: JournalState::BodyCommitted,
            started_at: now.clone(),
            updated_at: now,
            op: Some("save".to_string()),
            title: Some("ConflictDoc".to_string()),
            body: Some("# Conflict\n\nIntended V2\n".to_string()),
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: None,
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(!report.ok);
        assert_eq!(report.conflicts, 1);
        assert_eq!(report.items[0].action, "conflict");
        assert_eq!(report.items[0].code, Some("CONFLICT_MODIFIED"));

        // Disk file MUST remain V3, and journal MUST remain preserved.
        assert_eq!(sha256_hex(&fs::read(&file_path).unwrap()), sha_v3);
        assert_eq!(list_journal_files(&lib).unwrap().len(), 1);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn recover_preparing_without_body_does_not_damage_existing_files() {
        let lib = temp_lib("prep-nobody");
        let mut recovered = HashSet::new();

        // Create an existing unrelated document.
        let create_req = serde_json::json!({
            "op": "create",
            "op_id": "op-existing",
            "library": lib,
            "id": "doc-keep",
            "kind": "md",
            "title": "KeepMe",
            "body": "# KeepMe\n\nImportant"
        })
        .to_string();
        let resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_req, &mut recovered)).unwrap();
        let keep_path = PathBuf::from(resp["path"].as_str().unwrap());
        let keep_sha = resp["sha256"].as_str().unwrap().to_string();

        // Plant minimal preparing journal (no body) for a missing doc.
        let missing_path = lib.join("NeverWritten.md");
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-prep-minimal".to_string(),
            doc_id: "doc-missing".to_string(),
            kind: "md".to_string(),
            expected_sha256: None,
            payload_sha256: "deadbeef".to_string(),
            planned_path: missing_path.to_string_lossy().into_owned(),
            state: JournalState::Preparing,
            started_at: now.clone(),
            updated_at: now,
            op: None,
            title: None,
            body: None,
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: None,
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(report.ok);
        assert_eq!(report.items[0].action, "aborted_preparing_no_payload");
        assert!(!missing_path.exists());
        assert!(list_journal_files(&lib).unwrap().is_empty());
        assert_eq!(sha256_hex(&fs::read(&keep_path).unwrap()), keep_sha);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn recover_preparing_save_conflict_with_third_content() {
        let lib = temp_lib("prep-conflict");
        let mut recovered = HashSet::new();

        let create_req = serde_json::json!({
            "op": "create",
            "op_id": "op-c",
            "library": lib,
            "id": "doc-pc",
            "kind": "md",
            "title": "PrepConflict",
            "body": "# PrepConflict\n\nV1"
        })
        .to_string();
        let resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_req, &mut recovered)).unwrap();
        let file_path = PathBuf::from(resp["path"].as_str().unwrap());
        let sha_v1 = resp["sha256"].as_str().unwrap().to_string();

        // Externally modify to V3.
        let v3 = "# PrepConflict\n\nExternal V3\n";
        fs::write(&file_path, v3).unwrap();
        let sha_v3 = sha256_hex(v3.as_bytes());

        // Plant preparing save expecting V1 -> V2.
        let v2 = "# PrepConflict\n\nIntended V2\n";
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-prep-save-conflict".to_string(),
            doc_id: "doc-pc".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some(sha_v1),
            payload_sha256: sha256_hex(v2.as_bytes()),
            planned_path: file_path.to_string_lossy().into_owned(),
            state: JournalState::Preparing,
            started_at: now.clone(),
            updated_at: now,
            op: Some("save".to_string()),
            title: Some("PrepConflict".to_string()),
            body: Some(v2.to_string()),
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: None,
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(!report.ok);
        assert_eq!(report.conflicts, 1);
        assert_eq!(report.items[0].action, "conflict");
        assert_eq!(report.items[0].code, Some("CONFLICT_MODIFIED"));
        assert_eq!(sha256_hex(&fs::read(&file_path).unwrap()), sha_v3);
        assert_eq!(list_journal_files(&lib).unwrap().len(), 1);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn recover_committed_journal_is_cleaned() {
        let lib = temp_lib("committed-clean");
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-committed-leftover".to_string(),
            doc_id: "doc-x".to_string(),
            kind: "md".to_string(),
            expected_sha256: None,
            payload_sha256: "abc123".to_string(),
            planned_path: lib.join("X.md").to_string_lossy().into_owned(),
            state: JournalState::Committed,
            started_at: now.clone(),
            updated_at: now,
            op: None,
            title: None,
            body: None,
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: None,
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(report.ok);
        assert_eq!(report.recovered, 1);
        assert_eq!(report.items[0].action, "cleaned_committed");
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn replay_save_after_body_committed_recovery_matches_normalized_payload() {
        let lib = temp_lib("replay-after-recover");
        let mut recovered = HashSet::new();

        let create_req = serde_json::json!({
            "op": "create",
            "op_id": "op-init",
            "library": lib,
            "id": "doc-r",
            "kind": "md",
            "title": "ReplayDoc",
            "body": "# ReplayDoc\n\nV2"
        })
        .to_string();
        let resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_req, &mut recovered)).unwrap();
        let file_path = PathBuf::from(resp["path"].as_str().unwrap());
        let sha_v2 = resp["sha256"].as_str().unwrap().to_string();

        // Simulate hand-crafted body_committed journal (no raw_body_sha256).
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-replay-recovered".to_string(),
            doc_id: "doc-r".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some("old-baseline".to_string()),
            payload_sha256: sha_v2.clone(),
            planned_path: file_path.to_string_lossy().into_owned(),
            state: JournalState::BodyCommitted,
            started_at: now.clone(),
            updated_at: now,
            op: None,
            title: None,
            body: None,
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: None,
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        // Restart sidecar (fresh recovered set) and replay the save without trailing newline.
        let mut recovered_after_restart = HashSet::new();
        let replay_req = serde_json::json!({
            "op": "save",
            "op_id": "op-replay-recovered",
            "library": lib,
            "id": "doc-r",
            "kind": "md",
            "title": "ReplayDoc",
            "body": "# ReplayDoc\n\nV2",
            "expected_sha256": "old-baseline"
        })
        .to_string();
        let r: serde_json::Value =
            serde_json::from_str(&dispatch(&replay_req, &mut recovered_after_restart)).unwrap();
        assert_eq!(r["ok"], true, "resp: {r}");
        assert_eq!(r["replayed"], true);
        assert_eq!(r["sha256"], sha_v2);

        let _ = fs::remove_dir_all(&lib);
    }

    fn make_table_referencing_note(table_path: &Path, note_href: &str) {
        use fdl_core::table::{Base, Doc, FieldOpts, FieldType, Value, sqlite};
        sqlite::create(table_path, &Base::blank(0)).unwrap();
        let mut d = Doc::new(sqlite::load(table_path).unwrap());
        let t = d.base.tables[0].id;
        let f = d
            .add_field(t, None, "Note", FieldType::Note, FieldOpts::default())
            .unwrap();
        let row = d.base.tables[0].records[0].id;
        d.set_cells(t, vec![(row, f, Value::Text(note_href.to_string()))]);
        sqlite::save(table_path, &d.base, &d.dirty).unwrap();
    }

    #[test]
    fn tree_create_folder_and_doc_in_folder() {
        let lib = temp_lib("tree-a");
        let mut recovered = HashSet::new();

        let mk = serde_json::json!({
            "op": "create_folder",
            "op_id": "op-mk-1",
            "library": lib,
            "id": "folder-proj",
            "title": "Projects"
        })
        .to_string();
        let mk_resp: serde_json::Value =
            serde_json::from_str(&dispatch(&mk, &mut recovered)).unwrap();
        assert_eq!(mk_resp["ok"], true, "mk_resp: {mk_resp}");
        let folder_path = PathBuf::from(mk_resp["path"].as_str().unwrap());
        assert!(folder_path.is_dir());

        let create_in = serde_json::json!({
            "op": "create",
            "op_id": "op-doc-in-1",
            "library": lib,
            "id": "doc-spec",
            "parent": "folder-proj",
            "kind": "md",
            "title": "Design Spec",
            "body": "# Design Spec\n\nInside Projects."
        })
        .to_string();
        let doc_resp: serde_json::Value =
            serde_json::from_str(&dispatch(&create_in, &mut recovered)).unwrap();
        assert_eq!(doc_resp["ok"], true, "doc_resp: {doc_resp}");
        let doc_path = PathBuf::from(doc_resp["path"].as_str().unwrap());
        assert!(doc_path.is_file());
        assert_eq!(doc_path.parent().unwrap(), folder_path);
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn tree_rename_and_move_rewrite_md_and_xml_links() {
        let lib = temp_lib("tree-bc");
        let mut recovered = HashSet::new();

        // 1. Create target doc and sibling doc.
        let r_target: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-c-target",
                "library": lib,
                "id": "doc-target",
                "kind": "md",
                "title": "Alpha",
                "body": "See [Beta](Beta.md) and [[Beta]].\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_target["ok"], true);
        let target_sha = r_target["sha256"].as_str().unwrap().to_string();

        let r_beta: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-c-beta",
                "library": lib,
                "id": "doc-beta",
                "kind": "md",
                "title": "Beta",
                "body": "Ref markdown [Alpha link](Alpha.md) and wiki [[Alpha]].\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_beta["ok"], true);
        let beta_path = PathBuf::from(r_beta["path"].as_str().unwrap());

        // Also create a DocxXML doc mentioning Alpha.md via <inline type="doc" href="Alpha.md">.
        let r_xml: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-c-xml",
                "library": lib,
                "id": "doc-xml",
                "kind": "doc",
                "title": "Hub",
                "body": "Initial"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_xml["ok"], true);
        let xml_path = PathBuf::from(r_xml["path"].as_str().unwrap());
        fs::write(
            &xml_path,
            "<title>Hub</title>\n<p>Check <cite type=\"doc\" href=\"Alpha.md\" file-type=\"docx\">Alpha</cite></p>\n",
        )
        .unwrap();

        // 2. Rename Alpha -> AlphaV2.
        let r_ren: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "rename",
                "op_id": "op-ren-1",
                "library": lib,
                "id": "doc-target",
                "title": "AlphaV2",
                "expected_sha256": target_sha
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_ren["ok"], true, "rename resp: {r_ren}");
        let renamed_path = PathBuf::from(r_ren["path"].as_str().unwrap());
        assert!(renamed_path.ends_with("AlphaV2.md"));
        assert!(renamed_path.is_file());
        assert!(!lib.join("Alpha.md").exists());

        let beta_after_ren = fs::read_to_string(&beta_path).unwrap();
        assert!(beta_after_ren.contains("(AlphaV2.md)"), "beta: {beta_after_ren}");
        assert!(beta_after_ren.contains("[[AlphaV2]]"), "beta: {beta_after_ren}");
        let xml_after_ren = fs::read_to_string(&xml_path).unwrap();
        assert!(xml_after_ren.contains("href=\"AlphaV2.md\""), "xml: {xml_after_ren}");

        // 3. Create Archive folder and move AlphaV2 into Archive.
        let r_dir: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create_folder",
                "op_id": "op-dir-1",
                "library": lib,
                "id": "folder-arch",
                "title": "Archive"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_dir["ok"], true);

        let moved_sha = r_ren["sha256"].as_str().unwrap().to_string();
        let r_mv: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "move",
                "op_id": "op-mv-1",
                "library": lib,
                "id": "doc-target",
                "parent": "folder-arch",
                "expected_sha256": moved_sha
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_mv["ok"], true, "move resp: {r_mv}");
        let moved_path = PathBuf::from(r_mv["path"].as_str().unwrap());
        assert!(moved_path.ends_with("Archive/AlphaV2.md"));
        assert!(moved_path.is_file());
        assert!(!renamed_path.exists());

        let beta_after_mv = fs::read_to_string(&beta_path).unwrap();
        assert!(
            beta_after_mv.contains("(Archive/AlphaV2.md)"),
            "beta after move: {beta_after_mv}"
        );
        assert!(
            beta_after_mv.contains("[[Archive/AlphaV2]]"),
            "beta after move: {beta_after_mv}"
        );
        let xml_after_mv = fs::read_to_string(&xml_path).unwrap();
        assert!(
            xml_after_mv.contains("href=\"Archive/AlphaV2.md\""),
            "xml after move: {xml_after_mv}"
        );
        let moved_body = fs::read_to_string(&moved_path).unwrap();
        assert!(
            moved_body.contains("(../Beta.md)"),
            "moved outgoing link should rebase: {moved_body}"
        );
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn tree_conflict_exists_and_cas_mismatch_leave_disk_untouched() {
        let lib = temp_lib("tree-d");
        let mut recovered = HashSet::new();

        let r1: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-1",
                "library": lib,
                "id": "doc-1",
                "kind": "md",
                "title": "One",
                "body": "Body One\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let sha1 = r1["sha256"].as_str().unwrap().to_string();
        let path1 = PathBuf::from(r1["path"].as_str().unwrap());

        let r2: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-2",
                "library": lib,
                "id": "doc-2",
                "kind": "md",
                "title": "Two",
                "body": "Body Two\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let path2 = PathBuf::from(r2["path"].as_str().unwrap());
        let sha2 = r2["sha256"].as_str().unwrap().to_string();

        let m1_before = fs::metadata(&path1).unwrap();
        let m2_before = fs::metadata(&path2).unwrap();

        // Rename One -> Two must fail with CONFLICT_EXISTS and touch nothing.
        let conflict: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "rename",
                "op_id": "op-conflict-ren",
                "library": lib,
                "id": "doc-1",
                "title": "Two",
                "expected_sha256": sha1
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(conflict["ok"], false);
        assert_eq!(conflict["code"], "CONFLICT_EXISTS");

        // Stale SHA must fail with CONFLICT_MODIFIED and touch nothing.
        let stale: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "rename",
                "op_id": "op-stale-ren",
                "library": lib,
                "id": "doc-1",
                "title": "Three",
                "expected_sha256": "0000000000000000000000000000000000000000000000000000000000000000"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(stale["ok"], false);
        assert_eq!(stale["code"], "CONFLICT_MODIFIED");

        assert!(path1.is_file() && path2.is_file() && !lib.join("Three.md").exists());
        assert_eq!(sha256_hex(&fs::read(&path1).unwrap()), sha1);
        assert_eq!(sha256_hex(&fs::read(&path2).unwrap()), sha2);
        assert_eq!(fs::metadata(&path1).unwrap().ino(), m1_before.ino());
        assert_eq!(fs::metadata(&path2).unwrap().ino(), m2_before.ino());
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn table_protection_rejects_table_referenced_note_and_sqlite_targets() {
        let lib = temp_lib("tree-e");
        let mut recovered = HashSet::new();

        let r_note: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-c-note",
                "library": lib,
                "id": "doc-linked",
                "kind": "md",
                "title": "LinkedNote",
                "body": "Referenced by a SQLite table.\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_note["ok"], true);
        let note_path = PathBuf::from(r_note["path"].as_str().unwrap());
        let note_sha = r_note["sha256"].as_str().unwrap().to_string();

        let table_path = lib.join("Books.sqlite");
        make_table_referencing_note(&table_path, "LinkedNote.md");
        let table_sha_before = sha256_hex(&fs::read(&table_path).unwrap());
        let table_meta_before = fs::metadata(&table_path).unwrap();

        // 1. Renaming a note referenced by Books.sqlite -> UNSUPPORTED_TABLE_OP.
        let ren_resp: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "rename",
                "op_id": "op-ren-linked",
                "library": lib,
                "id": "doc-linked",
                "title": "MovedNote",
                "expected_sha256": note_sha
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(ren_resp["ok"], false, "ren_resp: {ren_resp}");
        assert_eq!(ren_resp["code"], "UNSUPPORTED_TABLE_OP");

        // 2. Directly deleting Books.sqlite -> UNSUPPORTED_TABLE_OP.
        let mut s = Store::open_for_tools(lib.clone()).unwrap();
        let _ = s.list();
        drop(s);
        let del_tbl: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "delete",
                "op_id": "op-del-tbl",
                "library": lib,
                "id": "Books.sqlite"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(del_tbl["ok"], false, "del_tbl: {del_tbl}");
        assert_eq!(del_tbl["code"], "UNSUPPORTED_TABLE_OP");

        // Verify disk is completely untouched.
        assert!(note_path.is_file() && !lib.join("MovedNote.md").exists());
        assert_eq!(sha256_hex(&fs::read(&note_path).unwrap()), note_sha);
        assert_eq!(sha256_hex(&fs::read(&table_path).unwrap()), table_sha_before);
        assert_eq!(fs::metadata(&table_path).unwrap().ino(), table_meta_before.ino());
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn crash_recovery_files_moved_completes_link_rewrite() {
        let lib = temp_lib("tree-f");
        let mut recovered = HashSet::new();

        let r_target: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-f-t",
                "library": lib,
                "id": "doc-f-target",
                "kind": "md",
                "title": "BeforeCrash",
                "body": "Target body\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let old_path = PathBuf::from(r_target["path"].as_str().unwrap());
        let target_sha = r_target["sha256"].as_str().unwrap().to_string();

        let r_ref: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-f-ref",
                "library": lib,
                "id": "doc-f-ref",
                "kind": "md",
                "title": "Referrer",
                "body": "Points to [Before](BeforeCrash.md) and [[BeforeCrash]].\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let ref_path = PathBuf::from(r_ref["path"].as_str().unwrap());

        let r_xml: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-f-xml",
                "library": lib,
                "id": "doc-f-xml",
                "kind": "doc",
                "title": "XmlRef",
                "body": "init"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let xml_path = PathBuf::from(r_xml["path"].as_str().unwrap());
        fs::write(
            &xml_path,
            "<title>XmlRef</title>\n<p>See <cite type=\"doc\" href=\"BeforeCrash.md\" file-type=\"docx\">BeforeCrash</cite></p>\n",
        )
        .unwrap();

        // Simulate crash in `files_moved`: rename file on disk, leave links un-rewritten, plant journal.
        let new_path = lib.join("AfterCrash.md");
        fs::rename(&old_path, &new_path).unwrap();
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-f-crash-moved".to_string(),
            doc_id: "doc-f-target".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some(target_sha.clone()),
            payload_sha256: target_sha,
            planned_path: new_path.to_string_lossy().into_owned(),
            state: JournalState::FilesMoved,
            started_at: now.clone(),
            updated_at: now,
            op: Some("rename".to_string()),
            title: Some("AfterCrash".to_string()),
            body: None,
            raw_body_sha256: None,
            source_path: Some(old_path.to_string_lossy().into_owned()),
            source_rel: Some("BeforeCrash.md".to_string()),
            planned_rel: Some("AfterCrash.md".to_string()),
            target_parent: None,
            actual_path: Some(new_path.to_string_lossy().into_owned()),
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(report.ok, "report: {report:?}");
        assert_eq!(report.recovered, 1);
        assert_eq!(report.items[0].action, "completed_files_moved");
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let ref_after = fs::read_to_string(&ref_path).unwrap();
        assert!(ref_after.contains("(AfterCrash.md)"), "ref_after: {ref_after}");
        assert!(ref_after.contains("[[AfterCrash]]"), "ref_after: {ref_after}");
        let xml_after = fs::read_to_string(&xml_path).unwrap();
        assert!(xml_after.contains("href=\"AfterCrash.md\""), "xml_after: {xml_after}");

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn tree_delete_moves_doc_to_trash_directory() {
        let lib = temp_lib("tree-g");
        let mut recovered = HashSet::new();

        let r_doc: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-g-c",
                "library": lib,
                "id": "doc-del",
                "kind": "md",
                "title": "ToDelete",
                "body": "Recoverable from trash.\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_doc["ok"], true);
        let orig_path = PathBuf::from(r_doc["path"].as_str().unwrap());
        let sha = r_doc["sha256"].as_str().unwrap().to_string();

        let r_del: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "delete",
                "op_id": "op-g-del",
                "library": lib,
                "id": "doc-del",
                "expected_sha256": sha
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(r_del["ok"], true, "del resp: {r_del}");
        assert_eq!(r_del["trashed"], true);
        let trash_path = PathBuf::from(r_del["path"].as_str().unwrap());
        assert!(!orig_path.exists());
        assert!(trash_path.is_file());
        assert!(trash_path.starts_with(lib.join(".quiet").join("trash")));
        assert_eq!(sha256_hex(&fs::read(&trash_path).unwrap()), sha);
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn tree_folder_rename_rewrites_links_and_blocks_folder_with_sqlite() {
        let lib = temp_lib("tree-folder-ren");
        let mut recovered = HashSet::new();

        let mk: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create_folder",
                "op_id": "op-mk",
                "library": lib,
                "id": "fld-a",
                "title": "TeamA"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(mk["ok"], true);

        let doc: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-doc",
                "library": lib,
                "id": "doc-child",
                "parent": "fld-a",
                "kind": "md",
                "title": "Guide",
                "body": "Guide inside TeamA.\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(doc["ok"], true);

        let ref_doc: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-ref",
                "library": lib,
                "id": "doc-ref",
                "kind": "md",
                "title": "Index",
                "body": "Read [Guide](TeamA/Guide.md) and [[TeamA/Guide]].\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let ref_path = PathBuf::from(ref_doc["path"].as_str().unwrap());

        let ren: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "rename",
                "op_id": "op-ren-fld",
                "library": lib,
                "id": "fld-a",
                "title": "TeamB"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(ren["ok"], true, "ren: {ren}");
        assert!(lib.join("TeamB/Guide.md").is_file());
        assert!(!lib.join("TeamA").exists());

        let ref_after = fs::read_to_string(&ref_path).unwrap();
        assert!(ref_after.contains("(TeamB/Guide.md)"), "ref_after: {ref_after}");
        assert!(ref_after.contains("[[TeamB/Guide]]"), "ref_after: {ref_after}");

        // Place a SQLite table inside TeamB -> renaming TeamB must now be rejected.
        make_table_referencing_note(&lib.join("TeamB/Data.sqlite"), "Guide.md");
        let blocked: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "rename",
                "op_id": "op-ren-fld-blocked",
                "library": lib,
                "id": "fld-a",
                "title": "TeamC"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(blocked["ok"], false);
        assert_eq!(blocked["code"], "UNSUPPORTED_TABLE_OP");
        assert!(lib.join("TeamB/Data.sqlite").is_file());
        assert!(!lib.join("TeamC").exists());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn crash_recovery_preparing_rename_redoes_move_and_links() {
        let lib = temp_lib("tree-prep-ren");
        let mut recovered = HashSet::new();

        let r_target: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-p-t",
                "library": lib,
                "id": "doc-p-target",
                "kind": "md",
                "title": "OrigName",
                "body": "Body stays intact\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let old_path = PathBuf::from(r_target["path"].as_str().unwrap());
        let sha = r_target["sha256"].as_str().unwrap().to_string();

        let r_ref: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-p-ref",
                "library": lib,
                "id": "doc-p-ref",
                "kind": "md",
                "title": "Ref",
                "body": "See [Orig](OrigName.md) and [[OrigName]].\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let ref_path = PathBuf::from(r_ref["path"].as_str().unwrap());

        // Plant a `preparing` rename journal (crashed before file rename).
        let new_path = lib.join("RedoneName.md");
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-p-ren-crash".to_string(),
            doc_id: "doc-p-target".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some(sha.clone()),
            payload_sha256: sha,
            planned_path: new_path.to_string_lossy().into_owned(),
            state: JournalState::Preparing,
            started_at: now.clone(),
            updated_at: now,
            op: Some("rename".to_string()),
            title: Some("RedoneName".to_string()),
            body: None,
            raw_body_sha256: None,
            source_path: Some(old_path.to_string_lossy().into_owned()),
            source_rel: Some("OrigName.md".to_string()),
            planned_rel: Some("RedoneName.md".to_string()),
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: Some(vec![("OrigName.md".to_string(), "RedoneName.md".to_string())]),
            dir_moves: Some(vec![]),
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(report.ok, "report: {report:?}");
        assert_eq!(report.recovered, 1);
        assert_eq!(report.items[0].action, "redone_preparing");
        assert!(!old_path.exists());
        assert!(new_path.is_file());
        let ref_after = fs::read_to_string(&ref_path).unwrap();
        assert!(ref_after.contains("(RedoneName.md)"), "ref_after: {ref_after}");
        assert!(ref_after.contains("[[RedoneName]]"), "ref_after: {ref_after}");
        assert!(list_journal_files(&lib).unwrap().is_empty());

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn concurrent_ten_different_docs_save_succeed_without_corruption() {
        use std::sync::Barrier;

        let lib = temp_lib("concurrent-10");
        let mut recovered = HashSet::new();
        let mut baselines: Vec<(String, String, PathBuf)> = Vec::new();

        for i in 0..10 {
            let id = format!("doc-{i:02}");
            let title = format!("Doc{i:02}");
            let resp: serde_json::Value = serde_json::from_str(&dispatch(
                &serde_json::json!({
                    "op": "create",
                    "op_id": format!("op-create-{i:02}"),
                    "library": lib,
                    "id": id,
                    "kind": "md",
                    "title": title,
                    "body": format!("# {title}\n\nInitial version {i}\n")
                })
                .to_string(),
                &mut recovered,
            ))
            .unwrap();
            assert_eq!(resp["ok"], true, "create {i}: {resp}");
            baselines.push((
                id,
                resp["sha256"].as_str().unwrap().to_string(),
                PathBuf::from(resp["path"].as_str().unwrap()),
            ));
        }

        let barrier = Arc::new(Barrier::new(10));
        let mut handles = Vec::new();
        for (i, (id, sha, _)) in baselines.iter().enumerate() {
            let b = Arc::clone(&barrier);
            let lib_c = lib.clone();
            let id_c = id.clone();
            let sha_c = sha.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                let req = serde_json::json!({
                    "request_id": format!("req-par-{i:02}"),
                    "op": "save",
                    "op_id": format!("op-save-par-{i:02}"),
                    "library": lib_c,
                    "id": id_c,
                    "kind": "md",
                    "title": format!("Doc{i:02}"),
                    "body": format!("# Doc{i:02}\n\nUpdated body for document #{i} — marker-{i:02}\n"),
                    "expected_sha256": sha_c
                })
                .to_string();
                serde_json::from_str::<serde_json::Value>(&dispatch_with_locks(
                    &req,
                    global_locks(),
                ))
                .unwrap()
            }));
        }

        for (i, h) in handles.into_iter().enumerate() {
            let resp = h.join().unwrap();
            assert_eq!(resp["ok"], true, "save {i}: {resp}");
            assert_eq!(resp["request_id"], format!("req-par-{i:02}"));
            let disk = fs::read_to_string(&baselines[i].2).unwrap();
            assert!(
                disk.contains(&format!("marker-{i:02}")),
                "doc {i} missing marker: {disk}"
            );
            assert_eq!(sha256_hex(disk.as_bytes()), resp["sha256"].as_str().unwrap());
        }

        let receipts = load_receipts(&lib).unwrap();
        for i in 0..10 {
            assert!(
                receipts.ops.contains_key(&format!("op-save-par-{i:02}")),
                "missing receipt for op-save-par-{i:02}"
            );
        }
        assert!(list_journal_files(&lib).unwrap().is_empty());
        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn concurrent_same_doc_cas_rejects_losers_without_lost_update() {
        use std::sync::Barrier;

        let lib = temp_lib("concurrent-same-doc");
        let mut recovered = HashSet::new();
        let created: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-same-create",
                "library": lib,
                "id": "doc-shared",
                "kind": "md",
                "title": "SharedNote",
                "body": "# SharedNote\n\nBaseline content\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(created["ok"], true);
        let base_sha = created["sha256"].as_str().unwrap().to_string();
        let file_path = PathBuf::from(created["path"].as_str().unwrap());

        let writers = 6usize;
        let barrier = Arc::new(Barrier::new(writers));
        let mut handles = Vec::new();
        for i in 0..writers {
            let b = Arc::clone(&barrier);
            let lib_c = lib.clone();
            let sha_c = base_sha.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                let body = format!("# SharedNote\n\nWriter {i} exclusive payload\n");
                let req = serde_json::json!({
                    "request_id": format!("req-same-{i}"),
                    "op": "save",
                    "op_id": format!("op-same-save-{i}"),
                    "library": lib_c,
                    "id": "doc-shared",
                    "kind": "md",
                    "title": "SharedNote",
                    "body": body,
                    "expected_sha256": sha_c
                })
                .to_string();
                let resp: serde_json::Value =
                    serde_json::from_str(&dispatch_with_locks(&req, global_locks())).unwrap();
                (i, resp)
            }));
        }

        let mut winners = Vec::new();
        let mut conflicts = 0usize;
        for h in handles {
            let (i, resp) = h.join().unwrap();
            assert_eq!(resp["request_id"], format!("req-same-{i}"));
            if resp["ok"] == true {
                winners.push((i, resp["sha256"].as_str().unwrap().to_string()));
            } else {
                assert_eq!(resp["code"], "CONFLICT_MODIFIED", "unexpected err: {resp}");
                conflicts += 1;
            }
        }

        assert_eq!(winners.len(), 1, "exactly one writer must win CAS");
        assert_eq!(conflicts, writers - 1, "all other writers must get CONFLICT_MODIFIED");

        let (winner_idx, winner_sha) = &winners[0];
        let disk = fs::read_to_string(&file_path).unwrap();
        assert!(
            disk.contains(&format!("Writer {winner_idx} exclusive payload")),
            "disk must hold winner {winner_idx}: {disk}"
        );
        assert_eq!(sha256_hex(disk.as_bytes()), *winner_sha);
        assert!(list_journal_files(&lib).unwrap().is_empty());
        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn concurrent_save_and_rename_complete_without_deadlock() {
        use std::sync::Barrier;

        let lib = temp_lib("concurrent-save-rename");
        let mut recovered = HashSet::new();
        let doc_a: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-sr-a",
                "library": lib,
                "id": "doc-a",
                "kind": "md",
                "title": "DocA",
                "body": "# DocA\n\nOriginal A\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let sha_a = doc_a["sha256"].as_str().unwrap().to_string();
        let path_a = PathBuf::from(doc_a["path"].as_str().unwrap());

        let doc_b: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-sr-b",
                "library": lib,
                "id": "doc-b",
                "kind": "md",
                "title": "DocB",
                "body": "# DocB\n\nOriginal B\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        let sha_b = doc_b["sha256"].as_str().unwrap().to_string();

        let barrier = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let lib1 = lib.clone();
        let h_save = thread::spawn(move || {
            b1.wait();
            let req = serde_json::json!({
                "request_id": "req-save-a",
                "op": "save",
                "op_id": "op-save-a",
                "library": lib1,
                "id": "doc-a",
                "kind": "md",
                "title": "DocA",
                "body": "# DocA\n\nSaved A concurrently\n",
                "expected_sha256": sha_a
            })
            .to_string();
            serde_json::from_str::<serde_json::Value>(&dispatch_with_locks(&req, global_locks()))
                .unwrap()
        });

        let b2 = Arc::clone(&barrier);
        let lib2 = lib.clone();
        let h_rename = thread::spawn(move || {
            b2.wait();
            let req = serde_json::json!({
                "request_id": "req-rename-b",
                "op": "rename",
                "op_id": "op-rename-b",
                "library": lib2,
                "id": "doc-b",
                "title": "DocB_Renamed",
                "expected_sha256": sha_b
            })
            .to_string();
            serde_json::from_str::<serde_json::Value>(&dispatch_with_locks(&req, global_locks()))
                .unwrap()
        });

        let r_save = h_save.join().unwrap();
        let r_rename = h_rename.join().unwrap();
        assert_eq!(r_save["ok"], true, "save A failed: {r_save}");
        assert_eq!(r_rename["ok"], true, "rename B failed: {r_rename}");
        assert!(fs::read_to_string(&path_a).unwrap().contains("Saved A concurrently"));
        assert!(!lib.join("DocB.md").exists());
        assert!(lib.join("DocB_Renamed.md").is_file());
        assert!(list_journal_files(&lib).unwrap().is_empty());
        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn multi_op_crash_recovery_handles_all_five_journals_and_cleans_stale_tmp() {
        let lib = temp_lib("multi-recover-5");
        let mut recovered = HashSet::new();
        let mut docs = Vec::new();

        for i in 0..5 {
            let r: serde_json::Value = serde_json::from_str(&dispatch(
                &serde_json::json!({
                    "op": "create",
                    "op_id": format!("op-m-init-{i}"),
                    "library": lib,
                    "id": format!("doc-m-{i}"),
                    "kind": "md",
                    "title": format!("Multi{i}"),
                    "body": format!("# Multi{i}\n\nV1-{i}\n")
                })
                .to_string(),
                &mut recovered,
            ))
            .unwrap();
            assert_eq!(r["ok"], true);
            docs.push((
                format!("doc-m-{i}"),
                PathBuf::from(r["path"].as_str().unwrap()),
                r["sha256"].as_str().unwrap().to_string(),
            ));
        }

        // Plant 5 in-flight journals spanning different crash points + 2 stale `.sidecar.tmp` files.
        let now = now_iso8601_utc();
        for (i, (doc_id, path, base_sha)) in docs.iter().enumerate() {
            let new_body = format!("# Multi{i}\n\nRecovered V2-{i}\n");
            let new_bytes = render_markdown_save_bytes(
                &lib,
                path,
                &format!("Multi{i}"),
                &new_body,
                &fs::read(path).unwrap(),
            );
            let new_sha = sha256_hex(&new_bytes);

            let state = match i {
                0 | 1 => JournalState::Preparing, // crashed BEFORE doc write
                2 => {
                    // crashed AFTER doc write, BEFORE body_committed update
                    write_bytes_atomic(path, &new_bytes).unwrap();
                    JournalState::Preparing
                }
                3 => {
                    // crashed AFTER body_committed
                    write_bytes_atomic(path, &new_bytes).unwrap();
                    JournalState::BodyCommitted
                }
                _ => {
                    // crashed AFTER committed, BEFORE journal delete
                    write_bytes_atomic(path, &new_bytes).unwrap();
                    JournalState::Committed
                }
            };

            let j = OpJournal {
                op_id: format!("op-m-crash-{i}"),
                doc_id: doc_id.clone(),
                kind: "md".to_string(),
                expected_sha256: Some(base_sha.clone()),
                payload_sha256: new_sha,
                planned_path: path.to_string_lossy().into_owned(),
                state,
                started_at: now.clone(),
                updated_at: now.clone(),
                op: Some("save".to_string()),
                title: Some(format!("Multi{i}")),
                body: Some(new_body),
                raw_body_sha256: None,
                source_path: Some(path.to_string_lossy().into_owned()),
                source_rel: Some(rel_of(&lib, path)),
                planned_rel: Some(rel_of(&lib, path)),
                target_parent: None,
                actual_path: Some(path.to_string_lossy().into_owned()),
                quiet_id: None,
                file_moves: None,
                dir_moves: None,
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
            };
            save_journal_atomic(&lib, &j).unwrap();
        }

        let stale_doc_tmp = lib.join(".Multi0.md.deadbeef.sidecar.tmp");
        let stale_ops_tmp = host_ops_dir(&lib).join(".op-x.json.deadbeef.sidecar.tmp");
        fs::write(&stale_doc_tmp, b"partial-half-written-bytes").unwrap();
        fs::write(&stale_ops_tmp, b"{\"partial\":").unwrap();

        let report = recover_library(&lib, None);
        assert!(report.ok, "report: {report:?}");
        assert_eq!(report.scanned, 5);
        assert_eq!(report.recovered, 5);
        assert_eq!(report.conflicts, 0);
        assert!(!stale_doc_tmp.exists(), "stale doc tmp must be removed");
        assert!(!stale_ops_tmp.exists(), "stale ops tmp must be removed");
        assert!(list_journal_files(&lib).unwrap().is_empty());

        for (i, (_, path, _)) in docs.iter().enumerate() {
            let content = fs::read_to_string(path).unwrap();
            assert!(
                content.contains(&format!("Recovered V2-{i}")),
                "doc {i} not recovered: {content}"
            );
        }

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn request_id_echoed_on_ok_err_and_recover() {
        let lib = temp_lib("req-id-echo");
        let r1: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "request_id": "req-ok-1",
                "op": "create",
                "op_id": "op-reqid-1",
                "library": lib,
                "id": "doc-rid",
                "kind": "md",
                "title": "ReqIdDoc",
                "body": "hello\n"
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["request_id"], "req-ok-1");

        let r2: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "request_id": "req-err-2",
                "op": "read",
                "library": lib,
                "id": "does-not-exist"
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(r2["ok"], false);
        assert_eq!(r2["code"], "NOT_FOUND");
        assert_eq!(r2["request_id"], "req-err-2");

        let r3: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "request_id": "req-rec-3",
                "op": "recover",
                "library": lib
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(r3["ok"], true);
        assert_eq!(r3["request_id"], "req-rec-3");

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn markdown_snapshot_rules_match_native_store_save() {
        let sidecar_lib = temp_lib("hist-sidecar");
        let native_lib = temp_lib("hist-native");
        let base_ms: u64 = 1_750_000_000_000;

        // 1. Sidecar: create v1 (0 snapshots).
        let c1: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-hist-c1",
                "library": sidecar_lib,
                "id": "doc-hist",
                "kind": "md",
                "title": "HistoryNote",
                "body": "# HistoryNote\n\nBody v1\n"
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(c1["ok"], true);
        let sha_v1 = c1["sha256"].as_str().unwrap().to_string();
        let disk_v1 = fs::read_to_string(c1["path"].as_str().unwrap()).unwrap();

        let map = load_id_map(&sidecar_lib).unwrap();
        let qid_sidecar = map.docs["doc-hist"].quiet_id.clone();
        assert!(
            fdl_core::versions::list(&sidecar_lib.join(INTERNAL), &qid_sidecar, false).is_empty(),
            "create must not create a history snapshot"
        );

        // Native Store: create v1 (0 snapshots).
        let mut native_store = Store::open_for_tools(native_lib.clone()).unwrap();
        let native_doc_v1 = markdown::parse_file("# HistoryNote\n\nBody v1\n", "HistoryNote", None);
        let qid_native = native_store
            .create_markdown_in(&native_doc_v1, "", None)
            .unwrap();
        assert!(native_store.versions(&qid_native).is_empty());

        // 2. Save v2 at base_ms -> snapshot #1 must equal previous version (v1), NOT v2.
        let s2: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-hist-s2",
                "library": sidecar_lib,
                "id": "doc-hist",
                "title": "HistoryNote",
                "body": "# HistoryNote\n\nBody v2\n",
                "expected_sha256": sha_v1,
                "now_ms": base_ms
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s2["ok"], true);
        let sha_v2 = s2["sha256"].as_str().unwrap().to_string();
        let disk_v2 = fs::read_to_string(s2["path"].as_str().unwrap()).unwrap();
        assert!(disk_v2.contains("Body v2"));

        let native_doc_v2 = markdown::parse_file("# HistoryNote\n\nBody v2\n", "HistoryNote", None);
        native_store
            .save_at(&qid_native, &native_doc_v2, base_ms)
            .unwrap();

        let sv1 = fdl_core::versions::list(&sidecar_lib.join(INTERNAL), &qid_sidecar, false);
        let nv1 = native_store.versions(&qid_native);
        assert_eq!(sv1.len(), 1);
        assert_eq!(nv1.len(), 1);
        assert_eq!(sv1[0].ms, base_ms);
        assert_eq!(nv1[0].ms, base_ms);
        assert!(sv1[0].name.ends_with(".md"));
        let sv1_text =
            fdl_core::versions::read(&sidecar_lib.join(INTERNAL), &qid_sidecar, &sv1[0].name, false)
                .unwrap();
        let nv1_text = native_store.version_text(&qid_native, &nv1[0].name).unwrap();
        assert_eq!(sv1_text, disk_v1, "snapshot must store pre-save v1, not v2");
        assert_eq!(sv1_text, nv1_text, "sidecar and native snapshot text must match");

        // 3. Short interval (< 300s): 299_999 ms later -> NO new snapshot in either.
        let s2b: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-hist-s2b",
                "library": sidecar_lib,
                "id": "doc-hist",
                "title": "HistoryNote",
                "body": "# HistoryNote\n\nBody v2b\n",
                "expected_sha256": sha_v2,
                "now_ms": base_ms + 299_999
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s2b["ok"], true);
        let sha_v2b = s2b["sha256"].as_str().unwrap().to_string();
        let disk_v2b = fs::read_to_string(s2b["path"].as_str().unwrap()).unwrap();

        let native_doc_v2b =
            markdown::parse_file("# HistoryNote\n\nBody v2b\n", "HistoryNote", None);
        native_store
            .save_at(&qid_native, &native_doc_v2b, base_ms + 299_999)
            .unwrap();

        assert_eq!(
            fdl_core::versions::list(&sidecar_lib.join(INTERNAL), &qid_sidecar, false).len(),
            1,
            "save within 300s must not create a second snapshot"
        );
        assert_eq!(native_store.versions(&qid_native).len(), 1);

        // 4. Unchanged body even after >= 300s -> NO new snapshot in either.
        let noop: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-hist-noop",
                "library": sidecar_lib,
                "id": "doc-hist",
                "title": "HistoryNote",
                "body": "# HistoryNote\n\nBody v2b\n",
                "expected_sha256": sha_v2b,
                "now_ms": base_ms + 600_000
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(noop["ok"], true);
        assert_eq!(noop["sha256"].as_str().unwrap(), sha_v2b);
        native_store
            .save_at(&qid_native, &native_doc_v2b, base_ms + 600_000)
            .unwrap();
        assert_eq!(
            fdl_core::versions::list(&sidecar_lib.join(INTERNAL), &qid_sidecar, false).len(),
            1,
            "identical body must not create a new snapshot"
        );
        assert_eq!(native_store.versions(&qid_native).len(), 1);

        // 5. Exactly >= 300s with changed body -> snapshot #2 records previous (v2b).
        let s3: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-hist-s3",
                "library": sidecar_lib,
                "id": "doc-hist",
                "title": "HistoryNote",
                "body": "# HistoryNote\n\nBody v3\n",
                "expected_sha256": sha_v2b,
                "now_ms": base_ms + 300_000
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s3["ok"], true);
        let native_doc_v3 = markdown::parse_file("# HistoryNote\n\nBody v3\n", "HistoryNote", None);
        native_store
            .save_at(&qid_native, &native_doc_v3, base_ms + 300_000)
            .unwrap();

        let sv2 = fdl_core::versions::list(&sidecar_lib.join(INTERNAL), &qid_sidecar, false);
        let nv2 = native_store.versions(&qid_native);
        assert_eq!(sv2.len(), 2);
        assert_eq!(nv2.len(), 2);
        let sv2_newest =
            fdl_core::versions::read(&sidecar_lib.join(INTERNAL), &qid_sidecar, &sv2[0].name, false)
                .unwrap();
        let nv2_newest = native_store.version_text(&qid_native, &nv2[0].name).unwrap();
        assert_eq!(sv2_newest, disk_v2b);
        assert_eq!(sv2_newest, nv2_newest);

        // 6. Custom `history_limit` is respected identically to Store::settings().
        let s = Store::open_for_tools(sidecar_lib.clone()).unwrap();
        let mut settings = s.settings();
        settings.set_history_limit(2);
        s.save_settings(&settings).unwrap();
        assert_eq!(Store::history_limit_in(&sidecar_lib), 2);
        let sha_v3 = s3["sha256"].as_str().unwrap().to_string();
        let s4: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-hist-s4",
                "library": sidecar_lib,
                "id": "doc-hist",
                "title": "HistoryNote",
                "body": "# HistoryNote\n\nBody v4\n",
                "expected_sha256": sha_v3,
                "now_ms": base_ms + 600_000
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s4["ok"], true);
        let sv3 = fdl_core::versions::list(&sidecar_lib.join(INTERNAL), &qid_sidecar, false);
        assert_eq!(sv3.len(), 2, "custom history_limit=2 must trim oldest snapshot");

        let _ = fs::remove_dir_all(&sidecar_lib);
        let _ = fs::remove_dir_all(&native_lib);
    }

    #[test]
    fn markdown_restore_and_continue_editing_keeps_continuous_chain() {
        let lib = temp_lib("hist-restore-chain");
        let t1: u64 = 1_750_000_000_000;

        // 1. Create doc with v1, then save v2 (snapshot v1) and v2_cur (snapshot v2).
        let c1: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-rc-1",
                "library": lib,
                "id": "doc-rc",
                "kind": "md",
                "title": "RestoreChain",
                "body": "Version ONE content\n"
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(c1["ok"], true);
        let doc_path = PathBuf::from(c1["path"].as_str().unwrap());
        let v1_disk = fs::read_to_string(&doc_path).unwrap();
        let sha_v1 = c1["sha256"].as_str().unwrap().to_string();

        let s2: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-rc-2",
                "library": lib,
                "id": "doc-rc",
                "title": "RestoreChain",
                "body": "Version TWO content\n",
                "expected_sha256": sha_v1,
                "now_ms": t1
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s2["ok"], true);
        let v2_disk = fs::read_to_string(&doc_path).unwrap();
        let sha_v2 = s2["sha256"].as_str().unwrap().to_string();

        let s2b: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-rc-3",
                "library": lib,
                "id": "doc-rc",
                "title": "RestoreChain",
                "body": "Version TWO-CURRENT content\n",
                "expected_sha256": sha_v2,
                "now_ms": t1 + 305_000
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s2b["ok"], true);
        let v2_cur_disk = fs::read_to_string(&doc_path).unwrap();

        let qid = load_id_map(&lib).unwrap().docs["doc-rc"].quiet_id.clone();
        let before_restore = fdl_core::versions::list(&lib.join(INTERNAL), &qid, false);
        assert_eq!(before_restore.len(), 2);
        let snap_v1_name = before_restore[1].name.clone();
        let snap_v2_name = before_restore[0].name.clone();
        assert_eq!(
            fdl_core::versions::read(&lib.join(INTERNAL), &qid, &snap_v1_name, false).unwrap(),
            v1_disk
        );
        assert_eq!(
            fdl_core::versions::read(&lib.join(INTERNAL), &qid, &snap_v2_name, false).unwrap(),
            v2_disk
        );

        // 2. Restore to v1 via native fdl_core::Store::restore_version + save.
        let mut store = Store::open_for_tools(lib.clone()).unwrap();
        let restored_doc = store.restore_version(&qid, &snap_v1_name).unwrap();
        store.save(&qid, &restored_doc).unwrap();
        assert_eq!(fs::read_to_string(&doc_path).unwrap(), v1_disk);

        // Verify pre-restore content was preserved as a forced snapshot.
        let after_restore = store.versions(&qid);
        assert_eq!(after_restore.len(), 3);
        let restore_ms = after_restore[0].ms;
        assert_eq!(store.version_text(&qid, &after_restore[0].name).unwrap(), v2_cur_disk);

        // 3. Read restored baseline via sidecar, then edit & save v3 >= 300s after restore.
        let r_restored: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "read",
                "library": lib,
                "id": "doc-rc"
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(r_restored["ok"], true);
        let sha_restored = r_restored["sha256"].as_str().unwrap().to_string();

        let s3: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-rc-4",
                "library": lib,
                "id": "doc-rc",
                "title": "RestoreChain",
                "body": "Version THREE content\n",
                "expected_sha256": sha_restored,
                "now_ms": restore_ms + 305_000
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s3["ok"], true);
        assert!(fs::read_to_string(&doc_path).unwrap().contains("Version THREE content"));

        // 4. Verify complete unbroken chain: newest snapshot = v1 (overwritten by v3),
        //    followed by v2_cur (before restore), v2, v1.
        let store_after = Store::open_for_tools(lib.clone()).unwrap();
        let chain = store_after.versions(&qid);
        assert_eq!(chain.len(), 4);
        assert_eq!(store_after.version_text(&qid, &chain[0].name).unwrap(), v1_disk);
        assert_eq!(store_after.version_text(&qid, &chain[1].name).unwrap(), v2_cur_disk);
        assert_eq!(store_after.version_text(&qid, &chain[2].name).unwrap(), v2_disk);
        assert_eq!(store_after.version_text(&qid, &chain[3].name).unwrap(), v1_disk);
        // Verify monotonic descending timestamps and non-empty continuous diffs.
        assert!(chain[0].ms > chain[1].ms && chain[1].ms > chain[2].ms && chain[2].ms > chain[3].ms);
        let diff_v1_to_v3 = store_after.version_diff(&qid, &chain[0].name, None).unwrap();
        assert!(diff_v1_to_v3.iter().any(|l| l.text.contains("Version ONE") && l.kind == fdl_core::diff::Kind::Removed));
        assert!(diff_v1_to_v3.iter().any(|l| l.text.contains("Version THREE") && l.kind == fdl_core::diff::Kind::Added));

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn markdown_snapshot_survives_title_rename_save() {
        let lib = temp_lib("hist-rename-save");
        let t1: u64 = 1_750_000_000_000;

        let c1: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "create",
                "op_id": "op-hr-1",
                "library": lib,
                "id": "doc-hr",
                "kind": "md",
                "title": "OldTitle",
                "body": "Initial draft\n"
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(c1["ok"], true);
        let v1_disk = fs::read_to_string(c1["path"].as_str().unwrap()).unwrap();
        let sha_v1 = c1["sha256"].as_str().unwrap().to_string();

        // Save with title rename (slow path -> Store::save_at).
        let s2: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-hr-2",
                "library": lib,
                "id": "doc-hr",
                "title": "NewTitle",
                "body": "Second draft\n",
                "expected_sha256": sha_v1,
                "now_ms": t1
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s2["ok"], true);
        assert!(s2["path"].as_str().unwrap().ends_with("NewTitle.md"));
        let v2_disk = fs::read_to_string(s2["path"].as_str().unwrap()).unwrap();
        let sha_v2 = s2["sha256"].as_str().unwrap().to_string();

        // Follow-up fast-path save >= 300s later appends to the same quiet_id history.
        let s3: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-hr-3",
                "library": lib,
                "id": "doc-hr",
                "title": "NewTitle",
                "body": "Third draft\n",
                "expected_sha256": sha_v2,
                "now_ms": t1 + 305_000
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(s3["ok"], true);

        let qid = load_id_map(&lib).unwrap().docs["doc-hr"].quiet_id.clone();
        let store = Store::open_for_tools(lib.clone()).unwrap();
        let versions = store.versions(&qid);
        assert_eq!(versions.len(), 2);
        assert_eq!(store.version_text(&qid, &versions[0].name).unwrap(), v2_disk);
        assert_eq!(store.version_text(&qid, &versions[1].name).unwrap(), v1_disk);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn init_library_initializes_plain_folder_so_existing_md_can_be_saved() {
        let lib = temp_lib("init-plain");
        let md_path = lib.join("B.md");
        fs::write(&md_path, "# B\n\nInitial plain folder body.\n").unwrap();
        assert!(!library_initialized(&lib));

        let init_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "init_library",
                "library": lib
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(init_res["ok"], true);
        assert!(library_initialized(&lib));

        let sha_before = sha256_hex(&fs::read(&md_path).unwrap());
        let mut store = Store::open_for_tools(lib.clone()).unwrap();
        let doc_id = store
            .list()
            .into_iter()
            .find(|e| e.title == "B")
            .expect("B.md should be listed")
            .id;
        let save_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "save",
                "op_id": "op-init-plain-save",
                "library": lib,
                "id": doc_id,
                "body": "# B\n\nEdited plain folder body.\n",
                "expected_sha256": sha_before
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(save_res["ok"], true, "save after init_library failed: {save_res}");
        assert!(fs::read_to_string(&md_path)
            .unwrap()
            .contains("Edited plain folder body."));

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn import_paths_supports_markdown_docxml_folder_and_rejects_csv_and_empty() {
        let lib = temp_lib("import-paths-lib");
        let src = temp_lib("import-paths-src");
        let _ = dispatch_with_locks(
            &serde_json::json!({ "op": "init_library", "library": lib }).to_string(),
            global_locks(),
        );

        let md_file = src.join("ExternalNote.md");
        fs::write(&md_file, "Imported markdown paragraph.\n").unwrap();
        let xml_file = src.join("ExternalDoc.xml");
        fs::write(&xml_file, "<title>ExternalDoc</title>\n<p>Imported XML body.</p>\n").unwrap();
        let sub_dir = src.join("ImportPack");
        fs::create_dir_all(sub_dir.join("Nested")).unwrap();
        fs::write(sub_dir.join("Alpha.md"), "Alpha body.\n").unwrap();
        fs::write(sub_dir.join("Nested").join("Beta.md"), "Beta body.\n").unwrap();
        let empty_dir = src.join("EmptyPack");
        fs::create_dir_all(&empty_dir).unwrap();
        let csv_file = src.join("Data.csv");
        fs::write(&csv_file, "a,b\n1,2\n").unwrap();

        let md_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "import_paths",
                "library": lib,
                "import_kind": "markdown",
                "paths": [md_file]
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(md_res["ok"], true, "markdown import failed: {md_res}");
        assert_eq!(md_res["imported_count"], 1);
        assert!(lib.join("ExternalNote.md").is_file());

        let xml_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "import_paths",
                "library": lib,
                "import_kind": "docxml",
                "paths": [xml_file]
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(xml_res["ok"], true, "docxml import failed: {xml_res}");
        assert_eq!(xml_res["imported_count"], 1);
        assert!(lib.join("ExternalDoc.xml").is_file());

        let folder_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "import_paths",
                "library": lib,
                "import_kind": "folder",
                "paths": [sub_dir]
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(folder_res["ok"], true, "folder import failed: {folder_res}");
        assert_eq!(folder_res["imported_count"], 2);
        assert!(lib.join("ImportPack").join("Alpha.md").is_file());
        assert!(lib.join("ImportPack").join("Nested").join("Beta.md").is_file());

        let empty_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "import_paths",
                "library": lib,
                "import_kind": "folder",
                "paths": [empty_dir]
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(empty_res["ok"], false);
        assert_eq!(empty_res["code"], "INVALID_FORMAT");

        let csv_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
            &serde_json::json!({
                "op": "import_paths",
                "library": lib,
                "import_kind": "csv",
                "paths": [csv_file]
            })
            .to_string(),
            global_locks(),
        ))
        .unwrap();
        assert_eq!(csv_res["ok"], false);
        assert_eq!(csv_res["code"], "UNSUPPORTED_TABLE_OP");

        let _ = fs::remove_dir_all(&lib);
        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn create_returns_rel_and_rejects_readonly_library_without_stale_journal() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let lib = temp_lib("readonly-create");
            let _ = dispatch_with_locks(
                &serde_json::json!({ "op": "init_library", "library": lib }).to_string(),
                global_locks(),
            );

            let ok_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
                &serde_json::json!({
                    "op": "save",
                    "op_id": "op-rel-check",
                    "library": lib,
                    "id": "doc-rel-1",
                    "kind": "md",
                    "title": "RelCheck",
                    "body": "hello\n"
                })
                .to_string(),
                global_locks(),
            ))
            .unwrap();
            assert_eq!(ok_res["ok"], true);
            assert_eq!(ok_res["rel"], "RelCheck.md");

            fs::set_permissions(&lib, fs::Permissions::from_mode(0o500)).unwrap();
            let fail_res: serde_json::Value = serde_json::from_str(&dispatch_with_locks(
                &serde_json::json!({
                    "op": "save",
                    "op_id": "op-ro-fail",
                    "library": lib,
                    "id": "doc-ro-1",
                    "kind": "md",
                    "title": "Blocked",
                    "body": "blocked\n"
                })
                .to_string(),
                global_locks(),
            ))
            .unwrap();
            fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();

            assert_eq!(fail_res["ok"], false);
            assert_eq!(fail_res["code"], "IO_ERROR");
            assert!(!lib.join("Blocked.md").exists());
            assert!(list_journal_files(&lib).unwrap().is_empty());

            let _ = fs::remove_dir_all(&lib);
        }
    }

    #[test]
    fn gate1_preparing_replay_uses_frozen_baseline_and_blocks_rebaseline() {
        let lib = temp_lib("gate1-frozen-baseline");
        let mut recovered = HashSet::new();

        let created: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "g1-create",
                "library": lib,
                "id": "doc-g1",
                "kind": "md",
                "title": "Gate1Doc",
                "body": "# Gate1Doc\n\nVersion V1.\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(created["ok"], true);
        let sha_v1 = created["sha256"].as_str().unwrap().to_string();
        let doc_path = PathBuf::from(created["path"].as_str().unwrap());

        let draft_body = "# Gate1Doc\n\nStale Draft.\n";
        let draft_sha = compute_planned_sha256(
            &lib,
            &doc_path,
            ReqKind::Md,
            "Gate1Doc",
            draft_body,
            Some("# Gate1Doc\n\nVersion V1.\n"),
        );
        let journal = OpJournal {
            op_id: "g1-save-op".to_string(),
            doc_id: "doc-g1".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some(sha_v1.clone()),
            payload_sha256: draft_sha,
            planned_path: doc_path.to_string_lossy().into_owned(),
            state: JournalState::Preparing,
            started_at: now_iso8601_utc(),
            updated_at: now_iso8601_utc(),
            op: Some("save".to_string()),
            title: Some("Gate1Doc".to_string()),
            body: Some(draft_body.to_string()),
            raw_body_sha256: Some(sha256_hex(draft_body.as_bytes())),
            source_path: Some(doc_path.to_string_lossy().into_owned()),
            source_rel: Some("Gate1Doc.md".to_string()),
            planned_rel: Some("Gate1Doc.md".to_string()),
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &journal).unwrap();

        // External tool updates disk to V2.
        let v2_content = "# Gate1Doc\n\nExternal V2.\n";
        fs::write(&doc_path, v2_content).unwrap();
        let sha_v2 = sha256_hex(v2_content.as_bytes());

        // Simulate sidecar restart: explicit recover + replay (both original V1 and attempted re-baseline V2).
        let rec: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({ "op": "recover", "library": lib }).to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(rec["ok"], false);
        assert_eq!(rec["conflicts"], 1);
        assert_eq!(rec["code"], "CONFLICT_MODIFIED");

        let replay_v1: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "save",
                "op_id": "g1-save-op",
                "library": lib,
                "id": "doc-g1",
                "title": "Gate1Doc",
                "body": draft_body,
                "expected_sha256": sha_v1
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(replay_v1["ok"], false);
        assert_eq!(replay_v1["code"], "CONFLICT_MODIFIED");

        // Even if a buggy caller tries to re-baseline the same op_id with V2, reject!
        let replay_v2: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "save",
                "op_id": "g1-save-op",
                "library": lib,
                "id": "doc-g1",
                "title": "Gate1Doc",
                "body": draft_body,
                "expected_sha256": sha_v2
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(replay_v2["ok"], false);
        assert_eq!(replay_v2["code"], "CONFLICT_MODIFIED");

        // Disk stays V2 and preparing journal with draft is preserved.
        assert_eq!(fs::read_to_string(&doc_path).unwrap(), v2_content);
        let kept = load_journal(&journal_path(&lib, "g1-save-op")).unwrap().unwrap();
        assert_eq!(kept.expected_sha256.as_deref(), Some(sha_v1.as_str()));
        assert_eq!(kept.body.as_deref(), Some(draft_body));

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn gate2_verify_disk_readback_rejects_mismatch() {
        let lib = temp_lib("gate2-readback");
        fs::create_dir_all(&lib).unwrap();
        let file = lib.join("Readback.md");
        fs::write(&file, "actual tampered content\n").unwrap();
        let expected_sha = sha256_hex(b"expected content\n");

        let err = verify_disk_readback("save", "op-g2", "doc-g2", &file, &expected_sha)
            .expect_err("readback mismatch must fail");
        assert_eq!(err.code, "WRITE_VERIFY_FAILED");

        let ok_sha = sha256_hex(b"actual tampered content\n");
        let verified = verify_disk_readback("save", "op-g2", "doc-g2", &file, &ok_sha).unwrap();
        assert_eq!(verified, ok_sha);

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn gate3_sqlite_and_wal_shm_companions_are_protected_and_untouched() {
        let lib = temp_lib("gate3-sqlite-wal-shm");
        let mut recovered = HashSet::new();

        // Create a real SQLite table + unrelated note + folder containing table.
        let note_res: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "create",
                "op_id": "g3-note",
                "library": lib,
                "id": "note-1",
                "kind": "md",
                "title": "RegularNote",
                "body": "# RegularNote\n\nSafe to rename.\n"
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(note_res["ok"], true);
        let note_sha = note_res["sha256"].as_str().unwrap().to_string();

        let table_dir = lib.join("DataFolder");
        fs::create_dir_all(&table_dir).unwrap();
        let table_path = table_dir.join("Items.sqlite");
        make_table_referencing_note(&table_path, "Other.md");
        // Put companion WAL / SHM files beside it.
        let wal_path = table_dir.join("Items.sqlite-wal");
        let shm_path = table_dir.join("Items.sqlite-shm");
        fs::write(&wal_path, b"simulated-wal-bytes-do-not-touch").unwrap();
        fs::write(&shm_path, b"simulated-shm-bytes-do-not-touch").unwrap();

        let sha_db_before = sha256_hex(&fs::read(&table_path).unwrap());
        let sha_wal_before = sha256_hex(&fs::read(&wal_path).unwrap());
        let sha_shm_before = sha256_hex(&fs::read(&shm_path).unwrap());

        // Rename / move / delete on .sqlite, -wal, -shm, and containing folder must all return UNSUPPORTED_TABLE_OP.
        for target in [
            "DataFolder/Items.sqlite",
            "DataFolder/Items.sqlite-wal",
            "DataFolder/Items.sqlite-shm",
            "DataFolder",
        ] {
            for op_req in [
                serde_json::json!({ "op": "rename", "library": lib, "id": target, "title": "Renamed", "expected_sha256": sha_db_before }),
                serde_json::json!({ "op": "move", "library": lib, "id": target, "parent": "", "expected_sha256": sha_db_before }),
                serde_json::json!({ "op": "delete", "library": lib, "id": target }),
                serde_json::json!({ "op": "duplicate", "library": lib, "id": target }),
            ] {
                let res: serde_json::Value =
                    serde_json::from_str(&dispatch(&op_req.to_string(), &mut recovered)).unwrap();
                assert_eq!(res["ok"], false, "expected failure for {op_req}");
                assert_eq!(res["code"], "UNSUPPORTED_TABLE_OP", "wrong code for {op_req}: {res}");
            }
        }

        // Direct save/read on .sqlite / -wal / -shm must also return UNSUPPORTED_TABLE_OP.
        for target in [
            "DataFolder/Items.sqlite",
            "DataFolder/Items.sqlite-wal",
            "DataFolder/Items.sqlite-shm",
        ] {
            let save_res: serde_json::Value = serde_json::from_str(&dispatch(
                &serde_json::json!({
                    "op": "save",
                    "library": lib,
                    "id": target,
                    "body": "corrupt",
                    "expected_sha256": sha_db_before
                })
                .to_string(),
                &mut recovered,
            ))
            .unwrap();
            assert_eq!(save_res["code"], "UNSUPPORTED_TABLE_OP");
        }

        // Defense-in-depth: write_bytes_atomic & remove_file_durable must reject SQLite + companions.
        assert!(write_bytes_atomic(&table_path, b"bad").is_err());
        assert!(write_bytes_atomic(&wal_path, b"bad").is_err());
        assert!(write_bytes_atomic(&shm_path, b"bad").is_err());
        assert!(remove_file_durable(&table_path).is_err());
        assert!(remove_file_durable(&wal_path).is_err());
        assert!(remove_file_durable(&shm_path).is_err());

        // Renaming an unrelated note triggers find_table_references -> must NOT touch .sqlite/-wal/-shm!
        let ren_note: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "rename",
                "op_id": "g3-ren-note",
                "library": lib,
                "id": "note-1",
                "title": "RegularNoteRenamed",
                "expected_sha256": note_sha
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();
        assert_eq!(ren_note["ok"], true, "unrelated note rename failed: {ren_note}");

        assert_eq!(sha256_hex(&fs::read(&table_path).unwrap()), sha_db_before);
        assert_eq!(sha256_hex(&fs::read(&wal_path).unwrap()), sha_wal_before);
        assert_eq!(sha256_hex(&fs::read(&shm_path).unwrap()), sha_shm_before);

        let _ = fs::remove_dir_all(&lib);
    }

    #[cfg(unix)]
    #[test]
    fn init_library_rejects_unreadable_directory_with_permission_denied() {
        use std::os::unix::fs::PermissionsExt;
        let lib = temp_lib("unreadable-init");
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o000)).unwrap();

        let mut recovered = HashSet::new();
        let res: serde_json::Value = serde_json::from_str(&dispatch(
            &serde_json::json!({
                "op": "init_library",
                "library": lib
            })
            .to_string(),
            &mut recovered,
        ))
        .unwrap();

        let _ = fs::set_permissions(&lib, fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&lib);

        assert_eq!(res["ok"], false);
        assert_eq!(res["code"], "PERMISSION_DENIED");
    }
}
