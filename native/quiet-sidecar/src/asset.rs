use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use fdl_core::model::{Block, BlockKind, FileBlock, FileView, RichText};
use fdl_core::paths;
use fdl_core::store::{ASSETS, DocKind, INTERNAL, Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::journal::{
    AssetJournalFields, AssetResultFields, JournalState, OpJournal, OpReceipt, RecoveryItem,
    journal_path, load_journal, load_receipts, now_iso8601_utc, record_receipt_atomic,
    remove_file_durable, save_journal_atomic, sha256_hex, validate_op_id, write_bytes_atomic,
    write_json_atomic,
};
use crate::tree::{self, ResolvedEntry};
use crate::{OkResponse, Request, SidecarError, library_initialized, rel_of, resolve_journal_path};

/// Hard single-file upload limit: 100 MiB (104,857,600 bytes).
pub const MAX_ASSET_BYTES: u64 = 100 * 1024 * 1024;

const ASSET_INDEX_FILE: &str = "sidecar-assets.json";
const HASH_PREFIX_LEN: usize = 16;
const STREAM_BUF_SIZE: usize = 64 * 1024;

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "avif", "ico",
];

#[derive(Debug, Default, Serialize, Deserialize)]
struct AssetIndex {
    version: u32,
    #[serde(default)]
    by_sha256: BTreeMap<String, AssetIndexEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AssetIndexEntry {
    rel: String,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_name: Option<String>,
}

fn asset_index_path(library: &Path) -> PathBuf {
    library.join(INTERNAL).join(ASSET_INDEX_FILE)
}

fn load_asset_index(library: &Path) -> Result<AssetIndex, SidecarError> {
    let path = asset_index_path(library);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<AssetIndex>(&bytes)
            .map_err(|e| SidecarError::io(format!("failed to parse {}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(AssetIndex {
            version: 1,
            by_sha256: BTreeMap::new(),
        }),
        Err(e) => Err(SidecarError::io(format!(
            "failed to read {}: {e}",
            path.display()
        ))),
    }
}

fn record_asset_index_entry(
    library: &Path,
    sha256: &str,
    rel: &str,
    size: u64,
    original_name: Option<&str>,
) -> Result<(), SidecarError> {
    let lib_locks = crate::locks::global_locks().library(library);
    let _guard = lib_locks
        .asset_index_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut index = load_asset_index(library)?;
    index.version = 1;
    index.by_sha256.insert(
        sha256.to_ascii_lowercase(),
        AssetIndexEntry {
            rel: rel.to_string(),
            size,
            original_name: original_name.map(str::to_string),
        },
    );
    write_json_atomic(&asset_index_path(library), &index)
        .map_err(|e| SidecarError::io(format!("write asset index: {e}")))
}

pub(crate) fn is_asset_journal(journal: &OpJournal) -> bool {
    matches!(journal.op.as_deref(), Some("import_asset"))
        || matches!(
            journal.state,
            JournalState::AssetCopied | JournalState::ReferenceWritten
        )
}

fn is_image_filename(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.as_str()))
}

fn encode_markdown_link_target(s: &str) -> String {
    s.replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29")
}

fn escape_markdown_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Strictly validate a caller-provided source path before opening it.
/// Rejects NUL/control characters and `..` traversal segments.
fn validate_source_path(raw: &str) -> Result<PathBuf, SidecarError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SidecarError::invalid("`source_path` must not be empty"));
    }
    if trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
        return Err(SidecarError::invalid_path(
            "`source_path` contains invalid control characters",
        ));
    }
    if trimmed.contains("..") {
        let p = Path::new(trimmed);
        if p.components().any(|c| matches!(c, Component::ParentDir))
            || trimmed.split(['/', '\\']).any(|seg| seg == "..")
        {
            return Err(SidecarError::invalid_path(format!(
                "refusing path traversal in `source_path`: {trimmed:?}"
            )));
        }
    }
    Ok(PathBuf::from(trimmed))
}

/// Strictly reject path-escape attempts in an explicit `filename`, then apply
/// defense-in-depth sanitization (removing separators, `..`, control chars, leading dots).
fn validate_and_sanitize_filename(
    explicit: Option<&str>,
    source_path: &Path,
) -> Result<String, SidecarError> {
    let raw = match explicit {
        Some(raw_name) => {
            if raw_name.trim().is_empty() {
                return Err(SidecarError::invalid_path(
                    "`filename` must not be empty when provided",
                ));
            }
            if raw_name.contains('\0')
                || raw_name.contains('/')
                || raw_name.contains('\\')
                || raw_name.contains("..")
                || raw_name == "."
                || raw_name.chars().any(|c| c.is_control())
            {
                return Err(SidecarError::invalid_path(format!(
                    "unsafe `filename` {raw_name:?}: path separators, `..`, and control characters are forbidden"
                )));
            }
            raw_name.to_string()
        }
        None => {
            let Some(name_os) = source_path.file_name() else {
                return Err(SidecarError::invalid_path(format!(
                    "cannot derive filename from `source_path`: {}",
                    source_path.display()
                )));
            };
            let name = name_os.to_string_lossy().into_owned();
            if name == "." || name == ".." || name.contains('\0') {
                return Err(SidecarError::invalid_path(format!(
                    "unsafe derived filename {name:?}"
                )));
            }
            name
        }
    };

    sanitize_asset_filename(&raw).ok_or_else(|| {
        SidecarError::invalid_path(format!("filename {raw:?} cannot be sanitized into a safe name"))
    })
}

/// Defense-in-depth filename sanitizer: strips separators, `..`, control chars,
/// leading dots, and platform-reserved characters while keeping readable stem + extension.
pub(crate) fn sanitize_asset_filename(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '\0'))
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();

    let mut collapsed = cleaned;
    while collapsed.contains("..") {
        collapsed = collapsed.replace("..", "_");
    }

    let trimmed = collapsed.trim().trim_matches('.');
    if trimmed.is_empty() {
        return None;
    }

    let p = Path::new(trimmed);
    let raw_ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.len() <= 16 && e.chars().all(|c| c.is_ascii_alphanumeric()));

    let raw_stem = match raw_ext {
        Some(_) => p.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
        None => trimmed,
    };

    let stem: String = raw_stem
        .trim()
        .trim_matches('.')
        .chars()
        .take(80)
        .collect();
    let stem = stem.trim().trim_end_matches('.');
    let final_stem = if stem.is_empty() { "asset" } else { stem };

    let result = match raw_ext {
        Some(ext) => format!("{final_stem}.{}", ext.to_ascii_lowercase()),
        None => final_stem.to_string(),
    };

    if result == "."
        || result == ".."
        || result.contains("..")
        || result.contains('/')
        || result.contains('\\')
        || result.starts_with('.')
    {
        return None;
    }

    Some(result)
}

/// Canonicalize library root and ensure `.assets/` is strictly inside it (no symlink escape).
fn verify_assets_dir_safe(lib_path: &Path) -> Result<(PathBuf, PathBuf), SidecarError> {
    let canon_lib = fs::canonicalize(lib_path).map_err(|e| {
        SidecarError::from_io(e, &format!("canonicalize library {}", lib_path.display()))
    })?;
    let assets_dir = Store::assets_in(lib_path);

    if let Ok(meta) = fs::symlink_metadata(&assets_dir) {
        if meta.file_type().is_symlink() {
            return Err(SidecarError::invalid_path(format!(
                "refusing symlinked assets directory: {}",
                assets_dir.display()
            )));
        }
        if !meta.is_dir() {
            return Err(SidecarError::invalid_path(format!(
                "assets path is not a directory: {}",
                assets_dir.display()
            )));
        }
        let canon_assets = fs::canonicalize(&assets_dir).map_err(|e| {
            SidecarError::from_io(e, &format!("canonicalize {}", assets_dir.display()))
        })?;
        if !canon_assets.starts_with(&canon_lib) || canon_assets == canon_lib {
            return Err(SidecarError::invalid_path(format!(
                "assets directory {} escapes library root {}",
                canon_assets.display(),
                canon_lib.display()
            )));
        }
    }

    Ok((canon_lib, assets_dir))
}

/// Ensure a proposed asset file path stays strictly inside `<library>/.assets/` with no traversal
/// or symlink escape.
fn verify_asset_target_safe(
    lib_path: &Path,
    assets_dir: &Path,
    target_path: &Path,
) -> Result<(), SidecarError> {
    let (canon_lib, expected_assets_dir) = verify_assets_dir_safe(lib_path)?;
    if target_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(SidecarError::invalid_path(format!(
            "asset target path contains `..`: {}",
            target_path.display()
        )));
    }
    let Some(parent) = target_path.parent() else {
        return Err(SidecarError::invalid_path(format!(
            "asset target has no parent: {}",
            target_path.display()
        )));
    };
    if parent != expected_assets_dir && parent != assets_dir {
        let canon_parent = fs::canonicalize(parent).map_err(|_| {
            SidecarError::invalid_path(format!(
                "asset target parent {} is outside {}",
                parent.display(),
                expected_assets_dir.display()
            ))
        })?;
        let canon_expected = fs::canonicalize(&expected_assets_dir).unwrap_or_else(|_| {
            canon_lib.join(
                expected_assets_dir
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new(ASSETS)),
            )
        });
        if !canon_parent.starts_with(&canon_expected) || !canon_parent.starts_with(&canon_lib) {
            return Err(SidecarError::invalid_path(format!(
                "asset target {} escapes library assets directory {}",
                target_path.display(),
                canon_expected.display()
            )));
        }
    }
    let Some(file_name) = target_path.file_name().and_then(|n| n.to_str()) else {
        return Err(SidecarError::invalid_path(
            "asset target filename is missing or non-UTF-8",
        ));
    };
    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name.starts_with('.')
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains("..")
    {
        return Err(SidecarError::invalid_path(format!(
            "unsafe asset target filename: {file_name:?}"
        )));
    }
    if let Ok(meta) = fs::symlink_metadata(target_path) {
        if meta.file_type().is_symlink() {
            return Err(SidecarError::invalid_path(format!(
                "refusing symlink at asset target: {}",
                target_path.display()
            )));
        }
    }
    if expected_assets_dir.exists() {
        let canon_assets = fs::canonicalize(&expected_assets_dir).map_err(|e| {
            SidecarError::from_io(e, &format!("canonicalize {}", expected_assets_dir.display()))
        })?;
        if !canon_assets.starts_with(&canon_lib) || canon_assets == canon_lib {
            return Err(SidecarError::invalid_path(format!(
                "assets directory {} escapes library root {}",
                canon_assets.display(),
                canon_lib.display()
            )));
        }
    }
    Ok(())
}

/// Stream-hash a regular file in 64 KiB chunks while enforcing `MAX_ASSET_BYTES`.
fn stream_sha256_bounded(path: &Path, max_bytes: u64) -> Result<(String, u64), SidecarError> {
    let meta = fs::metadata(path)
        .map_err(|e| SidecarError::from_io(e, &format!("stat source {}", path.display())))?;
    if !meta.is_file() {
        return Err(SidecarError::invalid(format!(
            "source path is not a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(SidecarError::asset_too_large(format!(
            "asset size {} bytes exceeds maximum allowed {} bytes (100 MiB)",
            meta.len(),
            max_bytes
        )));
    }

    let mut file = File::open(path)
        .map_err(|e| SidecarError::from_io(e, &format!("open source {}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; STREAM_BUF_SIZE];
    let mut total = 0u64;

    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| SidecarError::from_io(e, &format!("read source {}", path.display())))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(SidecarError::asset_too_large(format!(
                "asset size exceeds maximum allowed {} bytes (100 MiB)",
                max_bytes
            )));
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((hex, total))
}

/// Stream-copy `src` to `dest` atomically (dot-prefixed temp file in `.assets/` -> fsync -> rename
/// -> fsync dir) while enforcing `MAX_ASSET_BYTES` and verifying SHA-256 matches `expected_sha256`.
fn copy_asset_atomic_verified(
    src: &Path,
    dest: &Path,
    expected_sha256: &str,
    max_bytes: u64,
) -> Result<u64, SidecarError> {
    let parent = dest.parent().ok_or_else(|| {
        SidecarError::invalid_path(format!("asset target has no parent: {}", dest.display()))
    })?;
    fs::create_dir_all(parent)
        .map_err(|e| SidecarError::io(format!("create assets dir {}: {e}", parent.display())))?;

    let tmp_name = format!(".import-{}.tmp", Uuid::new_v4());
    let tmp = parent.join(tmp_name);

    let res = (|| -> Result<u64, SidecarError> {
        let mut reader = File::open(src)
            .map_err(|e| SidecarError::from_io(e, &format!("open source {}", src.display())))?;
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| SidecarError::io(format!("create temp asset {}: {e}", tmp.display())))?;

        let mut hasher = Sha256::new();
        let mut buf = [0u8; STREAM_BUF_SIZE];
        let mut total = 0u64;

        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| SidecarError::from_io(e, &format!("read source {}", src.display())))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes {
                return Err(SidecarError::asset_too_large(format!(
                    "asset size exceeds maximum allowed {} bytes (100 MiB)",
                    max_bytes
                )));
            }
            hasher.update(&buf[..n]);
            writer.write_all(&buf[..n]).map_err(|e| {
                SidecarError::io(format!("write temp asset {}: {e}", tmp.display()))
            })?;
        }

        let digest = hasher.finalize();
        let mut actual_sha = String::with_capacity(digest.len() * 2);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut actual_sha, "{b:02x}");
        }
        if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
            return Err(SidecarError::conflict_modified(format!(
                "source file {} changed during copy (expected sha256 {expected_sha256}, got {actual_sha})",
                src.display()
            )));
        }

        writer
            .sync_all()
            .map_err(|e| SidecarError::io(format!("fsync temp asset {}: {e}", tmp.display())))?;
        drop(writer);

        fs::rename(&tmp, dest).map_err(|e| {
            SidecarError::io(format!(
                "rename {} -> {}: {e}",
                tmp.display(),
                dest.display()
            ))
        })?;

        #[cfg(unix)]
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        // Gate 2: independently read back destination asset from disk after atomic rename.
        crate::verify_disk_readback_stream("import_asset_file", "", "", dest, expected_sha256)?;
        Ok(total)
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Find an existing asset inside `.assets/` whose full SHA-256 matches `sha256`.
/// Checks `.quiet/sidecar-assets.json` first, then falls back to scanning `.assets/<prefix>-*`.
fn find_existing_asset_by_sha256(
    lib_path: &Path,
    assets_dir: &Path,
    sha256: &str,
) -> Result<Option<(PathBuf, String, u64)>, SidecarError> {
    let sha_lower = sha256.to_ascii_lowercase();

    // 1. Check index first, verifying containment & actual on-disk SHA-256.
    if let Ok(index) = load_asset_index(lib_path) {
        if let Some(entry) = index.by_sha256.get(&sha_lower) {
            let candidate = lib_path.join(&entry.rel);
            if candidate.is_file()
                && verify_asset_target_safe(lib_path, assets_dir, &candidate).is_ok()
            {
                if let Ok((disk_sha, size)) = stream_sha256_bounded(&candidate, MAX_ASSET_BYTES) {
                    if disk_sha == sha_lower {
                        return Ok(Some((candidate, entry.rel.clone(), size)));
                    }
                }
            }
        }
    }

    // 2. Fallback scan of `.assets/` for `<sha16>-*` or `<full_sha>-*` (survives missing index).
    let prefix = &sha_lower[..HASH_PREFIX_LEN.min(sha_lower.len())];
    let Ok(rd) = fs::read_dir(assets_dir) else {
        return Ok(None);
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() || ft.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if name.starts_with(&format!("{prefix}-")) || name == sha_lower {
            candidates.push(entry.path());
        }
    }
    candidates.sort();

    for candidate in candidates {
        if verify_asset_target_safe(lib_path, assets_dir, &candidate).is_err() {
            continue;
        }
        if let Ok((disk_sha, size)) = stream_sha256_bounded(&candidate, MAX_ASSET_BYTES) {
            if disk_sha == sha_lower {
                let rel = rel_of(lib_path, &candidate);
                return Ok(Some((candidate, rel, size)));
            }
        }
    }

    Ok(None)
}

/// Plan the destination path inside `.assets/` for a new content hash + sanitized filename.
fn plan_new_asset_path(
    lib_path: &Path,
    assets_dir: &Path,
    sha256: &str,
    sanitized_name: &str,
) -> Result<(PathBuf, String), SidecarError> {
    let sha_lower = sha256.to_ascii_lowercase();
    let prefix = &sha_lower[..HASH_PREFIX_LEN.min(sha_lower.len())];
    let short_name = format!("{prefix}-{sanitized_name}");
    let short_path = assets_dir.join(&short_name);

    let chosen = if short_path.symlink_metadata().is_ok() {
        // Rare collision on 16-hex prefix with different content -> disambiguate with full 64-hex.
        let full_name = format!("{sha_lower}-{sanitized_name}");
        assets_dir.join(full_name)
    } else {
        short_path
    };

    verify_asset_target_safe(lib_path, assets_dir, &chosen)?;
    let rel = rel_of(lib_path, &chosen);
    Ok((chosen, rel))
}

fn compute_doc_rel_asset(
    lib_path: &Path,
    doc_path: &Path,
    asset_path: &Path,
    is_markdown: bool,
) -> String {
    if is_markdown {
        if let Some(doc_dir) = doc_path.parent() {
            if let Some(rel) = paths::portable(asset_path, doc_dir) {
                return rel;
            }
        }
    }
    paths::portable_in(asset_path, lib_path).unwrap_or_else(|| rel_of(lib_path, asset_path))
}

fn format_markdown_reference(display_label: &str, doc_rel_asset: &str, is_image: bool) -> String {
    let label = escape_markdown_label(display_label);
    let target = encode_markdown_link_target(doc_rel_asset);
    if is_image {
        format!("![{label}]({target})")
    } else {
        format!("[{label}]({target})")
    }
}

fn markdown_has_asset_ref(
    text: &str,
    asset_filename: &str,
    doc_rel_asset: &str,
    reference: &str,
) -> bool {
    let encoded_rel = encode_markdown_link_target(doc_rel_asset);
    let encoded_name = encode_markdown_link_target(asset_filename);
    text.contains(reference)
        || text.contains(&format!("]({encoded_rel})"))
        || text.contains(&format!("]({doc_rel_asset})"))
        || text.contains(&format!("](<{doc_rel_asset}>)"))
        || text.contains(&format!("src=\"{encoded_rel}\""))
        || text.contains(&format!("src=\"{doc_rel_asset}\""))
        || text.contains(&format!("/.assets/{encoded_name})"))
        || text.contains(&format!(".assets/{encoded_name})"))
}

fn append_markdown_reference(existing: &str, reference_line: &str) -> String {
    let trimmed = existing.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        format!("{reference_line}\n")
    } else {
        format!("{trimmed}\n\n{reference_line}\n")
    }
}

fn is_doc_markdown(store: &Store, entry: &ResolvedEntry) -> bool {
    store.is_markdown(&entry.quiet_id)
        || entry
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// Idempotently write the asset reference into the target `.md` or `.xml` document.
/// Returns `(doc_after_sha256, wrote_new_ref)`.
fn write_asset_reference_to_doc(
    store: &mut Store,
    lib_path: &Path,
    entry: &ResolvedEntry,
    asset_path: &Path,
    display_name: &str,
    doc_rel_asset: &str,
    reference: &str,
) -> Result<(String, bool), SidecarError> {
    let asset_disk_name = asset_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(display_name);

    if is_doc_markdown(store, entry) {
        let disk_bytes = fs::read(&entry.path)
            .map_err(|e| SidecarError::from_io(e, &format!("read {}", entry.path.display())))?;
        let text = String::from_utf8(disk_bytes).map_err(|e| {
            SidecarError::io(format!(
                "document {} is not valid UTF-8: {e}",
                entry.path.display()
            ))
        })?;

        if markdown_has_asset_ref(&text, asset_disk_name, doc_rel_asset, reference) {
            return Ok((sha256_hex(text.as_bytes()), false));
        }

        let updated = append_markdown_reference(&text, reference);
        let expected_doc_sha = sha256_hex(updated.as_bytes());
        write_bytes_atomic(&entry.path, updated.as_bytes())
            .map_err(|e| SidecarError::io(format!("atomic write {}: {e}", entry.path.display())))?;
        let verified_sha = crate::verify_disk_readback(
            "import_asset_doc",
            "",
            &entry.rel,
            &entry.path,
            &expected_doc_sha,
        )?;
        let _ = store.list();
        return Ok((verified_sha, true));
    }

    // DocxXML (`.xml`) document path: append Image or File block via `Store::save`.
    let mut doc = store
        .load(&entry.quiet_id)
        .map_err(|e| SidecarError::from_store_error(e, "store.load for import_asset"))?;

    let already = doc.asset_sources().iter().any(|src| {
        let resolved = paths::resolve(src, lib_path);
        resolved == asset_path
            || src.ends_with(asset_disk_name)
            || src.ends_with(&encode_markdown_link_target(asset_disk_name))
    });

    if !already {
        let abs_str = asset_path.to_string_lossy().into_owned();
        let block = if is_image_filename(display_name) || is_image_filename(asset_disk_name) {
            Block::new(
                BlockKind::Image {
                    src_kind: "src".to_string(),
                    src: abs_str,
                    width: None,
                    height: None,
                    caption: Some(display_name.to_string()),
                    crop: None,
                },
                RichText::default(),
            )
        } else {
            Block::new(
                BlockKind::File(FileBlock {
                    src_kind: "path".to_string(),
                    src: abs_str,
                    name: display_name.to_string(),
                    view: FileView::Card,
                }),
                RichText::default(),
            )
        };
        doc.blocks.push(block);
        store
            .save(&entry.quiet_id, &doc)
            .map_err(|e| SidecarError::from_store_error(e, "store.save for import_asset"))?;
    }

    let final_bytes = fs::read(&entry.path)
        .map_err(|e| SidecarError::from_io(e, &format!("read back {}", entry.path.display())))?;
    Ok((sha256_hex(&final_bytes), !already))
}

fn finalize_asset_committed(
    store: &mut Store,
    lib_path: &Path,
    journal: &mut OpJournal,
    asset_path: &Path,
    asset_rel: &str,
    doc_rel_asset: &str,
    asset_sha256: &str,
    doc_path: &Path,
    doc_sha256: &str,
    reference: &str,
    deduplicated: bool,
) -> Result<(), SidecarError> {
    store
        .batch(|_| -> Result<(), SidecarError> {
            let now = now_iso8601_utc();
            let asset_path_str = asset_path.to_string_lossy().into_owned();
            let doc_path_str = doc_path.to_string_lossy().into_owned();

            let asset_fields = AssetResultFields {
                asset_path: Some(asset_path_str.clone()),
                asset_rel: Some(asset_rel.to_string()),
                doc_rel_asset: Some(doc_rel_asset.to_string()),
                asset_sha256: Some(asset_sha256.to_string()),
                doc_path: Some(doc_path_str),
                doc_sha256: Some(doc_sha256.to_string()),
                reference: Some(reference.to_string()),
                deduplicated: Some(deduplicated),
            };

            let receipt = OpReceipt {
                op_id: journal.op_id.clone(),
                doc_id: journal.doc_id.clone(),
                kind: journal.kind.clone(),
                expected_sha256: journal.expected_sha256.clone(),
                payload_sha256: asset_sha256.to_string(),
                raw_body_sha256: Some(doc_sha256.to_string()),
                op: Some("import_asset".to_string()),
                rewritten_docs: None,
                trashed: None,
                asset: asset_fields,
                duplicate: Default::default(),
                path: asset_path_str.clone(),
                sha256: asset_sha256.to_string(),
                committed_at: now.clone(),
            };
            record_receipt_atomic(lib_path, receipt)
                .map_err(|e| SidecarError::io(format!("record receipt {}: {e}", journal.op_id)))?;

            journal.state = JournalState::Committed;
            journal.asset.asset_path = Some(asset_path_str);
            journal.asset.asset_rel = Some(asset_rel.to_string());
            journal.asset.asset_sha256 = Some(asset_sha256.to_string());
            journal.asset.asset_reference = Some(reference.to_string());
            journal.asset.asset_deduplicated = Some(deduplicated);
            journal.raw_body_sha256 = Some(doc_sha256.to_string());
            journal.updated_at = now;
            save_journal_atomic(lib_path, journal).map_err(|e| {
                SidecarError::io(format!("update journal committed {}: {e}", journal.op_id))
            })?;

            let jpath = journal_path(lib_path, &journal.op_id);
            remove_file_durable(&jpath)
                .map_err(|e| SidecarError::io(format!("remove journal {}: {e}", jpath.display())))?;
            Ok(())
        })
        .map_err(|e| SidecarError::from_store_error(e, "finalize import_asset batch"))?
}

fn check_asset_replay_or_active(
    lib_path: &Path,
    op_id: &str,
    doc_id: &str,
    expected_lower: Option<&str>,
    req_asset_sha: Option<&str>,
) -> Result<Option<OkResponse>, SidecarError> {
    // 1. Active journal for this `op_id` -> finish recovery idempotently.
    let jpath = journal_path(lib_path, op_id);
    if let Some(existing_journal) = load_journal(&jpath).map_err(|e| {
        SidecarError::io(format!("load journal {}: {e}", jpath.display())).with_op_id(op_id)
    })? {
        if existing_journal.doc_id != doc_id {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} already exists in journal for doc_id {:?}, cannot reuse for {doc_id:?}",
                existing_journal.doc_id
            ))
            .with_op_id(op_id));
        }
        if existing_journal.op.as_deref() != Some("import_asset") {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} already exists in journal for op {:?}",
                existing_journal.op
            ))
            .with_op_id(op_id));
        }
        let mut store = Store::open_for_tools(lib_path.to_path_buf())
            .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(op_id))?;
        let item = recover_import_asset_op(&mut store, lib_path, existing_journal);
        return crate::recovery_item_to_response(item).map(Some);
    }

    // 2. Committed receipt -> return exact prior result if parameters match.
    let receipts = load_receipts(lib_path)
        .map_err(|e| SidecarError::io(format!("load receipts: {e}")).with_op_id(op_id))?;
    let Some(receipt) = receipts.ops.get(op_id) else {
        return Ok(None);
    };

    if receipt.doc_id != doc_id || receipt.op.as_deref() != Some("import_asset") {
        return Err(SidecarError::conflict_modified(format!(
            "op_id {op_id:?} was already committed for {:?} ({:?})",
            receipt.doc_id, receipt.op
        ))
        .with_op_id(op_id));
    }

    if let Some(exp) = expected_lower {
        if let Some(prev_exp) = receipt.expected_sha256.as_deref() {
            if !prev_exp.eq_ignore_ascii_case(exp) {
                return Err(SidecarError::conflict_modified(format!(
                    "op_id {op_id:?} was already committed with different expected_sha256"
                ))
                .with_op_id(op_id));
            }
        }
    }

    if let Some(req_sha) = req_asset_sha {
        let prev_sha = receipt
            .asset
            .asset_sha256
            .as_deref()
            .unwrap_or(&receipt.payload_sha256);
        if !prev_sha.eq_ignore_ascii_case(req_sha) {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} was already committed for a different asset payload"
            ))
            .with_op_id(op_id));
        }
    }

    let asset_path = receipt
        .asset
        .asset_path
        .clone()
        .unwrap_or_else(|| receipt.path.clone());
    let asset_sha = receipt
        .asset
        .asset_sha256
        .clone()
        .unwrap_or_else(|| receipt.sha256.clone());

    let mut asset_fields = receipt.asset.clone();
    asset_fields.asset_path = Some(asset_path.clone());
    asset_fields.asset_sha256 = Some(asset_sha.clone());
    if asset_fields.doc_sha256.is_none() {
        asset_fields.doc_sha256 = receipt.raw_body_sha256.clone();
    }
    if asset_fields.deduplicated.is_none() {
        asset_fields.deduplicated = Some(true);
    }

    Ok(Some(OkResponse {
        ok: true,
        id: receipt.doc_id.clone(),
        path: asset_path,
        rel: None,
        sha256: asset_sha,
        op_id: Some(op_id.to_string()),
        replayed: Some(true),
        recovered: None,
        title: None,
        kind: Some(receipt.kind.clone()),
        body: None,
        rewritten_docs: None,
        trashed: None,
        asset: asset_fields,
        duplicate: Default::default(),
        import: Default::default(),
    }))
}

pub(crate) fn handle_import_asset(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_trimmed = req.library.trim();
    let doc_id = req.id.trim();
    if lib_trimmed.is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    if doc_id.is_empty() {
        return Err(SidecarError::invalid("`id` (target document) must not be empty"));
    }
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    if tree::is_sqlite_name(doc_id) {
        return Err(SidecarError::unsupported_table_op(format!(
            "cannot import asset into SQLite table or companion file {doc_id:?}"
        ))
        .with_op_id(&op_id));
    }

    let raw_source = req
        .source_path
        .as_deref()
        .ok_or_else(|| SidecarError::invalid("`source_path` is required for import_asset").with_op_id(&op_id))?;

    // 1. Path safety validation FIRST (zero disk writes).
    let source_path = validate_source_path(raw_source).map_err(|e| e.with_op_id(&op_id))?;
    let sanitized_filename =
        validate_and_sanitize_filename(req.filename.as_deref(), &source_path)
            .map_err(|e| e.with_op_id(&op_id))?;

    let lib_path = PathBuf::from(lib_trimmed);
    let expected_lower = req
        .expected_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    // 2. Check source file existence & hard 100 MiB size limit BEFORE touching library or journal.
    //    If source does not exist yet, still allow checking op_id receipt replay first?
    //    Wait: check size/stat first so oversized files ALWAYS fail fast with ASSET_TOO_LARGE
    //    and never touch disk. For replay when source was deleted after commit, fallback safely.
    let source_info = match stream_sha256_bounded(&source_path, MAX_ASSET_BYTES) {
        Ok(info) => Some(info),
        Err(err) if err.code == "ASSET_TOO_LARGE" => return Err(err.with_op_id(&op_id)),
        Err(err) if err.code == "NOT_FOUND" => {
            if let Some(replayed) = check_asset_replay_or_active(
                &lib_path,
                &op_id,
                doc_id,
                expected_lower.as_deref(),
                None,
            )? {
                return Ok(replayed);
            }
            return Err(err.with_op_id(&op_id));
        }
        Err(err) => return Err(err.with_op_id(&op_id)),
    };
    let (asset_sha256, asset_size) = source_info.unwrap();

    // 3. Idempotent op_id replay / active journal recovery check.
    if let Some(replayed) = check_asset_replay_or_active(
        &lib_path,
        &op_id,
        doc_id,
        expected_lower.as_deref(),
        Some(&asset_sha256),
    )? {
        return Ok(replayed);
    }

    if !library_initialized(&lib_path) {
        return Err(SidecarError::not_found(format!(
            "library does not exist or is not initialized: {}",
            lib_path.display()
        ))
        .with_op_id(&op_id));
    }

    // 4. Verify `.assets/` containment inside library root (no symlink escape).
    let (_, assets_dir) = verify_assets_dir_safe(&lib_path).map_err(|e| e.with_op_id(&op_id))?;

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    struct ImportOutcome {
        asset_path: PathBuf,
        asset_rel: String,
        doc_rel_asset: String,
        doc_path: PathBuf,
        doc_sha256: String,
        doc_kind: String,
        reference: String,
        deduplicated: bool,
        journal: OpJournal,
    }

    let outcome = store
        .batch(|store| -> Result<ImportOutcome, SidecarError> {
            // Re-check duplicate receipt under cross-process lock.
            if load_receipts(&lib_path)
                .map_err(|e| SidecarError::io(format!("load receipts: {e}")))?
                .ops
                .contains_key(&op_id)
            {
                return Err(SidecarError::conflict_exists(format!(
                    "concurrent duplicate op_id {op_id:?} already committed"
                )));
            }

            // Resolve target document and reject folders / tables / boards.
            let doc_entry = tree::resolve_entry(store, &lib_path, doc_id)?.ok_or_else(|| {
                SidecarError::not_found(format!(
                    "target document {doc_id:?} not found in {}",
                    lib_path.display()
                ))
            })?;
            if doc_entry.is_folder {
                return Err(SidecarError::invalid(format!(
                    "cannot import asset into folder {doc_id:?}"
                )));
            }
            if doc_entry.kind == DocKind::Table || tree::is_sqlite_name(&doc_entry.rel) {
                return Err(SidecarError::unsupported_table_op(format!(
                    "cannot import asset into SQLite table {}",
                    doc_entry.rel
                )));
            }
            if doc_entry.kind == DocKind::Board {
                return Err(SidecarError::invalid(format!(
                    "cannot import markdown asset into board {}",
                    doc_entry.rel
                )));
            }

            let doc_bytes = fs::read(&doc_entry.path).map_err(|e| {
                SidecarError::from_io(e, &format!("read target doc {}", doc_entry.path.display()))
            })?;
            let doc_before_sha = sha256_hex(&doc_bytes);
            if let Some(exp) = expected_lower.as_deref() {
                if !doc_before_sha.eq_ignore_ascii_case(exp) {
                    return Err(SidecarError::conflict_modified(format!(
                        "sha256 mismatch for {doc_id:?}: expected {exp}, actual {doc_before_sha}"
                    )));
                }
            }

            // Content-hash deduplication: reuse existing file in `.assets/` if full SHA-256 matches.
            let (asset_path, asset_rel, deduplicated) =
                match find_existing_asset_by_sha256(&lib_path, &assets_dir, &asset_sha256)? {
                    Some((existing_path, existing_rel, _)) => (existing_path, existing_rel, true),
                    None => {
                        let (planned_path, planned_rel) = plan_new_asset_path(
                            &lib_path,
                            &assets_dir,
                            &asset_sha256,
                            &sanitized_filename,
                        )?;
                        (planned_path, planned_rel, false)
                    }
                };

            verify_asset_target_safe(&lib_path, &assets_dir, &asset_path)?;

            let is_md = is_doc_markdown(store, &doc_entry);
            let doc_kind = tree::kind_str_for(store, &doc_entry);
            let doc_rel_asset = compute_doc_rel_asset(&lib_path, &doc_entry.path, &asset_path, is_md);
            let display_label = req
                .alt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&sanitized_filename);
            let is_img = is_image_filename(&sanitized_filename)
                || is_image_filename(
                    asset_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(""),
                );
            let reference = format_markdown_reference(display_label, &doc_rel_asset, is_img);

            // Phase 1: Write-Ahead Journal `preparing` (before any asset copy or doc edit).
            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.clone(),
                doc_id: doc_id.to_string(),
                kind: doc_kind.clone(),
                expected_sha256: Some(doc_before_sha),
                payload_sha256: asset_sha256.clone(),
                planned_path: doc_entry.path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("import_asset".to_string()),
                title: None,
                body: None,
                raw_body_sha256: None,
                source_path: Some(source_path.to_string_lossy().into_owned()),
                source_rel: None,
                planned_rel: Some(doc_entry.rel.clone()),
                target_parent: None,
                actual_path: Some(doc_entry.path.to_string_lossy().into_owned()),
                quiet_id: Some(doc_entry.quiet_id.clone()),
                file_moves: None,
                dir_moves: None,
                rewritten_docs: None,
                asset: AssetJournalFields {
                    asset_path: Some(asset_path.to_string_lossy().into_owned()),
                    asset_rel: Some(asset_rel.clone()),
                    asset_sha256: Some(asset_sha256.clone()),
                    asset_filename: Some(sanitized_filename.clone()),
                    asset_reference: Some(reference.clone()),
                    asset_deduplicated: Some(deduplicated),
                },
                duplicate: Default::default(),
            };
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write preparing journal: {e}")))?;

            // Execute Phase 1: Copy asset atomically (skipped when deduplicated).
            let final_size = if deduplicated {
                asset_size
            } else {
                let copied = copy_asset_atomic_verified(
                    &source_path,
                    &asset_path,
                    &asset_sha256,
                    MAX_ASSET_BYTES,
                )?;
                verify_assets_dir_safe(&lib_path)?;
                copied
            };

            record_asset_index_entry(
                &lib_path,
                &asset_sha256,
                &asset_rel,
                final_size,
                Some(&sanitized_filename),
            )?;

            // Phase 2: Advance journal -> `asset_copied`.
            journal.state = JournalState::AssetCopied;
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write asset_copied journal: {e}")))?;

            // Execute Phase 2: Write reference into target document.
            let (doc_after_sha, _) = write_asset_reference_to_doc(
                store,
                &lib_path,
                &doc_entry,
                &asset_path,
                display_label,
                &doc_rel_asset,
                &reference,
            )?;

            // Phase 3: Advance journal -> `reference_written`.
            journal.state = JournalState::ReferenceWritten;
            journal.raw_body_sha256 = Some(doc_after_sha.clone());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write reference_written journal: {e}")))?;

            Ok(ImportOutcome {
                asset_path,
                asset_rel,
                doc_rel_asset,
                doc_path: doc_entry.path,
                doc_sha256: doc_after_sha,
                doc_kind,
                reference,
                deduplicated,
                journal,
            })
        })
        .map_err(|e| SidecarError::from_store_error(e, "import_asset batch").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    let mut journal = outcome.journal;
    // Phase 4: Record receipt, mark `committed`, durably delete journal.
    finalize_asset_committed(
        &mut store,
        &lib_path,
        &mut journal,
        &outcome.asset_path,
        &outcome.asset_rel,
        &outcome.doc_rel_asset,
        &asset_sha256,
        &outcome.doc_path,
        &outcome.doc_sha256,
        &outcome.reference,
        outcome.deduplicated,
    )
    .map_err(|e| e.with_op_id(&op_id))?;

    let asset_path_str = outcome.asset_path.to_string_lossy().into_owned();
    let doc_path_str = outcome.doc_path.to_string_lossy().into_owned();
    Ok(OkResponse {
        ok: true,
        id: doc_id.to_string(),
        path: asset_path_str.clone(),
        rel: None,
        sha256: asset_sha256.clone(),
        op_id: Some(op_id),
        replayed: None,
        recovered: None,
        title: None,
        kind: Some(outcome.doc_kind),
        body: None,
        rewritten_docs: None,
        trashed: None,
        asset: AssetResultFields {
            asset_path: Some(asset_path_str),
            asset_rel: Some(outcome.asset_rel),
            doc_rel_asset: Some(outcome.doc_rel_asset),
            asset_sha256: Some(asset_sha256),
            doc_path: Some(doc_path_str),
            doc_sha256: Some(outcome.doc_sha256),
            reference: Some(outcome.reference),
            deduplicated: Some(outcome.deduplicated),
        },
        duplicate: Default::default(),
        import: Default::default(),
    })
}

fn recovery_conflict(
    op_id: String,
    doc_id: String,
    initial_state: JournalState,
    path: Option<String>,
    code: &'static str,
    message: String,
) -> RecoveryItem {
    RecoveryItem {
        op_id,
        doc_id,
        initial_state: Some(initial_state),
        action: "conflict",
        path,
        sha256: None,
        rewritten_docs: None,
        asset: AssetResultFields::default(),
        duplicate: Default::default(),
        code: Some(code),
        message: Some(message),
    }
}

fn resolve_target_doc_for_recovery(
    store: &Store,
    lib_path: &Path,
    journal: &OpJournal,
) -> Result<Option<ResolvedEntry>, SidecarError> {
    if let Some(entry) = tree::resolve_entry(store, lib_path, &journal.doc_id)? {
        return Ok(Some(entry));
    }
    if let Some(qid) = journal.quiet_id.as_deref().filter(|s| !s.is_empty()) {
        if let Some(entry) = tree::resolve_entry(store, lib_path, qid)? {
            return Ok(Some(entry));
        }
    }
    if let Some(rel) = journal.planned_rel.as_deref().filter(|s| !s.is_empty()) {
        if let Some(entry) = tree::resolve_entry(store, lib_path, rel)? {
            return Ok(Some(entry));
        }
    }
    if !journal.planned_path.trim().is_empty() {
        let p = resolve_journal_path(lib_path, &journal.planned_path);
        let rel = rel_of(lib_path, &p);
        if !rel.is_empty() {
            if let Some(entry) = tree::resolve_entry(store, lib_path, &rel)? {
                return Ok(Some(entry));
            }
        }
    }
    Ok(None)
}

fn derive_display_name_from_asset_path(asset_path: &Path) -> String {
    let fname = asset_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("asset");
    if let Some((prefix, rest)) = fname.split_once('-') {
        if (prefix.len() == HASH_PREFIX_LEN || prefix.len() == 64)
            && prefix.chars().all(|c| c.is_ascii_hexdigit())
            && !rest.is_empty()
        {
            return rest.to_string();
        }
    }
    fname.to_string()
}

/// Complete recovery starting from `asset_copied` (asset already present in `.assets/`,
/// reference may or may not have been written to the document yet).
fn finish_from_asset_copied(
    store: &mut Store,
    lib_path: &Path,
    journal: &mut OpJournal,
    initial_state: JournalState,
    action_name: &'static str,
) -> RecoveryItem {
    let op_id = journal.op_id.clone();
    let doc_id = journal.doc_id.clone();

    let raw_asset = journal
        .asset
        .asset_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| journal.asset.asset_rel.as_deref().filter(|s| !s.trim().is_empty()));
    let Some(raw_asset_str) = raw_asset else {
        return recovery_conflict(
            op_id,
            doc_id,
            initial_state,
            None,
            "INVALID_PATH",
            "asset_copied journal is missing asset_path / asset_rel".to_string(),
        );
    };

    let assets_dir = match verify_assets_dir_safe(lib_path) {
        Ok((_, dir)) => dir,
        Err(e) => {
            return recovery_conflict(op_id, doc_id, initial_state, None, e.code, e.message);
        }
    };

    let asset_path = resolve_journal_path(lib_path, raw_asset_str);
    if let Err(e) = verify_asset_target_safe(lib_path, &assets_dir, &asset_path) {
        return recovery_conflict(
            op_id,
            doc_id,
            initial_state,
            Some(asset_path.to_string_lossy().into_owned()),
            e.code,
            e.message,
        );
    }

    if !asset_path.is_file() {
        return recovery_conflict(
            op_id,
            doc_id,
            initial_state,
            Some(asset_path.to_string_lossy().into_owned()),
            "CONFLICT_MODIFIED",
            format!(
                "asset_copied journal asset missing on disk: {}; journal preserved",
                asset_path.display()
            ),
        );
    }

    let (disk_asset_sha, disk_asset_size) =
        match stream_sha256_bounded(&asset_path, MAX_ASSET_BYTES) {
            Ok(v) => v,
            Err(e) => {
                return recovery_conflict(
                    op_id,
                    doc_id,
                    initial_state,
                    Some(asset_path.to_string_lossy().into_owned()),
                    e.code,
                    e.message,
                );
            }
        };

    let expected_asset_sha = journal
        .asset
        .asset_sha256
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&journal.payload_sha256)
        .trim()
        .to_ascii_lowercase();
    if !expected_asset_sha.is_empty() && disk_asset_sha != expected_asset_sha {
        return recovery_conflict(
            op_id,
            doc_id,
            initial_state,
            Some(asset_path.to_string_lossy().into_owned()),
            "CONFLICT_MODIFIED",
            format!(
                "asset_copied sha256 mismatch: disk {disk_asset_sha} != expected {expected_asset_sha}; journal preserved"
            ),
        );
    }

    // Refresh store listing so newly created docs/files are visible during recovery.
    let _ = store.list();

    let doc_entry = match resolve_target_doc_for_recovery(store, lib_path, journal) {
        Ok(Some(e)) => e,
        Ok(None) => {
            return recovery_conflict(
                op_id,
                doc_id,
                initial_state,
                Some(journal.planned_path.clone()),
                "NOT_FOUND",
                format!(
                    "target document {:?} ({}) missing during asset_copied recovery; journal preserved",
                    journal.doc_id, journal.planned_path
                ),
            );
        }
        Err(e) => {
            return recovery_conflict(op_id, doc_id, initial_state, None, e.code, e.message);
        }
    };

    if doc_entry.is_folder || doc_entry.kind == DocKind::Table || tree::is_sqlite_name(&doc_entry.rel)
    {
        return recovery_conflict(
            op_id,
            doc_id,
            initial_state,
            Some(doc_entry.path.to_string_lossy().into_owned()),
            "UNSUPPORTED_TABLE_OP",
            format!("cannot write asset reference into {}", doc_entry.rel),
        );
    }

    let asset_rel = journal
        .asset
        .asset_rel
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| rel_of(lib_path, &asset_path));
    let display_name = journal
        .asset
        .asset_filename
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| derive_display_name_from_asset_path(&asset_path));
    let is_md = is_doc_markdown(store, &doc_entry);
    let doc_rel_asset = compute_doc_rel_asset(lib_path, &doc_entry.path, &asset_path, is_md);
    let is_img = is_image_filename(&display_name)
        || is_image_filename(
            asset_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(""),
        );
    let reference = journal
        .asset
        .asset_reference
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format_markdown_reference(&display_name, &doc_rel_asset, is_img));

    let deduplicated = journal.asset.asset_deduplicated.unwrap_or(false);

    // Check document CAS if `expected_sha256` was recorded AND the reference is not already written.
    let write_res = store
        .batch(|store| -> Result<String, SidecarError> {
            record_asset_index_entry(
                lib_path,
                &disk_asset_sha,
                &asset_rel,
                disk_asset_size,
                Some(&display_name),
            )?;

            let cur_bytes = fs::read(&doc_entry.path).map_err(|e| {
                SidecarError::from_io(e, &format!("read {}", doc_entry.path.display()))
            })?;
            let cur_sha = sha256_hex(&cur_bytes);
            let asset_disk_name = asset_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&display_name);

            let already_present = if is_md {
                String::from_utf8(cur_bytes)
                    .map(|t| markdown_has_asset_ref(&t, asset_disk_name, &doc_rel_asset, &reference))
                    .unwrap_or(false)
            } else {
                store
                    .load(&doc_entry.quiet_id)
                    .map(|d| {
                        d.asset_sources().iter().any(|src| {
                            paths::resolve(src, lib_path) == asset_path
                                || src.ends_with(asset_disk_name)
                        })
                    })
                    .unwrap_or(false)
            };

            if !already_present {
                if let Some(exp) = journal
                    .expected_sha256
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !cur_sha.eq_ignore_ascii_case(exp) {
                        return Err(SidecarError::conflict_modified(format!(
                            "document {:?} was externally modified before asset_copied recovery (disk {cur_sha} != expected {exp}); journal preserved",
                            journal.doc_id
                        )));
                    }
                }
            }

            let (doc_after_sha, _) = write_asset_reference_to_doc(
                store,
                lib_path,
                &doc_entry,
                &asset_path,
                &display_name,
                &doc_rel_asset,
                &reference,
            )?;

            journal.state = JournalState::ReferenceWritten;
            journal.asset.asset_path = Some(asset_path.to_string_lossy().into_owned());
            journal.asset.asset_rel = Some(asset_rel.clone());
            journal.asset.asset_sha256 = Some(disk_asset_sha.clone());
            journal.asset.asset_filename = Some(display_name.clone());
            journal.asset.asset_reference = Some(reference.clone());
            journal.raw_body_sha256 = Some(doc_after_sha.clone());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(lib_path, journal).map_err(|e| {
                SidecarError::io(format!("update journal reference_written: {e}"))
            })?;

            Ok(doc_after_sha)
        })
        .map_err(|e| SidecarError::from_store_error(e, "recover asset_copied batch"));

    let doc_after_sha = match write_res {
        Ok(Ok(sha)) => sha,
        Ok(Err(e)) | Err(e) => {
            return recovery_conflict(
                op_id,
                doc_id,
                initial_state,
                Some(doc_entry.path.to_string_lossy().into_owned()),
                e.code,
                e.message,
            );
        }
    };

    if let Err(e) = finalize_asset_committed(
        store,
        lib_path,
        journal,
        &asset_path,
        &asset_rel,
        &doc_rel_asset,
        &disk_asset_sha,
        &doc_entry.path,
        &doc_after_sha,
        &reference,
        deduplicated,
    ) {
        return recovery_conflict(
            op_id,
            doc_id,
            initial_state,
            Some(asset_path.to_string_lossy().into_owned()),
            e.code,
            e.message,
        );
    }

    let asset_path_str = asset_path.to_string_lossy().into_owned();
    let doc_path_str = doc_entry.path.to_string_lossy().into_owned();
    RecoveryItem {
        op_id,
        doc_id,
        initial_state: Some(initial_state),
        action: action_name,
        path: Some(asset_path_str.clone()),
        sha256: Some(disk_asset_sha.clone()),
        rewritten_docs: None,
        asset: AssetResultFields {
            asset_path: Some(asset_path_str),
            asset_rel: Some(asset_rel),
            doc_rel_asset: Some(doc_rel_asset),
            asset_sha256: Some(disk_asset_sha),
            doc_path: Some(doc_path_str),
            doc_sha256: Some(doc_after_sha),
            reference: Some(reference),
            deduplicated: Some(deduplicated),
        },
        duplicate: Default::default(),
        code: None,
        message: None,
    }
}

pub(crate) fn recover_import_asset_op(
    store: &mut Store,
    lib_path: &Path,
    mut journal: OpJournal,
) -> RecoveryItem {
    let initial_state = journal.state;
    let op_id = journal.op_id.clone();
    let doc_id = journal.doc_id.clone();

    match journal.state {
        JournalState::Committed => {
            let asset_path = journal
                .asset
                .asset_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|p| resolve_journal_path(lib_path, p))
                .unwrap_or_else(|| resolve_journal_path(lib_path, &journal.planned_path));
            let asset_rel = journal
                .asset
                .asset_rel
                .clone()
                .unwrap_or_else(|| rel_of(lib_path, &asset_path));
            let asset_sha = journal
                .asset
                .asset_sha256
                .clone()
                .unwrap_or_else(|| journal.payload_sha256.clone());
            let doc_path = journal
                .actual_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|p| resolve_journal_path(lib_path, p))
                .unwrap_or_else(|| resolve_journal_path(lib_path, &journal.planned_path));
            let doc_sha = journal.raw_body_sha256.clone().unwrap_or_default();
            let reference = journal.asset.asset_reference.clone().unwrap_or_default();
            let dedup = journal.asset.asset_deduplicated.unwrap_or(false);
            let doc_rel_asset = compute_doc_rel_asset(lib_path, &doc_path, &asset_path, true);
            let asset_path_str = asset_path.to_string_lossy().into_owned();
            let asset_fields = AssetResultFields {
                asset_path: Some(asset_path_str.clone()),
                asset_rel: Some(asset_rel.clone()),
                doc_rel_asset: Some(doc_rel_asset.clone()),
                asset_sha256: Some(asset_sha.clone()),
                doc_path: Some(doc_path.to_string_lossy().into_owned()),
                doc_sha256: Some(doc_sha.clone()),
                reference: Some(reference.clone()),
                deduplicated: Some(dedup),
            };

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
                            payload_sha256: asset_sha.clone(),
                            raw_body_sha256: Some(doc_sha.clone()),
                            op: Some("import_asset".to_string()),
                            rewritten_docs: None,
                            trashed: None,
                            asset: asset_fields.clone(),
                            duplicate: Default::default(),
                            path: asset_path_str.clone(),
                            sha256: asset_sha.clone(),
                            committed_at: now_iso8601_utc(),
                        };
                        record_receipt_atomic(lib_path, receipt)
                            .map_err(|e| SidecarError::io(format!("record receipt: {e}")))?;
                    }
                    let jpath = journal_path(lib_path, &op_id);
                    remove_file_durable(&jpath)
                        .map_err(|e| SidecarError::io(format!("remove journal: {e}")))?;
                    Ok(())
                })
                .map_err(|e| SidecarError::from_store_error(e, "cleanup committed asset journal"));

            match res {
                Ok(Ok(())) => RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "cleaned_committed",
                    path: Some(asset_path_str),
                    sha256: Some(asset_sha),
                    rewritten_docs: None,
                    asset: asset_fields,
                    duplicate: Default::default(),
                    code: None,
                    message: None,
                },
                Ok(Err(e)) | Err(e) => recovery_conflict(
                    op_id,
                    doc_id,
                    initial_state,
                    Some(asset_path_str),
                    e.code,
                    e.message,
                ),
            }
        }

        JournalState::ReferenceWritten => finish_from_asset_copied(
            store,
            lib_path,
            &mut journal,
            initial_state,
            "finalized_reference_written",
        ),

        JournalState::AssetCopied => finish_from_asset_copied(
            store,
            lib_path,
            &mut journal,
            initial_state,
            "completed_asset_copied",
        ),

        JournalState::Preparing => {
            let assets_dir = match verify_assets_dir_safe(lib_path) {
                Ok((_, dir)) => dir,
                Err(e) => {
                    return recovery_conflict(op_id, doc_id, initial_state, None, e.code, e.message);
                }
            };

            let asset_path_opt = journal
                .asset
                .asset_path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| journal.asset.asset_rel.as_deref().filter(|s| !s.trim().is_empty()))
                .map(|p| resolve_journal_path(lib_path, p));

            let expected_asset_sha = journal
                .asset
                .asset_sha256
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&journal.payload_sha256)
                .trim()
                .to_ascii_lowercase();

            if let Some(asset_path) = asset_path_opt.as_ref() {
                if let Err(e) = verify_asset_target_safe(lib_path, &assets_dir, asset_path) {
                    return recovery_conflict(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(asset_path.to_string_lossy().into_owned()),
                        e.code,
                        e.message,
                    );
                }

                // Case 1: Crash occurred right after asset rename, before writing `asset_copied`.
                if asset_path.is_file() {
                    if let Ok((disk_sha, _)) = stream_sha256_bounded(asset_path, MAX_ASSET_BYTES) {
                        if expected_asset_sha.is_empty() || disk_sha == expected_asset_sha {
                            return finish_from_asset_copied(
                                store,
                                lib_path,
                                &mut journal,
                                initial_state,
                                "completed_preparing_after_copy",
                            );
                        }
                    }
                }

                // Case 2: Asset not yet copied -> redo from intact source file if still available.
                if let Some(src_raw) = journal.source_path.as_deref().filter(|s| !s.trim().is_empty())
                {
                    if let Ok(src_path) = validate_source_path(src_raw) {
                        if let Ok((src_sha, _)) = stream_sha256_bounded(&src_path, MAX_ASSET_BYTES) {
                            if expected_asset_sha.is_empty() || src_sha == expected_asset_sha {
                                if let Err(e) = copy_asset_atomic_verified(
                                    &src_path,
                                    asset_path,
                                    &src_sha,
                                    MAX_ASSET_BYTES,
                                ) {
                                    return recovery_conflict(
                                        op_id,
                                        doc_id,
                                        initial_state,
                                        Some(asset_path.to_string_lossy().into_owned()),
                                        e.code,
                                        e.message,
                                    );
                                }
                                journal.state = JournalState::AssetCopied;
                                journal.asset.asset_sha256 = Some(src_sha);
                                journal.updated_at = now_iso8601_utc();
                                if let Err(e) = save_journal_atomic(lib_path, &journal) {
                                    return recovery_conflict(
                                        op_id,
                                        doc_id,
                                        initial_state,
                                        Some(asset_path.to_string_lossy().into_owned()),
                                        "IO_ERROR",
                                        format!("save asset_copied during preparing redo: {e}"),
                                    );
                                }
                                return finish_from_asset_copied(
                                    store,
                                    lib_path,
                                    &mut journal,
                                    initial_state,
                                    "redone_preparing",
                                );
                            }
                        }
                    }
                }
            }

            // Case 3: Nothing copied and source unavailable -> clean up stale preparing journal.
            let jpath = journal_path(lib_path, &op_id);
            match remove_file_durable(&jpath) {
                Ok(()) => RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "aborted_preparing",
                    path: asset_path_opt.map(|p| p.to_string_lossy().into_owned()),
                    sha256: None,
                    rewritten_docs: None,
                    asset: AssetResultFields::default(),
                    duplicate: Default::default(),
                    code: None,
                    message: Some(
                        "aborted unstarted preparing import_asset journal (no file was written)"
                            .to_string(),
                    ),
                },
                Err(e) => recovery_conflict(
                    op_id,
                    doc_id,
                    initial_state,
                    None,
                    "IO_ERROR",
                    format!("remove aborted preparing journal: {e}"),
                ),
            }
        }

        _ => recovery_conflict(
            op_id,
            doc_id,
            initial_state,
            None,
            "INVALID_REQUEST",
            format!("unexpected state {:?} for import_asset journal", journal.state),
        ),
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dispatch, recover_library};
    use std::collections::HashSet;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("quiet-sidecar-asset-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn minimal_png_bytes() -> Vec<u8> {
        // Valid 1x1 transparent PNG
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    fn send(req: serde_json::Value, seen: &mut HashSet<PathBuf>) -> serde_json::Value {
        let raw = dispatch(&req.to_string(), seen);
        serde_json::from_str(&raw).expect("valid json response")
    }

    #[test]
    fn basic_import_png_and_pdf_in_root_and_subfolder() {
        let lib = temp_dir("basic");
        let src_dir = temp_dir("basic-src");
        let png_src = src_dir.join("diagram.png");
        let pdf_src = src_dir.join("Quarterly Report (Q1).pdf");
        fs::write(&png_src, minimal_png_bytes()).unwrap();
        fs::write(&pdf_src, b"%PDF-1.4\n%test\n").unwrap();

        let mut seen = HashSet::new();
        let create_root = send(
            serde_json::json!({
                "op": "create",
                "library": lib,
                "id": "doc-root",
                "title": "RootNote",
                "kind": "md",
                "body": "# RootNote\n\nIntro paragraph.\n"
            }),
            &mut seen,
        );
        assert_eq!(create_root["ok"], true);

        let mkdir = send(
            serde_json::json!({
                "op": "create_folder",
                "library": lib,
                "id": "fld-sub",
                "title": "Sub"
            }),
            &mut seen,
        );
        assert_eq!(mkdir["ok"], true);

        let create_sub = send(
            serde_json::json!({
                "op": "create",
                "library": lib,
                "id": "doc-sub",
                "title": "SubNote",
                "parent": "fld-sub",
                "kind": "md",
                "body": "# SubNote\n\nInside folder.\n"
            }),
            &mut seen,
        );
        assert_eq!(create_sub["ok"], true);

        // Import PNG into root doc
        let r_png = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-root",
                "source_path": png_src,
                "op_id": "op-imp-png"
            }),
            &mut seen,
        );
        assert_eq!(r_png["ok"], true, "{r_png}");
        assert_eq!(r_png["deduplicated"], false);
        let png_rel = r_png["asset_rel"].as_str().unwrap();
        assert!(png_rel.starts_with(".assets/") && png_rel.ends_with("-diagram.png"));
        assert_eq!(
            r_png["reference"].as_str().unwrap(),
            format!("![diagram.png]({png_rel})")
        );
        assert_eq!(fs::read(lib.join(png_rel)).unwrap(), minimal_png_bytes());

        // Import PDF with spaces & parens into subfolder doc -> must use `../.assets/...` and encode parens/spaces
        let r_pdf = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-sub",
                "source_path": pdf_src,
                "op_id": "op-imp-pdf"
            }),
            &mut seen,
        );
        assert_eq!(r_pdf["ok"], true, "{r_pdf}");
        let pdf_doc_rel = r_pdf["doc_rel_asset"].as_str().unwrap();
        assert!(pdf_doc_rel.starts_with("../.assets/"), "{pdf_doc_rel}");
        let sub_text = fs::read_to_string(lib.join("Sub/SubNote.md")).unwrap();
        assert!(sub_text.contains("[Quarterly Report (Q1).pdf](../.assets/"), "{sub_text}");
        assert!(sub_text.contains("%20") && sub_text.contains("%28Q1%29"), "{sub_text}");

        // host-ops must be clean and unused_assets_at must report 0 orphans
        assert!(crate::journal::list_journal_files(&lib).unwrap().is_empty());
        let unused = Store::unused_assets_at(lib.clone(), vec![], vec![]).unwrap();
        assert!(unused.is_empty(), "expected 0 unused assets, got {unused:?}");

        let _ = fs::remove_dir_all(&lib);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn idempotent_content_dedup_and_op_id_replay() {
        let lib = temp_dir("dedup");
        let src_dir = temp_dir("dedup-src");
        let img1 = src_dir.join("shot.png");
        let img2 = src_dir.join("renamed-copy.png");
        let bytes = minimal_png_bytes();
        fs::write(&img1, &bytes).unwrap();
        fs::write(&img2, &bytes).unwrap();

        let mut seen = HashSet::new();
        assert_eq!(
            send(
                serde_json::json!({
                    "op": "create",
                    "library": lib,
                    "id": "doc-a",
                    "title": "DocA",
                    "kind": "md",
                    "body": "# DocA\n"
                }),
                &mut seen,
            )["ok"],
            true
        );
        assert_eq!(
            send(
                serde_json::json!({
                    "op": "create",
                    "library": lib,
                    "id": "doc-b",
                    "title": "DocB",
                    "kind": "md",
                    "body": "# DocB\n"
                }),
                &mut seen,
            )["ok"],
            true
        );

        let r1 = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-a",
                "source_path": img1,
                "op_id": "op-dup-1"
            }),
            &mut seen,
        );
        assert_eq!(r1["ok"], true, "{r1}");
        assert_eq!(r1["deduplicated"], false);

        // Same content, different filename, different op_id -> reuses single asset, no duplicate ref in DocA
        let r2 = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-a",
                "source_path": img2,
                "op_id": "op-dup-2"
            }),
            &mut seen,
        );
        assert_eq!(r2["ok"], true, "{r2}");
        assert_eq!(r2["deduplicated"], true);
        assert_eq!(r2["asset_path"], r1["asset_path"]);
        assert_eq!(r2["path"], r1["path"]);

        // Same content into DocB -> reuses same asset file, writes ref into DocB
        let r3 = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-b",
                "source_path": img2,
                "op_id": "op-dup-3"
            }),
            &mut seen,
        );
        assert_eq!(r3["ok"], true, "{r3}");
        assert_eq!(r3["deduplicated"], true);
        assert_eq!(r3["asset_path"], r1["asset_path"]);

        // Replay same op_id `op-dup-1` -> replayed=true, identical path
        let r_replay = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-a",
                "source_path": img1,
                "op_id": "op-dup-1"
            }),
            &mut seen,
        );
        assert_eq!(r_replay["ok"], true, "{r_replay}");
        assert_eq!(r_replay["replayed"], true);
        assert_eq!(r_replay["asset_path"], r1["asset_path"]);

        // Exactly ONE file in `.assets/`
        let asset_files: Vec<_> = fs::read_dir(lib.join(".assets"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .collect();
        assert_eq!(asset_files.len(), 1, "expected 1 asset file, found {}", asset_files.len());

        // DocA has only 1 reference line, DocB has 1 reference line
        let doc_a_text = fs::read_to_string(lib.join("DocA.md")).unwrap();
        assert_eq!(doc_a_text.matches(".assets/").count(), 1, "{doc_a_text}");
        let doc_b_text = fs::read_to_string(lib.join("DocB.md")).unwrap();
        assert_eq!(doc_b_text.matches(".assets/").count(), 1, "{doc_b_text}");

        let _ = fs::remove_dir_all(&lib);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn crash_recovery_asset_copied_completes_reference_and_clears_orphan() {
        let lib = temp_dir("crash-asset-copied");
        let mut seen = HashSet::new();
        let created = send(
            serde_json::json!({
                "op": "create",
                "library": lib,
                "id": "doc-rec",
                "title": "CrashNote",
                "kind": "md",
                "body": "# CrashNote\n\nBody before crash.\n"
            }),
            &mut seen,
        );
        assert_eq!(created["ok"], true);
        let doc_path = PathBuf::from(created["path"].as_str().unwrap());
        let doc_sha = created["sha256"].as_str().unwrap().to_string();

        // Simulate crash right at `asset_copied`: asset exists in `.assets/`, doc has NO reference yet.
        let png = minimal_png_bytes();
        let asset_sha = sha256_hex(&png);
        let asset_name = format!("{}-recovered.png", &asset_sha[..HASH_PREFIX_LEN]);
        let assets_dir = lib.join(".assets");
        fs::create_dir_all(&assets_dir).unwrap();
        let asset_path = assets_dir.join(&asset_name);
        fs::write(&asset_path, &png).unwrap();

        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-crash-asset".to_string(),
            doc_id: "doc-rec".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some(doc_sha),
            payload_sha256: asset_sha.clone(),
            planned_path: doc_path.to_string_lossy().into_owned(),
            state: JournalState::AssetCopied,
            started_at: now.clone(),
            updated_at: now,
            op: Some("import_asset".to_string()),
            title: None,
            body: None,
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: Some("CrashNote.md".to_string()),
            target_parent: None,
            actual_path: Some(doc_path.to_string_lossy().into_owned()),
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: AssetJournalFields {
                asset_path: Some(asset_path.to_string_lossy().into_owned()),
                asset_rel: Some(format!(".assets/{asset_name}")),
                asset_sha256: Some(asset_sha.clone()),
                asset_filename: Some("recovered.png".to_string()),
                asset_reference: None, // verify recovery derives reference automatically
                asset_deduplicated: Some(false),
            },
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        // Before recovery: unused_assets_at sees 1 orphan!
        let before_unused = Store::unused_assets_at(lib.clone(), vec![], vec![]).unwrap();
        assert_eq!(before_unused.len(), 1);

        // Run startup recovery
        let report = recover_library(&lib, Some("startup_recovery"));
        assert!(report.ok, "{report:?}");
        assert_eq!(report.scanned, 1);
        assert_eq!(report.recovered, 1);
        assert_eq!(report.conflicts, 0);
        assert_eq!(report.items[0].action, "completed_asset_copied");

        // Reference is written, journal is cleaned, 0 unused assets remain!
        let doc_after = fs::read_to_string(&doc_path).unwrap();
        assert!(
            doc_after.contains(&format!("![recovered.png](.assets/{asset_name})")),
            "{doc_after}"
        );
        assert!(crate::journal::list_journal_files(&lib).unwrap().is_empty());
        let after_unused = Store::unused_assets_at(lib.clone(), vec![], vec![]).unwrap();
        assert!(after_unused.is_empty(), "expected 0 unused assets after recovery, got {after_unused:?}");

        let _ = fs::remove_dir_all(&lib);
    }

    #[test]
    fn path_traversal_and_symlink_escape_are_rejected() {
        let lib = temp_dir("escape");
        let outside = temp_dir("escape-outside");
        let src = outside.join("legit.png");
        fs::write(&src, minimal_png_bytes()).unwrap();

        let mut seen = HashSet::new();
        assert_eq!(
            send(
                serde_json::json!({
                    "op": "create",
                    "library": lib,
                    "id": "doc-e",
                    "title": "SafeNote",
                    "kind": "md",
                    "body": "# SafeNote\n"
                }),
                &mut seen,
            )["ok"],
            true
        );

        // 1. Malicious `filename` with `../../etc/passwd`
        for bad_name in [
            "../../etc/passwd",
            "../outside.png",
            "/etc/passwd",
            "a/b.png",
            r"a\b.png",
            "bad\x07ctrl.png",
        ] {
            let resp = send(
                serde_json::json!({
                    "op": "import_asset",
                    "library": lib,
                    "id": "doc-e",
                    "source_path": src,
                    "filename": bad_name
                }),
                &mut seen,
            );
            assert_eq!(resp["ok"], false, "expected rejection for {bad_name:?}: {resp}");
            assert_eq!(resp["code"], "INVALID_PATH", "{resp}");
        }

        // 2. Traversal in `source_path`
        let resp_src = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-e",
                "source_path": "../../etc/passwd"
            }),
            &mut seen,
        );
        assert_eq!(resp_src["ok"], false);
        assert_eq!(resp_src["code"], "INVALID_PATH");

        // 3. Symlink `.assets` pointing outside library
        #[cfg(unix)]
        {
            let escape_dir = outside.join("symlink-target");
            fs::create_dir_all(&escape_dir).unwrap();
            std::os::unix::fs::symlink(&escape_dir, lib.join(".assets")).unwrap();

            let resp_sym = send(
                serde_json::json!({
                    "op": "import_asset",
                    "library": lib,
                    "id": "doc-e",
                    "source_path": src
                }),
                &mut seen,
            );
            assert_eq!(resp_sym["ok"], false, "{resp_sym}");
            assert_eq!(resp_sym["code"], "INVALID_PATH");
            assert_eq!(fs::read_dir(&escape_dir).unwrap().count(), 0);
        }

        // Zero journals left and SafeNote untouched
        assert!(crate::journal::list_journal_files(&lib).unwrap().is_empty());
        assert_eq!(fs::read_to_string(lib.join("SafeNote.md")).unwrap(), "# SafeNote\n");

        let _ = fs::remove_dir_all(&lib);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn oversized_asset_returns_asset_too_large_with_no_disk_residue() {
        let lib = temp_dir("oversized");
        let src_dir = temp_dir("oversized-src");
        let huge = src_dir.join("huge.bin");
        let f = File::create(&huge).unwrap();
        f.set_len(MAX_ASSET_BYTES + 1).unwrap();
        drop(f);

        let mut seen = HashSet::new();
        let created = send(
            serde_json::json!({
                "op": "create",
                "library": lib,
                "id": "doc-big",
                "title": "BigTest",
                "kind": "md",
                "body": "# BigTest\n"
            }),
            &mut seen,
        );
        assert_eq!(created["ok"], true);
        let sha_before = created["sha256"].as_str().unwrap().to_string();

        let resp = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-big",
                "source_path": huge,
                "op_id": "op-huge-1"
            }),
            &mut seen,
        );
        assert_eq!(resp["ok"], false, "{resp}");
        assert_eq!(resp["code"], "ASSET_TOO_LARGE");

        // Zero disk residue: `.assets` not even created, host-ops empty, doc untouched
        assert!(!lib.join(".assets").exists());
        assert!(crate::journal::list_journal_files(&lib).unwrap().is_empty());
        let sha_after = sha256_hex(&fs::read(lib.join("BigTest.md")).unwrap());
        assert_eq!(sha_after, sha_before);

        let _ = fs::remove_dir_all(&lib);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn import_asset_into_xml_doc_writes_portable_docxml_blocks() {
        let lib = temp_dir("xml-doc");
        let src_dir = temp_dir("xml-src");
        let png = src_dir.join("pic.png");
        let pdf = src_dir.join("manual.pdf");
        fs::write(&png, minimal_png_bytes()).unwrap();
        fs::write(&pdf, b"%PDF-1.4\n").unwrap();

        let mut seen = HashSet::new();
        assert_eq!(
            send(
                serde_json::json!({
                    "op": "create",
                    "library": lib,
                    "id": "doc-xml",
                    "title": "XmlNote",
                    "kind": "doc",
                    "body": "Hello XML"
                }),
                &mut seen,
            )["ok"],
            true
        );

        let r1 = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-xml",
                "source_path": png
            }),
            &mut seen,
        );
        assert_eq!(r1["ok"], true, "{r1}");

        let r2 = send(
            serde_json::json!({
                "op": "import_asset",
                "library": lib,
                "id": "doc-xml",
                "source_path": pdf
            }),
            &mut seen,
        );
        assert_eq!(r2["ok"], true, "{r2}");

        let xml_text = fs::read_to_string(lib.join("XmlNote.xml")).unwrap();
        assert!(xml_text.contains("<img src=\".assets/"), "{xml_text}");
        assert!(xml_text.contains("<source path=\".assets/"), "{xml_text}");
        let unused = Store::unused_assets_at(lib.clone(), vec![], vec![]).unwrap();
        assert!(unused.is_empty(), "{unused:?}");

        let _ = fs::remove_dir_all(&lib);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn crash_recovery_preparing_redo_and_tampered_journal_escape_rejection() {
        let lib = temp_dir("crash-prep");
        let src_dir = temp_dir("crash-prep-src");
        let png = src_dir.join("prep.png");
        let bytes = minimal_png_bytes();
        fs::write(&png, &bytes).unwrap();
        let asset_sha = sha256_hex(&bytes);
        let asset_name = format!("{}-prep.png", &asset_sha[..HASH_PREFIX_LEN]);

        let mut seen = HashSet::new();
        let created = send(
            serde_json::json!({
                "op": "create",
                "library": lib,
                "id": "doc-prep",
                "title": "PrepDoc",
                "kind": "md",
                "body": "# PrepDoc\n"
            }),
            &mut seen,
        );
        assert_eq!(created["ok"], true);
        let doc_path = PathBuf::from(created["path"].as_str().unwrap());
        let doc_sha = created["sha256"].as_str().unwrap().to_string();

        // 1. Handcraft `preparing` journal (source intact, asset NOT yet copied).
        let now = now_iso8601_utc();
        let j = OpJournal {
            op_id: "op-prep-redo".to_string(),
            doc_id: "doc-prep".to_string(),
            kind: "md".to_string(),
            expected_sha256: Some(doc_sha),
            payload_sha256: asset_sha.clone(),
            planned_path: doc_path.to_string_lossy().into_owned(),
            state: JournalState::Preparing,
            started_at: now.clone(),
            updated_at: now.clone(),
            op: Some("import_asset".to_string()),
            title: None,
            body: None,
            raw_body_sha256: None,
            source_path: Some(png.to_string_lossy().into_owned()),
            source_rel: None,
            planned_rel: Some("PrepDoc.md".to_string()),
            target_parent: None,
            actual_path: Some(doc_path.to_string_lossy().into_owned()),
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: AssetJournalFields {
                asset_path: Some(lib.join(".assets").join(&asset_name).to_string_lossy().into_owned()),
                asset_rel: Some(format!(".assets/{asset_name}")),
                asset_sha256: Some(asset_sha.clone()),
                asset_filename: Some("prep.png".to_string()),
                asset_reference: Some(format!("![prep.png](.assets/{asset_name})")),
                asset_deduplicated: Some(false),
            },
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &j).unwrap();

        let report = recover_library(&lib, None);
        assert!(report.ok, "{report:?}");
        assert_eq!(report.items[0].action, "redone_preparing");
        assert!(lib.join(".assets").join(&asset_name).is_file());
        assert!(fs::read_to_string(&doc_path).unwrap().contains(&asset_name));

        // 2. Tampered `asset_copied` journal attempting path escape outside library -> conflict INVALID_PATH.
        let bad_j = OpJournal {
            op_id: "op-escape-j".to_string(),
            doc_id: "doc-prep".to_string(),
            kind: "md".to_string(),
            expected_sha256: None,
            payload_sha256: asset_sha.clone(),
            planned_path: doc_path.to_string_lossy().into_owned(),
            state: JournalState::AssetCopied,
            started_at: now.clone(),
            updated_at: now,
            op: Some("import_asset".to_string()),
            title: None,
            body: None,
            raw_body_sha256: None,
            source_path: None,
            source_rel: None,
            planned_rel: Some("PrepDoc.md".to_string()),
            target_parent: None,
            actual_path: None,
            quiet_id: None,
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: AssetJournalFields {
                asset_path: Some("../../etc/passwd".to_string()),
                asset_rel: None,
                asset_sha256: Some(asset_sha),
                asset_filename: Some("../../etc/passwd".to_string()),
                asset_reference: None,
                asset_deduplicated: Some(false),
            },
            duplicate: Default::default(),
        };
        save_journal_atomic(&lib, &bad_j).unwrap();

        let report2 = recover_library(&lib, None);
        assert!(!report2.ok);
        assert_eq!(report2.conflicts, 1);
        assert_eq!(report2.items[0].code, Some("INVALID_PATH"));

        let _ = fs::remove_dir_all(&lib);
        let _ = fs::remove_dir_all(&src_dir);
    }
}
