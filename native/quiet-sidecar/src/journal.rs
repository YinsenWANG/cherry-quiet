use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fdl_core::store::INTERNAL;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const HOST_OPS_DIR: &str = "host-ops";
pub const OP_RECEIPTS_FILE: &str = "sidecar-op-receipts.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    Preparing,
    BodyCommitted,
    FilesMoved,
    Copying,
    LinksRewritten,
    AssetCopied,
    ReferenceWritten,
    Committed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicatePlanItem {
    pub rel: String,
    pub id: String,
    pub kind: String,
    pub dest_rel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DuplicateCompletedItem {
    pub source_rel: String,
    pub source_id: String,
    pub dest_rel: String,
    pub dest_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub completed_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DuplicateJournalFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_items: Option<Vec<DuplicatePlanItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_items: Option<Vec<DuplicateCompletedItem>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DuplicateResultFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_root_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_items: Option<Vec<DuplicateCompletedItem>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetJournalFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_rel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_deduplicated: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetResultFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_rel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_rel_asset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deduplicated: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpJournal {
    pub op_id: String,
    pub doc_id: String,
    pub kind: String,
    pub expected_sha256: Option<String>,
    pub payload_sha256: String,
    pub planned_path: String,
    pub state: JournalState,
    pub started_at: String,
    pub updated_at: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_body_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_rel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_rel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_moves: Option<Vec<(String, String)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_moves: Option<Vec<(String, String)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewritten_docs: Option<Vec<String>>,
    #[serde(flatten, default)]
    pub asset: AssetJournalFields,
    #[serde(flatten, default)]
    pub duplicate: DuplicateJournalFields,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct OpReceipts {
    pub version: u32,
    #[serde(default)]
    pub ops: BTreeMap<String, OpReceipt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpReceipt {
    pub op_id: String,
    pub doc_id: String,
    pub kind: String,
    pub expected_sha256: Option<String>,
    pub payload_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_body_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewritten_docs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trashed: Option<bool>,
    #[serde(flatten, default)]
    pub asset: AssetResultFields,
    #[serde(flatten, default)]
    pub duplicate: DuplicateResultFields,
    pub path: String,
    pub sha256: String,
    pub committed_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecoveryItem {
    pub op_id: String,
    pub doc_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_state: Option<JournalState>,
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewritten_docs: Option<Vec<String>>,
    #[serde(flatten)]
    pub asset: AssetResultFields,
    #[serde(flatten)]
    pub duplicate: DuplicateResultFields,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecoveryReport {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<&'static str>,
    pub library: String,
    pub scanned: usize,
    pub recovered: usize,
    pub conflicts: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    pub items: Vec<RecoveryItem>,
}

pub fn host_ops_dir(library: &Path) -> PathBuf {
    library.join(INTERNAL).join(HOST_OPS_DIR)
}

pub fn journal_path(library: &Path, op_id: &str) -> PathBuf {
    host_ops_dir(library).join(format!("{op_id}.json"))
}

pub fn receipts_path(library: &Path) -> PathBuf {
    library.join(INTERNAL).join(OP_RECEIPTS_FILE)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Format current UTC wall-clock time as RFC 3339 / ISO-8601 (`YYYY-MM-DDTHH:MM:SS.mmmZ`)
/// without external date crates.
pub fn now_iso8601_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();

    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub const SIDECAR_TMP_SUFFIX: &str = ".sidecar.tmp";

/// Atomic file write: hidden exclusive temp file in same directory -> write_all -> fsync file
/// -> rename -> fsync parent directory. Cleans up temp file on error.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if crate::tree::is_sqlite_path(path) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to write protected SQLite table or companion file: {}",
                path.display()
            ),
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let leading = if file_name.starts_with('.') { "" } else { "." };
    let tmp = parent.join(format!(
        "{leading}{file_name}.{}{SIDECAR_TMP_SUFFIX}",
        Uuid::new_v4()
    ));

    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Remove stale sidecar temp files left behind by a mid-write crash (`kill -9`).
/// Caller must hold the library write lock so no live write's temp file can be touched.
pub fn cleanup_stale_tmp_files(library: &Path) -> usize {
    if !library.is_dir() {
        return 0;
    }
    let mut removed = 0usize;
    cleanup_stale_tmp_dir(library, false, false, &mut removed);
    removed
}

fn cleanup_stale_tmp_dir(dir: &Path, in_internal: bool, in_assets: bool, removed: &mut usize) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if ft.is_dir() {
            if name == ".git" || name == ".trash" {
                continue;
            }
            let child_internal = in_internal || name == INTERNAL;
            let child_assets = in_assets || name == ".assets";
            cleanup_stale_tmp_dir(&path, child_internal, child_assets, removed);
        } else if ft.is_file() {
            let is_stale_tmp = name.ends_with(SIDECAR_TMP_SUFFIX)
                || (in_internal && name.ends_with(".tmp"))
                || (in_assets && name.starts_with(".import-") && name.ends_with(".tmp"));
            if is_stale_tmp && remove_file_durable(&path).is_ok() {
                *removed += 1;
            }
        }
    }
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("serialize json: {e}")))?;
    write_bytes_atomic(path, &bytes)
}

/// Remove a file and fsync its parent directory on Unix. Treats NotFound as success.
pub fn remove_file_durable(path: &Path) -> io::Result<()> {
    if crate::tree::is_sqlite_path(path) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to delete protected SQLite table or companion file: {}",
                path.display()
            ),
        ));
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

pub fn save_journal_atomic(library: &Path, journal: &OpJournal) -> io::Result<PathBuf> {
    let path = journal_path(library, &journal.op_id);
    write_json_atomic(&path, journal)?;
    Ok(path)
}

pub fn load_journal(path: &Path) -> io::Result<Option<OpJournal>> {
    match fs::read(path) {
        Ok(bytes) => {
            let j = serde_json::from_slice::<OpJournal>(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to parse journal {}: {e}", path.display()),
                )
            })?;
            Ok(Some(j))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn list_journal_files(library: &Path) -> io::Result<Vec<PathBuf>> {
    let dir = host_ops_dir(library);
    let entries = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };

    let mut files = Vec::new();
    for entry_res in entries {
        let entry = entry_res?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".json") && !name.ends_with(".tmp") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

pub fn load_receipts(library: &Path) -> io::Result<OpReceipts> {
    let path = receipts_path(library);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<OpReceipts>(&bytes).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse {}: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(OpReceipts {
            version: 1,
            ops: BTreeMap::new(),
        }),
        Err(e) => Err(e),
    }
}

pub fn record_receipt_atomic(library: &Path, receipt: OpReceipt) -> io::Result<()> {
    let lib_locks = crate::locks::global_locks().library(library);
    let _guard = lib_locks
        .receipts_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut receipts = load_receipts(library)?;
    receipts.version = 1;
    receipts.ops.insert(receipt.op_id.clone(), receipt);
    write_json_atomic(&receipts_path(library), &receipts)
}

pub fn validate_op_id(raw: Option<&str>) -> Result<String, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(Uuid::new_v4().to_string()),
        Some(s) => {
            if s == "."
                || s == ".."
                || s.contains("..")
                || s.contains('/')
                || s.contains('\\')
                || s.contains('\0')
            {
                return Err(format!(
                    "invalid `op_id` {s:?}: must be a safe single filename component"
                ));
            }
            Ok(s.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_utc_format_is_valid() {
        let ts = now_iso8601_utc();
        assert_eq!(ts.len(), 24, "unexpected timestamp format: {ts}");
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
        assert_eq!(&ts[13..14], ":");
        assert_eq!(&ts[16..17], ":");
        assert_eq!(&ts[19..20], ".");
    }

    #[test]
    fn minimal_handcrafted_journal_deserializes() {
        let raw = r#"{
            "op_id": "op-1",
            "doc_id": "doc-1",
            "kind": "md",
            "expected_sha256": null,
            "payload_sha256": "abc123",
            "planned_path": "/tmp/lib/doc.md",
            "state": "body_committed",
            "started_at": "2026-12-02T01:00:00.000Z",
            "updated_at": "2026-12-02T01:00:01.000Z"
        }"#;
        let j: OpJournal = serde_json::from_str(raw).expect("deserialize minimal journal");
        assert_eq!(j.op_id, "op-1");
        assert_eq!(j.state, JournalState::BodyCommitted);
        assert!(j.expected_sha256.is_none());
        assert!(j.body.is_none());
    }

    #[test]
    fn op_id_validation_rejects_traversal() {
        assert!(validate_op_id(Some("op-123_abc")).is_ok());
        assert!(validate_op_id(Some("../escape")).is_err());
        assert!(validate_op_id(Some("a/b")).is_err());
        assert!(validate_op_id(Some(r"a\b")).is_err());
        assert!(validate_op_id(None).is_ok());
    }
}
