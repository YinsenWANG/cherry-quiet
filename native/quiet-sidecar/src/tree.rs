use std::fs;
use std::path::{Path, PathBuf};

use fdl_core::store::{DocKind, Store, file_name_for};

use crate::journal::{
    JournalState, OpJournal, OpReceipt, RecoveryItem, journal_path, load_receipts,
    now_iso8601_utc, record_receipt_atomic, remove_file_durable, save_journal_atomic, sha256_hex,
    validate_op_id,
};
use crate::{
    IdEntry, OkResponse, Request, SidecarError, ensure_id_map_entry, finalize_committed,
    find_quiet_id_by_path, library_initialized, load_id_map, rel_of, resolve_journal_path,
    save_id_map_atomic,
};

#[derive(Debug, Clone)]
pub(crate) struct ResolvedEntry {
    pub quiet_id: String,
    pub path: PathBuf,
    pub rel: String,
    pub is_folder: bool,
    pub kind: DocKind,
}

pub(crate) fn is_sqlite_name(s: &str) -> bool {
    let lower = s.trim().trim_end_matches(['/', '\\']).to_ascii_lowercase();
    lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite-wal")
        || lower.ends_with(".sqlite-shm")
        || lower.ends_with(".sqlite-journal")
}

pub(crate) fn is_sqlite_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_sqlite_name)
        || is_sqlite_name(&path.to_string_lossy())
}

pub(crate) fn parent_rel_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

pub(crate) fn base_name_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or(rel, |(_, n)| n)
}

pub(crate) fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

pub(crate) fn kind_str_for(store: &Store, entry: &ResolvedEntry) -> String {
    if entry.is_folder {
        return "folder".to_string();
    }
    if store.is_markdown(&entry.quiet_id)
        || entry
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
    {
        return "md".to_string();
    }
    match entry.kind {
        DocKind::Doc => "doc".to_string(),
        DocKind::Board => "board".to_string(),
        DocKind::Table => "table".to_string(),
    }
}

fn entry_from_quiet_id(store: &Store, lib_path: &Path, qid: &str) -> Option<ResolvedEntry> {
    let rel = store.rel_of(qid)?.to_string();
    let is_folder = store.is_folder(qid);
    let path = if is_folder {
        store.folder_dir(Some(qid)).unwrap_or_else(|| lib_path.join(&rel))
    } else {
        store.file_path(qid).unwrap_or_else(|| lib_path.join(&rel))
    };
    if !path.exists() {
        return None;
    }
    Some(ResolvedEntry {
        quiet_id: qid.to_string(),
        path,
        rel,
        is_folder,
        kind: store.kind(qid),
    })
}

/// Resolve an external id, Quiet UUID, or relative path to a live entry (document or folder).
pub(crate) fn resolve_entry(
    store: &Store,
    lib_path: &Path,
    id: &str,
) -> Result<Option<ResolvedEntry>, SidecarError> {
    let map = load_id_map(lib_path)?;
    if let Some(mapped) = map.docs.get(id) {
        if let Some(entry) = entry_from_quiet_id(store, lib_path, &mapped.quiet_id) {
            return Ok(Some(entry));
        }
        if !mapped.rel.is_empty() {
            let trimmed = mapped.rel.trim_end_matches('/');
            for qid in store.ids_at(trimmed) {
                if let Some(entry) = entry_from_quiet_id(store, lib_path, &qid) {
                    return Ok(Some(entry));
                }
            }
        }
        return Ok(None);
    }

    if let Some(entry) = entry_from_quiet_id(store, lib_path, id) {
        return Ok(Some(entry));
    }

    let trimmed = id.trim().trim_start_matches("./").trim_matches('/');
    if !trimmed.is_empty() {
        for qid in store.ids_at(trimmed) {
            if let Some(entry) = entry_from_quiet_id(store, lib_path, &qid) {
                return Ok(Some(entry));
            }
        }
    }
    Ok(None)
}

/// Resolve a folder reference (external id, Quiet UUID, or relative folder path).
pub(crate) fn resolve_folder(
    store: &Store,
    lib_path: &Path,
    folder_ref: &str,
) -> Result<Option<ResolvedEntry>, SidecarError> {
    let trimmed = folder_ref.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let Some(entry) = resolve_entry(store, lib_path, trimmed)? else {
        return Ok(None);
    };
    if !entry.is_folder {
        return Err(SidecarError::invalid(format!(
            "target parent {folder_ref:?} is not a folder ({})",
            entry.rel
        )));
    }
    Ok(Some(entry))
}

pub(crate) fn dir_contains_sqlite_on_disk(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if matches!(name.as_str(), ".quiet" | ".git" | ".trash" | ".assets")
                || name.starts_with('.')
            {
                continue;
            }
            if dir_contains_sqlite_on_disk(&entry.path()) {
                return true;
            }
        } else if ft.is_file() && is_sqlite_name(&name) {
            return true;
        }
    }
    false
}

/// Reject any operation whose source, subtree, target name, or referencing SQLite table involves
/// `.sqlite` / `DocKind::Table`. Strictly read-only: never modifies disk.
pub(crate) fn guard_table_op(
    store: &Store,
    entry: &ResolvedEntry,
    dest_rel: Option<&str>,
    check_incoming_table_refs: bool,
) -> Result<(), SidecarError> {
    if entry.kind == DocKind::Table || is_sqlite_name(&entry.rel) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing tree operation on SQLite table {:?}",
            entry.rel
        )));
    }
    if let Some(dest) = dest_rel {
        if is_sqlite_name(dest) {
            return Err(SidecarError::unsupported_table_op(format!(
                "refusing tree operation targeting SQLite table path {dest:?}"
            )));
        }
    }

    let subtree = store.collect_subtree(&entry.quiet_id);
    let mut affected_files = Vec::new();
    let mut affected_dirs = Vec::new();
    for (_qid, rel, is_folder, kind) in &subtree {
        if *kind == DocKind::Table || is_sqlite_name(rel) {
            return Err(SidecarError::unsupported_table_op(format!(
                "refusing tree operation on folder containing SQLite table {rel:?}"
            )));
        }
        if *is_folder {
            affected_dirs.push(rel.clone());
        } else {
            affected_files.push(rel.clone());
        }
    }
    if entry.is_folder && dir_contains_sqlite_on_disk(&entry.path) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing tree operation on folder {:?} containing a .sqlite file",
            entry.rel
        )));
    }

    if check_incoming_table_refs {
        let hits = store
            .find_table_references(&affected_files, &affected_dirs)
            .map_err(|e| {
                SidecarError::unsupported_table_op(format!(
                    "refusing operation because SQLite table inspection failed (fail-closed): {e:#}"
                ))
            })?;
        if let Some((table_rel, href)) = hits.first() {
            return Err(SidecarError::unsupported_table_op(format!(
                "refusing to rename/move {:?}: referenced by SQLite table {table_rel:?} (cell {href:?})",
                entry.rel
            )));
        }
    }

    Ok(())
}

fn check_tree_replay_receipt(
    lib_path: &Path,
    op_id: &str,
    expected_op: &str,
    doc_id: &str,
    expected_sha_lower: Option<&str>,
) -> Result<Option<OkResponse>, SidecarError> {
    let receipts = load_receipts(lib_path)
        .map_err(|e| SidecarError::io(format!("load op receipts: {e}")).with_op_id(op_id))?;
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
    if let Some(prev_op) = receipt.op.as_deref() {
        if prev_op != expected_op {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} was already committed for op {prev_op:?}, cannot reuse for {expected_op:?}"
            ))
            .with_op_id(op_id));
        }
    }
    let receipt_expected = receipt
        .expected_sha256
        .as_deref()
        .map(str::to_ascii_lowercase);
    if receipt_expected.as_deref() != expected_sha_lower {
        return Err(SidecarError::conflict_modified(format!(
            "op_id {op_id:?} was already committed with different expected_sha256"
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
        kind: Some(receipt.kind.clone()),
        body: None,
        rewritten_docs: receipt.rewritten_docs.clone(),
        trashed: receipt.trashed,
        asset: receipt.asset.clone(),
        duplicate: Default::default(),
        import: Default::default(),
    }))
}

fn check_active_or_replay_tree(
    lib_path: &Path,
    op_id: &str,
    expected_op: &str,
    doc_id: &str,
    expected_sha_lower: Option<&str>,
) -> Result<Option<OkResponse>, SidecarError> {
    let jpath = journal_path(lib_path, op_id);
    if let Some(existing_journal) = crate::journal::load_journal(&jpath).map_err(|e| {
        SidecarError::io(format!("load journal {}: {e}", jpath.display())).with_op_id(op_id)
    })? {
        if existing_journal.doc_id != doc_id {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} already exists in journal for doc_id {:?}, cannot reuse for {doc_id:?}",
                existing_journal.doc_id
            ))
            .with_op_id(op_id));
        }
        let mut store = Store::open_for_tools(lib_path.to_path_buf())
            .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(op_id))?;
        let item = recover_tree_op(&mut store, lib_path, existing_journal);
        return crate::recovery_item_to_response(item).map(Some);
    }

    check_tree_replay_receipt(lib_path, op_id, expected_op, doc_id, expected_sha_lower)
}

fn update_id_map_after_moves(
    store: &Store,
    lib_path: &Path,
    primary_doc_id: &str,
    primary_dest_path: &Path,
    primary_quiet_id: Option<&str>,
    file_moves: &[(String, String)],
    dir_moves: &[(String, String)],
) -> Result<(), SidecarError> {
    let mut map = load_id_map(lib_path)?;
    let mut changed = false;

    for entry in map.docs.values_mut() {
        let old_rel = entry.rel.clone();
        if let Some((_, new_rel)) = file_moves.iter().find(|(a, _)| a == &old_rel) {
            entry.rel = new_rel.clone();
            if let Some(qid) = store.ids_at(new_rel).into_iter().next() {
                entry.quiet_id = qid;
            }
            changed = true;
            continue;
        }
        for (old_d, new_d) in dir_moves {
            if old_rel == *old_d {
                entry.rel = new_d.clone();
                if let Some(qid) = store.ids_at(new_d).into_iter().next() {
                    entry.quiet_id = qid;
                }
                changed = true;
                break;
            }
            if let Some(rest) = old_rel.strip_prefix(&format!("{old_d}/")) {
                let new_rel = format!("{new_d}/{rest}");
                entry.rel = new_rel.clone();
                if let Some(qid) = store.ids_at(&new_rel).into_iter().next() {
                    entry.quiet_id = qid;
                }
                changed = true;
                break;
            }
        }
    }

    if changed {
        map.version = 1;
        save_id_map_atomic(lib_path, &map)?;
    }

    ensure_id_map_entry(
        store,
        lib_path,
        primary_doc_id,
        primary_dest_path,
        primary_quiet_id,
    )
}

fn remove_id_map_entries_for_delete(
    lib_path: &Path,
    primary_doc_id: &str,
    deleted_rels: &[String],
    deleted_dir_rel: Option<&str>,
) -> Result<(), SidecarError> {
    let mut map = load_id_map(lib_path)?;
    let before = map.docs.len();
    map.docs.retain(|k, v| {
        if k == primary_doc_id {
            return false;
        }
        if deleted_rels.iter().any(|r| r == &v.rel) {
            return false;
        }
        if let Some(dir) = deleted_dir_rel {
            if v.rel == dir || v.rel.starts_with(&format!("{dir}/")) {
                return false;
            }
        }
        true
    });
    if map.docs.len() != before {
        map.version = 1;
        save_id_map_atomic(lib_path, &map)?;
    }
    Ok(())
}

fn precompute_moves(
    store: &Store,
    entry: &ResolvedEntry,
    dest_rel: &str,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let mut file_moves = Vec::new();
    let mut dir_moves = Vec::new();
    if entry.is_folder {
        dir_moves.push((entry.rel.clone(), dest_rel.to_string()));
        let prefix = format!("{}/", entry.rel);
        for (_qid, rel, is_folder, _kind) in store.collect_subtree(&entry.quiet_id) {
            if let Some(rest) = rel.strip_prefix(&prefix) {
                let target = format!("{dest_rel}/{rest}");
                if is_folder {
                    dir_moves.push((rel, target));
                } else {
                    file_moves.push((rel, target));
                }
            }
        }
    } else {
        file_moves.push((entry.rel.clone(), dest_rel.to_string()));
    }
    file_moves.sort();
    dir_moves.sort();
    (file_moves, dir_moves)
}

fn check_dest_conflict(source_path: &Path, dest_path: &Path, dest_rel: &str) -> Result<(), SidecarError> {
    let same_case_only = source_path
        .to_string_lossy()
        .to_lowercase()
        == dest_path.to_string_lossy().to_lowercase();
    if !same_case_only && dest_path.symlink_metadata().is_ok() {
        return Err(SidecarError::conflict_exists(format!(
            "target path already exists: {dest_rel} ({})",
            dest_path.display()
        )));
    }
    Ok(())
}

pub(crate) fn handle_create_folder(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_str = req.library.trim();
    if lib_str.is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    let lib_path = PathBuf::from(lib_str);
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            SidecarError::invalid("`title` is required for create_folder").with_op_id(&op_id)
        })?;
    if is_sqlite_name(title) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to create folder named like a SQLite table: {title:?}"
        ))
        .with_op_id(&op_id));
    }

    let caller_id = req.id.trim();
    let ext_id = if caller_id.is_empty() {
        op_id.clone()
    } else {
        caller_id.to_string()
    };

    if library_initialized(&lib_path) {
        if let Some(replayed) =
            check_active_or_replay_tree(&lib_path, &op_id, "create_folder", &ext_id, None)?
        {
            return Ok(replayed);
        }
    }

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    let (created_path, final_id, mut journal) = store
        .batch(|store| -> Result<(PathBuf, String, OpJournal), SidecarError> {
            let parent_entry = match req.parent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => Some(resolve_folder(store, &lib_path, p)?.ok_or_else(|| {
                    SidecarError::not_found(format!("parent folder {p:?} not found"))
                })?),
                None => None,
            };

            let parent_rel = parent_entry
                .as_ref()
                .map(|e| e.rel.as_str())
                .unwrap_or("");
            let folder_name = file_name_for(title);
            let planned_rel = join_rel(parent_rel, &folder_name);
            let planned_path = lib_path.join(&planned_rel);

            if !caller_id.is_empty() {
                if let Some(existing) = resolve_entry(store, &lib_path, caller_id)? {
                    return Err(SidecarError::conflict_exists(format!(
                        "id {caller_id:?} already exists at {}",
                        existing.path.display()
                    )));
                }
            }
            if planned_path.symlink_metadata().is_ok() {
                return Err(SidecarError::conflict_exists(format!(
                    "folder already exists: {}",
                    planned_path.display()
                )));
            }

            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.clone(),
                doc_id: ext_id.clone(),
                kind: "folder".to_string(),
                expected_sha256: None,
                payload_sha256: String::new(),
                planned_path: planned_path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("create_folder".to_string()),
                title: Some(title.to_string()),
                body: None,
                raw_body_sha256: None,
                source_path: None,
                source_rel: None,
                planned_rel: Some(planned_rel.clone()),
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

            let quiet_id = match store
                .create_folder(title, parent_entry.as_ref().map(|e| e.quiet_id.as_str()))
                .map_err(|e| SidecarError::from_store_error(e, "create_folder"))
            {
                Ok(qid) => qid,
                Err(err) => {
                    if planned_path.symlink_metadata().is_err() {
                        let _ = remove_file_durable(&journal_path(&lib_path, &op_id));
                    }
                    return Err(err);
                }
            };

            let actual_path = store
                .folder_dir(Some(&quiet_id))
                .unwrap_or_else(|| planned_path.clone());
            let actual_rel = rel_of(&lib_path, &actual_path);
            let final_id = if caller_id.is_empty() {
                quiet_id.clone()
            } else {
                caller_id.to_string()
            };

            let mut map = load_id_map(&lib_path)?;
            map.version = 1;
            map.docs.insert(
                final_id.clone(),
                IdEntry {
                    quiet_id: quiet_id.clone(),
                    rel: actual_rel,
                },
            );
            save_id_map_atomic(&lib_path, &map)?;

            journal.doc_id = final_id.clone();
            journal.state = JournalState::FilesMoved;
            journal.actual_path = Some(actual_path.to_string_lossy().into_owned());
            journal.quiet_id = Some(quiet_id);
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write files_moved journal: {e}")))?;

            Ok((actual_path, final_id, journal))
        })
        .map_err(|e| SidecarError::from_store_error(e, "create_folder batch").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    finalize_committed(&mut store, &lib_path, &mut journal, &created_path, "")
        .map_err(|e| e.with_op_id(&op_id))?;

    let created_rel = rel_of(&lib_path, &created_path);
    Ok(OkResponse {
        ok: true,
        id: final_id,
        path: created_path.to_string_lossy().into_owned(),
        rel: (!created_rel.is_empty()).then_some(created_rel),
        sha256: String::new(),
        op_id: Some(op_id),
        replayed: None,
        recovered: None,
        title: Some(title.to_string()),
        kind: Some("folder".to_string()),
        body: None,
        rewritten_docs: None,
        trashed: None,
        asset: Default::default(),
        duplicate: Default::default(),
        import: Default::default(),
    })
}

pub(crate) fn handle_rename(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_str = req.library.trim();
    let id = req.id.trim();
    if lib_str.is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    if id.is_empty() {
        return Err(SidecarError::invalid("`id` must not be empty"));
    }
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    let new_title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SidecarError::invalid("`title` is required for rename").with_op_id(&op_id))?;

    if is_sqlite_name(id) || is_sqlite_name(new_title) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to rename SQLite table or companion file ({id:?} -> {new_title:?})"
        ))
        .with_op_id(&op_id));
    }

    let lib_path = PathBuf::from(lib_str);
    if !library_initialized(&lib_path) {
        return Err(SidecarError::not_found(format!(
            "library does not exist or is not initialized: {}",
            lib_path.display()
        ))
        .with_op_id(&op_id));
    }

    let expected_lower = req
        .expected_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    if let Some(replayed) =
        check_active_or_replay_tree(&lib_path, &op_id, "rename", id, expected_lower.as_deref())?
    {
        return Ok(replayed);
    }

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    let (dest_path, final_sha, kind_str, rewritten_docs, mut journal) = store
        .batch(|store| -> Result<(PathBuf, String, String, Vec<String>, OpJournal), SidecarError> {
            let resolved = match resolve_entry(store, &lib_path, id)? {
                Some(e) => Some(e),
                None => {
                    let _ = store.list();
                    resolve_entry(store, &lib_path, id)?
                }
            };
            let Some(entry) = resolved else {
                return Err(SidecarError::not_found(format!(
                    "entry {id:?} not found in {}",
                    lib_path.display()
                )));
            };

            let parent_rel = parent_rel_of(&entry.rel);
            let new_base = file_name_for(new_title);
            let dest_rel = if entry.is_folder {
                join_rel(parent_rel, &new_base)
            } else {
                let ext = entry
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or(if store.is_markdown(&entry.quiet_id) {
                        "md"
                    } else {
                        "xml"
                    });
                join_rel(parent_rel, &format!("{new_base}.{ext}"))
            };
            let dest_path = lib_path.join(&dest_rel);

            // 1. Table protection FIRST (before any disk write or journal creation).
            guard_table_op(store, &entry, Some(&dest_rel), true)?;

            // 2. CAS check on source file SHA for documents.
            let source_sha = if entry.is_folder {
                String::new()
            } else {
                let Some(ref exp) = expected_lower else {
                    return Err(SidecarError::invalid(
                        "`expected_sha256` is required when renaming a document",
                    ));
                };
                let disk_bytes = fs::read(&entry.path).map_err(|e| {
                    SidecarError::from_io(e, &format!("read {}", entry.path.display()))
                })?;
                let actual = sha256_hex(&disk_bytes);
                if actual != *exp {
                    return Err(SidecarError::conflict_modified(format!(
                        "sha256 mismatch for {id:?}: expected {exp}, actual {actual}"
                    )));
                }
                actual
            };

            // 3. Conflict check on target path.
            if dest_rel != entry.rel {
                check_dest_conflict(&entry.path, &dest_path, &dest_rel)?;
            }

            let kind_str = kind_str_for(store, &entry);
            let (planned_file_moves, planned_dir_moves) = precompute_moves(store, &entry, &dest_rel);

            // 4. Write-Ahead Journal: `preparing` BEFORE touching any files.
            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.clone(),
                doc_id: id.to_string(),
                kind: kind_str.clone(),
                expected_sha256: if entry.is_folder {
                    None
                } else {
                    Some(source_sha.clone())
                },
                payload_sha256: source_sha.clone(),
                planned_path: dest_path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("rename".to_string()),
                title: Some(new_title.to_string()),
                body: None,
                raw_body_sha256: None,
                source_path: Some(entry.path.to_string_lossy().into_owned()),
                source_rel: Some(entry.rel.clone()),
                planned_rel: Some(dest_rel.clone()),
                target_parent: None,
                actual_path: None,
                quiet_id: Some(entry.quiet_id.clone()),
                file_moves: Some(planned_file_moves.clone()),
                dir_moves: Some(planned_dir_moves.clone()),
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
            };
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write preparing journal: {e}")))?;

            // 5. Phase 1: Rename file/folder on disk + update index + update sidecar-ids.json.
            let (file_moves, dir_moves) = if dest_rel != entry.rel {
                match store
                    .relocate_files_only(&[(entry.quiet_id.clone(), dest_rel.clone())])
                    .map_err(|e| SidecarError::from_store_error(e, "relocate_files_only"))
                {
                    Ok(v) => v,
                    Err(err) => {
                        if entry.path.symlink_metadata().is_ok()
                            && dest_path.symlink_metadata().is_err()
                        {
                            let _ = remove_file_durable(&journal_path(&lib_path, &op_id));
                        }
                        return Err(err);
                    }
                }
            } else {
                (vec![], vec![])
            };

            if !entry.is_folder && kind_str == "doc" {
                store
                    .update_xml_title(&entry.quiet_id, new_title)
                    .map_err(|e| SidecarError::from_store_error(e, "update_xml_title"))?;
            }

            update_id_map_after_moves(
                store,
                &lib_path,
                id,
                &dest_path,
                Some(&entry.quiet_id),
                &file_moves,
                &dir_moves,
            )?;

            let post_move_sha = if entry.is_folder {
                String::new()
            } else {
                sha256_hex(&fs::read(&dest_path).map_err(|e| {
                    SidecarError::from_io(e, &format!("read {}", dest_path.display()))
                })?)
            };

            // 6. Advance journal -> `files_moved` + fsync.
            journal.state = JournalState::FilesMoved;
            journal.actual_path = Some(dest_path.to_string_lossy().into_owned());
            journal.payload_sha256 = post_move_sha.clone();
            journal.file_moves = Some(file_moves.clone());
            journal.dir_moves = Some(dir_moves.clone());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write files_moved journal: {e}")))?;

            // 7. Phase 2: Rewrite links across all affected documents using fdl_core.
            let rewritten_docs = store
                .rewrite_links_for_moves(&file_moves, &dir_moves)
                .map_err(|e| SidecarError::from_store_error(e, "rewrite_links_for_moves"))?;

            let final_sha = if entry.is_folder {
                String::new()
            } else {
                sha256_hex(&fs::read(&dest_path).map_err(|e| {
                    SidecarError::from_io(e, &format!("read back {}", dest_path.display()))
                })?)
            };

            // 8. Advance journal -> `links_rewritten` + fsync.
            journal.state = JournalState::LinksRewritten;
            journal.payload_sha256 = final_sha.clone();
            journal.rewritten_docs = Some(rewritten_docs.clone());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write links_rewritten journal: {e}")))?;

            Ok((dest_path, final_sha, kind_str, rewritten_docs, journal))
        })
        .map_err(|e| SidecarError::from_store_error(e, "rename batch").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    // 9. After end_batch flushed Quiet index: record receipt, mark `committed`, delete journal.
    finalize_committed(&mut store, &lib_path, &mut journal, &dest_path, &final_sha)
        .map_err(|e| e.with_op_id(&op_id))?;

    let dest_rel = rel_of(&lib_path, &dest_path);
    Ok(OkResponse {
        ok: true,
        id: id.to_string(),
        path: dest_path.to_string_lossy().into_owned(),
        rel: (!dest_rel.is_empty()).then_some(dest_rel),
        sha256: final_sha,
        op_id: Some(op_id),
        replayed: None,
        recovered: None,
        title: Some(new_title.to_string()),
        kind: Some(kind_str),
        body: None,
        rewritten_docs: Some(rewritten_docs),
        trashed: None,
        asset: Default::default(),
        duplicate: Default::default(),
        import: Default::default(),
    })
}

pub(crate) fn handle_move(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_str = req.library.trim();
    let id = req.id.trim();
    if lib_str.is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    if id.is_empty() {
        return Err(SidecarError::invalid("`id` must not be empty"));
    }
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    if is_sqlite_name(id) || req.parent.as_deref().is_some_and(is_sqlite_name) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to move SQLite table or companion file {id:?}"
        ))
        .with_op_id(&op_id));
    }
    let lib_path = PathBuf::from(lib_str);
    if !library_initialized(&lib_path) {
        return Err(SidecarError::not_found(format!(
            "library does not exist or is not initialized: {}",
            lib_path.display()
        ))
        .with_op_id(&op_id));
    }

    let expected_lower = req
        .expected_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    if let Some(replayed) =
        check_active_or_replay_tree(&lib_path, &op_id, "move", id, expected_lower.as_deref())?
    {
        return Ok(replayed);
    }

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    let (dest_path, final_sha, kind_str, rewritten_docs, mut journal) = store
        .batch(|store| -> Result<(PathBuf, String, String, Vec<String>, OpJournal), SidecarError> {
            let resolved = match resolve_entry(store, &lib_path, id)? {
                Some(e) => Some(e),
                None => {
                    let _ = store.list();
                    resolve_entry(store, &lib_path, id)?
                }
            };
            let Some(entry) = resolved else {
                return Err(SidecarError::not_found(format!(
                    "entry {id:?} not found in {}",
                    lib_path.display()
                )));
            };

            let parent_entry = match req.parent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => Some(resolve_folder(store, &lib_path, p)?.ok_or_else(|| {
                    SidecarError::not_found(format!("target folder {p:?} not found"))
                })?),
                None => None,
            };

            let dest_parent_rel = parent_entry
                .as_ref()
                .map(|e| e.rel.as_str())
                .unwrap_or("");
            if entry.is_folder {
                if dest_parent_rel == entry.rel
                    || dest_parent_rel.starts_with(&format!("{}/", entry.rel))
                {
                    return Err(SidecarError::invalid(
                        "cannot move a folder into itself or a descendant folder",
                    ));
                }
            }

            let dest_rel = join_rel(dest_parent_rel, base_name_of(&entry.rel));
            let dest_path = lib_path.join(&dest_rel);

            // 1. Table protection FIRST.
            guard_table_op(store, &entry, Some(&dest_rel), true)?;

            // 2. CAS check on source file SHA for documents.
            let source_sha = if entry.is_folder {
                String::new()
            } else {
                let Some(ref exp) = expected_lower else {
                    return Err(SidecarError::invalid(
                        "`expected_sha256` is required when moving a document",
                    ));
                };
                let disk_bytes = fs::read(&entry.path).map_err(|e| {
                    SidecarError::from_io(e, &format!("read {}", entry.path.display()))
                })?;
                let actual = sha256_hex(&disk_bytes);
                if actual != *exp {
                    return Err(SidecarError::conflict_modified(format!(
                        "sha256 mismatch for {id:?}: expected {exp}, actual {actual}"
                    )));
                }
                actual
            };

            // 3. Conflict check on destination path.
            if dest_rel != entry.rel {
                check_dest_conflict(&entry.path, &dest_path, &dest_rel)?;
            }

            let kind_str = kind_str_for(store, &entry);
            let (planned_file_moves, planned_dir_moves) = precompute_moves(store, &entry, &dest_rel);

            // 4. Write-Ahead Journal: `preparing` BEFORE touching any files.
            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.clone(),
                doc_id: id.to_string(),
                kind: kind_str.clone(),
                expected_sha256: if entry.is_folder {
                    None
                } else {
                    Some(source_sha.clone())
                },
                payload_sha256: source_sha.clone(),
                planned_path: dest_path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("move".to_string()),
                title: None,
                body: None,
                raw_body_sha256: None,
                source_path: Some(entry.path.to_string_lossy().into_owned()),
                source_rel: Some(entry.rel.clone()),
                planned_rel: Some(dest_rel.clone()),
                target_parent: parent_entry.as_ref().map(|e| e.quiet_id.clone()),
                actual_path: None,
                quiet_id: Some(entry.quiet_id.clone()),
                file_moves: Some(planned_file_moves.clone()),
                dir_moves: Some(planned_dir_moves.clone()),
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
            };
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write preparing journal: {e}")))?;

            // 5. Phase 1: Move files/folders on disk + update index + sidecar-ids.json.
            let (file_moves, dir_moves) = if dest_rel != entry.rel {
                match store
                    .relocate_files_only(&[(entry.quiet_id.clone(), dest_rel.clone())])
                    .map_err(|e| SidecarError::from_store_error(e, "relocate_files_only"))
                {
                    Ok(v) => v,
                    Err(err) => {
                        if entry.path.symlink_metadata().is_ok()
                            && dest_path.symlink_metadata().is_err()
                        {
                            let _ = remove_file_durable(&journal_path(&lib_path, &op_id));
                        }
                        return Err(err);
                    }
                }
            } else {
                (vec![], vec![])
            };

            update_id_map_after_moves(
                store,
                &lib_path,
                id,
                &dest_path,
                Some(&entry.quiet_id),
                &file_moves,
                &dir_moves,
            )?;

            // 6. Advance journal -> `files_moved` + fsync.
            journal.state = JournalState::FilesMoved;
            journal.actual_path = Some(dest_path.to_string_lossy().into_owned());
            journal.file_moves = Some(file_moves.clone());
            journal.dir_moves = Some(dir_moves.clone());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write files_moved journal: {e}")))?;

            // 7. Phase 2: Rewrite links across all affected documents using fdl_core.
            let rewritten_docs = store
                .rewrite_links_for_moves(&file_moves, &dir_moves)
                .map_err(|e| SidecarError::from_store_error(e, "rewrite_links_for_moves"))?;

            let final_sha = if entry.is_folder {
                String::new()
            } else {
                sha256_hex(&fs::read(&dest_path).map_err(|e| {
                    SidecarError::from_io(e, &format!("read back {}", dest_path.display()))
                })?)
            };

            // 8. Advance journal -> `links_rewritten` + fsync.
            journal.state = JournalState::LinksRewritten;
            journal.payload_sha256 = final_sha.clone();
            journal.rewritten_docs = Some(rewritten_docs.clone());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write links_rewritten journal: {e}")))?;

            Ok((dest_path, final_sha, kind_str, rewritten_docs, journal))
        })
        .map_err(|e| SidecarError::from_store_error(e, "move batch").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    finalize_committed(&mut store, &lib_path, &mut journal, &dest_path, &final_sha)
        .map_err(|e| e.with_op_id(&op_id))?;

    let dest_rel = rel_of(&lib_path, &dest_path);
    Ok(OkResponse {
        ok: true,
        id: id.to_string(),
        path: dest_path.to_string_lossy().into_owned(),
        rel: (!dest_rel.is_empty()).then_some(dest_rel),
        sha256: final_sha,
        op_id: Some(op_id),
        replayed: None,
        recovered: None,
        title: None,
        kind: Some(kind_str),
        body: None,
        rewritten_docs: Some(rewritten_docs),
        trashed: None,
        asset: Default::default(),
        duplicate: Default::default(),
        import: Default::default(),
    })
}

pub(crate) fn handle_delete(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_str = req.library.trim();
    let id = req.id.trim();
    if lib_str.is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    if id.is_empty() {
        return Err(SidecarError::invalid("`id` must not be empty"));
    }
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    if is_sqlite_name(id) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to delete SQLite table or companion file {id:?}"
        ))
        .with_op_id(&op_id));
    }
    let lib_path = PathBuf::from(lib_str);
    if !library_initialized(&lib_path) {
        return Err(SidecarError::not_found(format!(
            "library does not exist or is not initialized: {}",
            lib_path.display()
        ))
        .with_op_id(&op_id));
    }

    let expected_lower = req
        .expected_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    if let Some(replayed) =
        check_active_or_replay_tree(&lib_path, &op_id, "delete", id, expected_lower.as_deref())?
    {
        return Ok(replayed);
    }

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    let (trash_path, source_sha, kind_str, mut journal) = store
        .batch(|store| -> Result<(PathBuf, String, String, OpJournal), SidecarError> {
            let resolved = match resolve_entry(store, &lib_path, id)? {
                Some(e) => Some(e),
                None => {
                    let _ = store.list();
                    resolve_entry(store, &lib_path, id)?
                }
            };
            let Some(entry) = resolved else {
                return Err(SidecarError::not_found(format!(
                    "entry {id:?} not found in {}",
                    lib_path.display()
                )));
            };

            // 1. Table protection FIRST: refuse deleting SQLite tables or folders containing them.
            guard_table_op(store, &entry, None, false)?;

            // 2. Optional CAS check for documents.
            let source_sha = if entry.is_folder {
                String::new()
            } else {
                let disk_bytes = fs::read(&entry.path).map_err(|e| {
                    SidecarError::from_io(e, &format!("read {}", entry.path.display()))
                })?;
                let actual = sha256_hex(&disk_bytes);
                if let Some(ref exp) = expected_lower {
                    if actual != *exp {
                        return Err(SidecarError::conflict_modified(format!(
                            "sha256 mismatch for {id:?}: expected {exp}, actual {actual}"
                        )));
                    }
                }
                actual
            };

            let trash_path = store.trash_path_of(&entry.quiet_id);
            if trash_path.symlink_metadata().is_ok() {
                return Err(SidecarError::conflict_exists(format!(
                    "trash destination already exists: {}",
                    trash_path.display()
                )));
            }

            let kind_str = kind_str_for(store, &entry);
            let subtree_rels: Vec<String> = store
                .collect_subtree(&entry.quiet_id)
                .into_iter()
                .map(|(_, rel, _, _)| rel)
                .collect();

            // 3. Write-Ahead Journal: `preparing` BEFORE moving to trash.
            let now = now_iso8601_utc();
            let mut journal = OpJournal {
                op_id: op_id.clone(),
                doc_id: id.to_string(),
                kind: kind_str.clone(),
                expected_sha256: expected_lower.clone(),
                payload_sha256: source_sha.clone(),
                planned_path: trash_path.to_string_lossy().into_owned(),
                state: JournalState::Preparing,
                started_at: now.clone(),
                updated_at: now,
                op: Some("delete".to_string()),
                title: None,
                body: None,
                raw_body_sha256: None,
                source_path: Some(entry.path.to_string_lossy().into_owned()),
                source_rel: Some(entry.rel.clone()),
                planned_rel: Some(rel_of(&lib_path, &trash_path)),
                target_parent: None,
                actual_path: None,
                quiet_id: Some(entry.quiet_id.clone()),
                file_moves: None,
                dir_moves: None,
                rewritten_docs: None,
                asset: Default::default(),
                duplicate: Default::default(),
            };
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write preparing journal: {e}")))?;

            // 4. Soft-delete to Quiet's `.quiet/trash/` (NOT hard delete).
            if let Err(err) = store
                .delete(&entry.quiet_id, None)
                .map_err(|e| SidecarError::from_store_error(e, "store.delete"))
            {
                if entry.path.symlink_metadata().is_ok()
                    && trash_path.symlink_metadata().is_err()
                {
                    let _ = remove_file_durable(&journal_path(&lib_path, &op_id));
                }
                return Err(err);
            }

            remove_id_map_entries_for_delete(
                &lib_path,
                id,
                &subtree_rels,
                entry.is_folder.then_some(entry.rel.as_str()),
            )?;

            // 5. Advance journal -> `files_moved` + fsync.
            journal.state = JournalState::FilesMoved;
            journal.actual_path = Some(trash_path.to_string_lossy().into_owned());
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(&lib_path, &journal)
                .map_err(|e| SidecarError::io(format!("write files_moved journal: {e}")))?;

            Ok((trash_path, source_sha, kind_str, journal))
        })
        .map_err(|e| SidecarError::from_store_error(e, "delete batch").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    finalize_committed(&mut store, &lib_path, &mut journal, &trash_path, &source_sha)
        .map_err(|e| e.with_op_id(&op_id))?;

    Ok(OkResponse {
        ok: true,
        id: id.to_string(),
        path: trash_path.to_string_lossy().into_owned(),
        rel: None,
        sha256: source_sha,
        op_id: Some(op_id),
        replayed: None,
        recovered: None,
        title: None,
        kind: Some(kind_str),
        body: None,
        rewritten_docs: None,
        trashed: Some(true),
        asset: Default::default(),
        duplicate: Default::default(),
        import: Default::default(),
    })
}

pub(crate) fn is_tree_journal(j: &OpJournal) -> bool {
    matches!(
        j.state,
        JournalState::FilesMoved | JournalState::LinksRewritten
    ) || matches!(
        j.op.as_deref(),
        Some("rename" | "move" | "delete" | "create_folder")
    )
}

fn derive_moves_for_recovery(
    lib_path: &Path,
    journal: &OpJournal,
    source_path: &Path,
    dest_path: &Path,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let has_files = journal.file_moves.as_ref().is_some_and(|v| !v.is_empty());
    let has_dirs = journal.dir_moves.as_ref().is_some_and(|v| !v.is_empty());
    if has_files || has_dirs {
        return (
            journal.file_moves.clone().unwrap_or_default(),
            journal.dir_moves.clone().unwrap_or_default(),
        );
    }

    let source_rel = journal
        .source_rel
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rel_of(lib_path, source_path));
    let dest_rel = journal
        .planned_rel
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rel_of(lib_path, dest_path));

    if source_rel.is_empty() || dest_rel.is_empty() || source_rel == dest_rel {
        return (vec![], vec![]);
    }

    if journal.kind == "folder" || dest_path.is_dir() {
        let mut file_moves = Vec::new();
        let mut dir_moves = vec![(source_rel.clone(), dest_rel.clone())];
        fn walk_dir(
            dir: &Path,
            old_prefix: &str,
            new_prefix: &str,
            files: &mut Vec<(String, String)>,
            dirs: &mut Vec<(String, String)>,
        ) {
            let Ok(rd) = fs::read_dir(dir) else { return };
            for entry in rd.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let Ok(ft) = entry.file_type() else { continue };
                let old_child = join_rel(old_prefix, &name);
                let new_child = join_rel(new_prefix, &name);
                if ft.is_dir() {
                    dirs.push((old_child.clone(), new_child.clone()));
                    walk_dir(&entry.path(), &old_child, &new_child, files, dirs);
                } else if ft.is_file() {
                    files.push((old_child, new_child));
                }
            }
        }
        walk_dir(dest_path, &source_rel, &dest_rel, &mut file_moves, &mut dir_moves);
        file_moves.sort();
        dir_moves.sort();
        (file_moves, dir_moves)
    } else {
        (vec![(source_rel, dest_rel)], vec![])
    }
}

fn conflict_item(
    op_id: String,
    doc_id: String,
    initial_state: JournalState,
    path: Option<String>,
    sha256: Option<String>,
    code: &'static str,
    message: String,
) -> RecoveryItem {
    RecoveryItem {
        op_id,
        doc_id,
        initial_state: Some(initial_state),
        action: "conflict",
        path,
        sha256,
        rewritten_docs: None,
        asset: Default::default(),
        duplicate: Default::default(),
        code: Some(code),
        message: Some(message),
    }
}

fn complete_links_for_moved(
    store: &mut Store,
    lib_path: &Path,
    journal: &mut OpJournal,
    source_path: &Path,
    dest_path: &Path,
    initial_state: JournalState,
    action_name: &'static str,
) -> RecoveryItem {
    let op_id = journal.op_id.clone();
    let doc_id = journal.doc_id.clone();
    let is_folder = journal.kind == "folder" || dest_path.is_dir();

    if !dest_path.exists() {
        return conflict_item(
            op_id,
            doc_id,
            initial_state,
            Some(dest_path.to_string_lossy().into_owned()),
            None,
            "CONFLICT_MODIFIED",
            format!(
                "files_moved target missing on disk ({}); journal preserved",
                dest_path.display()
            ),
        );
    }

    // Verify destination file SHA if this is a document with a recorded payload_sha256/expected_sha256.
    if !is_folder {
        let disk_bytes = match fs::read(dest_path) {
            Ok(b) => b,
            Err(e) => {
                let se = SidecarError::from_io(e, &format!("read {}", dest_path.display()));
                return conflict_item(
                    op_id,
                    doc_id,
                    initial_state,
                    Some(dest_path.to_string_lossy().into_owned()),
                    None,
                    se.code,
                    se.message,
                );
            }
        };
        let disk_sha = sha256_hex(&disk_bytes);
        let expected_payload = journal.payload_sha256.trim().to_ascii_lowercase();
        let expected_base = journal
            .expected_sha256
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());
        if !expected_payload.is_empty()
            && disk_sha != expected_payload
            && expected_base.as_deref() != Some(disk_sha.as_str())
        {
            return conflict_item(
                op_id,
                doc_id,
                initial_state,
                Some(dest_path.to_string_lossy().into_owned()),
                Some(disk_sha.clone()),
                "CONFLICT_MODIFIED",
                format!(
                    "files_moved sha256 mismatch at {}: disk {disk_sha} != payload_sha256 {expected_payload}; journal preserved",
                    dest_path.display()
                ),
            );
        }
    }

    let (file_moves, dir_moves) = derive_moves_for_recovery(lib_path, journal, source_path, dest_path);

    // Table protection during recovery as well: never write SQLite files.
    let affected_files: Vec<String> = file_moves
        .iter()
        .flat_map(|(a, b)| [a.clone(), b.clone()])
        .collect();
    let affected_dirs: Vec<String> = dir_moves
        .iter()
        .flat_map(|(a, b)| [a.clone(), b.clone()])
        .collect();
    if affected_files.iter().any(|r| is_sqlite_name(r))
        || affected_dirs.iter().any(|r| is_sqlite_name(r))
    {
        return conflict_item(
            op_id,
            doc_id,
            initial_state,
            Some(dest_path.to_string_lossy().into_owned()),
            None,
            "UNSUPPORTED_TABLE_OP",
            "refusing recovery on SQLite table path".to_string(),
        );
    }
    if let Ok(hits) = store.find_table_references(&affected_files, &affected_dirs) {
        if let Some((table_rel, href)) = hits.first() {
            return conflict_item(
                op_id,
                doc_id,
                initial_state,
                Some(dest_path.to_string_lossy().into_owned()),
                None,
                "UNSUPPORTED_TABLE_OP",
                format!(
                    "refusing link rewrite recovery: referenced by SQLite table {table_rel:?} (cell {href:?})"
                ),
            );
        }
    }

    // Ensure Store's index knows about the already-moved files on disk (critical for hand-crafted or pre-index crashes).
    let _ = store.list();

    let batch_res = store
        .batch(|store| -> Result<(Vec<String>, String), SidecarError> {
            let dest_rel = rel_of(lib_path, dest_path);
            let hint_qid = store
                .ids_at(&dest_rel)
                .into_iter()
                .next()
                .or_else(|| find_quiet_id_by_path(store, dest_path))
                .or_else(|| journal.quiet_id.clone());

            update_id_map_after_moves(
                store,
                lib_path,
                &doc_id,
                dest_path,
                hint_qid.as_deref(),
                &file_moves,
                &dir_moves,
            )?;

            let rewritten = store
                .rewrite_links_for_moves(&file_moves, &dir_moves)
                .map_err(|e| SidecarError::from_store_error(e, "recovery rewrite_links_for_moves"))?;

            let final_sha = if is_folder {
                String::new()
            } else {
                sha256_hex(&fs::read(dest_path).map_err(|e| {
                    SidecarError::from_io(e, &format!("read back {}", dest_path.display()))
                })?)
            };

            journal.state = JournalState::LinksRewritten;
            journal.actual_path = Some(dest_path.to_string_lossy().into_owned());
            journal.payload_sha256 = final_sha.clone();
            journal.file_moves = Some(file_moves.clone());
            journal.dir_moves = Some(dir_moves.clone());
            journal.rewritten_docs = Some(rewritten.clone());
            journal.quiet_id = hint_qid;
            journal.updated_at = now_iso8601_utc();
            save_journal_atomic(lib_path, journal)
                .map_err(|e| SidecarError::io(format!("update journal links_rewritten: {e}")))?;

            Ok((rewritten, final_sha))
        })
        .map_err(|e| SidecarError::from_store_error(e, "recover files_moved batch"));

    let (rewritten_docs, final_sha) = match batch_res {
        Ok(Ok(v)) => v,
        Ok(Err(e)) | Err(e) => {
            return conflict_item(
                op_id,
                doc_id,
                initial_state,
                Some(dest_path.to_string_lossy().into_owned()),
                None,
                e.code,
                e.message,
            );
        }
    };

    match finalize_committed(store, lib_path, journal, dest_path, &final_sha) {
        Ok(()) => RecoveryItem {
            op_id,
            doc_id,
            initial_state: Some(initial_state),
            action: action_name,
            path: Some(dest_path.to_string_lossy().into_owned()),
            sha256: Some(final_sha),
            rewritten_docs: Some(rewritten_docs),
            asset: Default::default(),
            duplicate: Default::default(),
            code: None,
            message: Some(
                "completed link rewriting for moved entry and committed journal".to_string(),
            ),
        },
        Err(e) => conflict_item(
            op_id,
            doc_id,
            initial_state,
            Some(dest_path.to_string_lossy().into_owned()),
            Some(final_sha),
            e.code,
            e.message,
        ),
    }
}

pub(crate) fn recover_tree_op(
    store: &mut Store,
    lib_path: &Path,
    mut journal: OpJournal,
) -> RecoveryItem {
    let initial_state = journal.state;
    let op_id = journal.op_id.clone();
    let doc_id = journal.doc_id.clone();
    let op_kind = journal.op.clone().unwrap_or_else(|| "move".to_string());

    let dest_path = journal
        .actual_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|p| resolve_journal_path(lib_path, p))
        .unwrap_or_else(|| resolve_journal_path(lib_path, &journal.planned_path));
    let source_path = journal
        .source_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|p| resolve_journal_path(lib_path, p))
        .or_else(|| {
            journal
                .source_rel
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|r| lib_path.join(r))
        });

    match journal.state {
        JournalState::Committed => {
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
                            trashed: (op_kind == "delete").then_some(true),
                            asset: Default::default(),
                            duplicate: Default::default(),
                            path: dest_path.to_string_lossy().into_owned(),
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
                    path: Some(dest_path.to_string_lossy().into_owned()),
                    sha256: Some(final_sha),
                    rewritten_docs: journal.rewritten_docs,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: None,
                    message: None,
                },
                Ok(Err(e)) | Err(e) => conflict_item(
                    op_id,
                    doc_id,
                    initial_state,
                    Some(dest_path.to_string_lossy().into_owned()),
                    None,
                    e.code,
                    e.message,
                ),
            }
        }

        JournalState::LinksRewritten => {
            if !dest_path.exists() {
                return conflict_item(
                    op_id,
                    doc_id,
                    initial_state,
                    Some(dest_path.to_string_lossy().into_owned()),
                    None,
                    "CONFLICT_MODIFIED",
                    format!(
                        "links_rewritten target missing on disk ({}); journal preserved",
                        dest_path.display()
                    ),
                );
            }
            let _ = store.list();
            let final_sha = if journal.kind == "folder" || dest_path.is_dir() {
                String::new()
            } else {
                match fs::read(&dest_path) {
                    Ok(b) => sha256_hex(&b),
                    Err(e) => {
                        let se = SidecarError::from_io(e, &format!("read {}", dest_path.display()));
                        return conflict_item(
                            op_id,
                            doc_id,
                            initial_state,
                            Some(dest_path.to_string_lossy().into_owned()),
                            None,
                            se.code,
                            se.message,
                        );
                    }
                }
            };
            let dest_rel = rel_of(lib_path, &dest_path);
            let hint_qid = store
                .ids_at(&dest_rel)
                .into_iter()
                .next()
                .or_else(|| journal.quiet_id.clone());
            let _ = ensure_id_map_entry(store, lib_path, &doc_id, &dest_path, hint_qid.as_deref());
            match finalize_committed(store, lib_path, &mut journal, &dest_path, &final_sha) {
                Ok(()) => RecoveryItem {
                    op_id,
                    doc_id,
                    initial_state: Some(initial_state),
                    action: "finalized_links_rewritten",
                    path: Some(dest_path.to_string_lossy().into_owned()),
                    sha256: Some(final_sha),
                    rewritten_docs: journal.rewritten_docs,
                    asset: Default::default(),
                    duplicate: Default::default(),
                    code: None,
                    message: Some(
                        "links already rewritten; marked committed and cleaned journal".to_string(),
                    ),
                },
                Err(e) => conflict_item(
                    op_id,
                    doc_id,
                    initial_state,
                    Some(dest_path.to_string_lossy().into_owned()),
                    Some(final_sha),
                    e.code,
                    e.message,
                ),
            }
        }

        JournalState::FilesMoved => match op_kind.as_str() {
            "delete" => {
                if !dest_path.exists() {
                    return conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(dest_path.to_string_lossy().into_owned()),
                        None,
                        "CONFLICT_MODIFIED",
                        format!(
                            "delete files_moved trash item missing ({}); journal preserved",
                            dest_path.display()
                        ),
                    );
                }
                let deleted_rel = journal.source_rel.clone().unwrap_or_default();
                let deleted_rels = if deleted_rel.is_empty() {
                    vec![]
                } else {
                    vec![deleted_rel.clone()]
                };
                let _ = remove_id_map_entries_for_delete(
                    lib_path,
                    &doc_id,
                    &deleted_rels,
                    (journal.kind == "folder").then_some(deleted_rel.as_str()),
                );
                let final_sha = journal.payload_sha256.clone();
                match finalize_committed(store, lib_path, &mut journal, &dest_path, &final_sha) {
                    Ok(()) => RecoveryItem {
                        op_id,
                        doc_id,
                        initial_state: Some(initial_state),
                        action: "finalized_delete",
                        path: Some(dest_path.to_string_lossy().into_owned()),
                        sha256: Some(final_sha),
                        rewritten_docs: None,
                        asset: Default::default(),
                        duplicate: Default::default(),
                        code: None,
                        message: Some("delete already moved to trash; committed journal".to_string()),
                    },
                    Err(e) => conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(dest_path.to_string_lossy().into_owned()),
                        Some(final_sha),
                        e.code,
                        e.message,
                    ),
                }
            }
            "create_folder" => {
                if !dest_path.is_dir() {
                    return conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(dest_path.to_string_lossy().into_owned()),
                        None,
                        "CONFLICT_MODIFIED",
                        format!(
                            "create_folder directory missing ({}); journal preserved",
                            dest_path.display()
                        ),
                    );
                }
                let _ = store.list();
                let dest_rel = rel_of(lib_path, &dest_path);
                let hint_qid = store
                    .ids_at(&dest_rel)
                    .into_iter()
                    .next()
                    .or_else(|| journal.quiet_id.clone());
                let _ = ensure_id_map_entry(store, lib_path, &doc_id, &dest_path, hint_qid.as_deref());
                match finalize_committed(store, lib_path, &mut journal, &dest_path, "") {
                    Ok(()) => RecoveryItem {
                        op_id,
                        doc_id,
                        initial_state: Some(initial_state),
                        action: "finalized_create_folder",
                        path: Some(dest_path.to_string_lossy().into_owned()),
                        sha256: Some(String::new()),
                        rewritten_docs: None,
                        asset: Default::default(),
                        duplicate: Default::default(),
                        code: None,
                        message: None,
                    },
                    Err(e) => conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(dest_path.to_string_lossy().into_owned()),
                        None,
                        e.code,
                        e.message,
                    ),
                }
            }
            _ => {
                // `rename` or `move` in `files_moved` state -> complete link rewriting!
                let src = source_path.unwrap_or_else(|| dest_path.clone());
                complete_links_for_moved(
                    store,
                    lib_path,
                    &mut journal,
                    &src,
                    &dest_path,
                    initial_state,
                    "completed_files_moved",
                )
            }
        },

        JournalState::Preparing => match op_kind.as_str() {
            "create_folder" => {
                if dest_path.is_dir() {
                    let _ = store.list();
                    let dest_rel = rel_of(lib_path, &dest_path);
                    let hint_qid = store
                        .ids_at(&dest_rel)
                        .into_iter()
                        .next()
                        .or_else(|| journal.quiet_id.clone());
                    let _ = ensure_id_map_entry(store, lib_path, &doc_id, &dest_path, hint_qid.as_deref());
                    return match finalize_committed(store, lib_path, &mut journal, &dest_path, "") {
                        Ok(()) => RecoveryItem {
                            op_id,
                            doc_id,
                            initial_state: Some(initial_state),
                            action: "adopted_preparing",
                            path: Some(dest_path.to_string_lossy().into_owned()),
                            sha256: Some(String::new()),
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: None,
                            message: None,
                        },
                        Err(e) => conflict_item(
                            op_id,
                            doc_id,
                            initial_state,
                            Some(dest_path.to_string_lossy().into_owned()),
                            None,
                            e.code,
                            e.message,
                        ),
                    };
                }
                if dest_path.symlink_metadata().is_ok() {
                    return conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(dest_path.to_string_lossy().into_owned()),
                        None,
                        "CONFLICT_EXISTS",
                        format!("non-directory already exists at {}", dest_path.display()),
                    );
                }
                let Some(title) = journal.title.clone().filter(|s| !s.trim().is_empty()) else {
                    let _ = remove_file_durable(&journal_path(lib_path, &op_id));
                    return RecoveryItem {
                        op_id,
                        doc_id,
                        initial_state: Some(initial_state),
                        action: "aborted_preparing_no_payload",
                        path: Some(dest_path.to_string_lossy().into_owned()),
                        sha256: None,
                        rewritten_docs: None,
                        asset: Default::default(),
                        duplicate: Default::default(),
                        code: None,
                        message: Some("create_folder preparing journal had no title; cleaned".to_string()),
                    };
                };
                let parent_qid = journal.target_parent.clone();
                let res = store
                    .batch(|store| -> Result<PathBuf, SidecarError> {
                        let qid = store
                            .create_folder(&title, parent_qid.as_deref())
                            .map_err(|e| SidecarError::from_store_error(e, "redo create_folder"))?;
                        let actual = store.folder_dir(Some(&qid)).unwrap_or_else(|| dest_path.clone());
                        ensure_id_map_entry(store, lib_path, &doc_id, &actual, Some(&qid))?;
                        journal.quiet_id = Some(qid);
                        journal.actual_path = Some(actual.to_string_lossy().into_owned());
                        journal.state = JournalState::FilesMoved;
                        journal.updated_at = now_iso8601_utc();
                        save_journal_atomic(lib_path, &journal)
                            .map_err(|e| SidecarError::io(format!("update journal: {e}")))?;
                        Ok(actual)
                    })
                    .map_err(|e| SidecarError::from_store_error(e, "redo create_folder batch"));
                match res {
                    Ok(Ok(actual)) => match finalize_committed(store, lib_path, &mut journal, &actual, "") {
                        Ok(()) => RecoveryItem {
                            op_id,
                            doc_id,
                            initial_state: Some(initial_state),
                            action: "redone_preparing",
                            path: Some(actual.to_string_lossy().into_owned()),
                            sha256: Some(String::new()),
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: None,
                            message: Some("preparing create_folder safely redone and committed".to_string()),
                        },
                        Err(e) => conflict_item(op_id, doc_id, initial_state, Some(actual.to_string_lossy().into_owned()), None, e.code, e.message),
                    },
                    Ok(Err(e)) | Err(e) => conflict_item(op_id, doc_id, initial_state, Some(dest_path.to_string_lossy().into_owned()), None, e.code, e.message),
                }
            }

            "delete" => {
                let src_exists = source_path.as_ref().is_some_and(|p| p.exists());
                let trash_exists = dest_path.exists();
                if !src_exists && trash_exists {
                    let deleted_rel = journal.source_rel.clone().unwrap_or_default();
                    let deleted_rels = if deleted_rel.is_empty() { vec![] } else { vec![deleted_rel.clone()] };
                    let _ = remove_id_map_entries_for_delete(
                        lib_path,
                        &doc_id,
                        &deleted_rels,
                        (journal.kind == "folder").then_some(deleted_rel.as_str()),
                    );
                    let sha = journal.payload_sha256.clone();
                    return match finalize_committed(store, lib_path, &mut journal, &dest_path, &sha) {
                        Ok(()) => RecoveryItem {
                            op_id,
                            doc_id,
                            initial_state: Some(initial_state),
                            action: "adopted_preparing",
                            path: Some(dest_path.to_string_lossy().into_owned()),
                            sha256: Some(sha),
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: None,
                            message: Some("preparing delete already moved to trash; committed".to_string()),
                        },
                        Err(e) => conflict_item(op_id, doc_id, initial_state, Some(dest_path.to_string_lossy().into_owned()), Some(sha), e.code, e.message),
                    };
                }
                if !src_exists {
                    return conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        source_path.map(|p| p.to_string_lossy().into_owned()),
                        None,
                        "NOT_FOUND",
                        "preparing delete source missing on disk and not in trash; journal preserved".to_string(),
                    );
                }
                let src = source_path.unwrap();
                let res = store
                    .batch(|store| -> Result<(PathBuf, String), SidecarError> {
                        let Some(entry) = resolve_entry(store, lib_path, &doc_id)?
                            .or_else(|| {
                                journal
                                    .quiet_id
                                    .as_deref()
                                    .and_then(|q| entry_from_quiet_id(store, lib_path, q))
                            })
                        else {
                            return Err(SidecarError::not_found(format!(
                                "cannot resolve {doc_id:?} for preparing delete redo"
                            )));
                        };
                        guard_table_op(store, &entry, None, false)?;
                        let sha = if entry.is_folder {
                            String::new()
                        } else {
                            let actual = sha256_hex(&fs::read(&src).map_err(|e| {
                                SidecarError::from_io(e, &format!("read {}", src.display()))
                            })?);
                            if let Some(exp) = journal.expected_sha256.as_deref().map(str::to_ascii_lowercase) {
                                if actual != exp {
                                    return Err(SidecarError::conflict_modified(format!(
                                        "preparing delete sha mismatch: expected {exp}, actual {actual}"
                                    )));
                                }
                            }
                            actual
                        };
                        let tpath = store.trash_path_of(&entry.quiet_id);
                        let subtree_rels: Vec<String> = store
                            .collect_subtree(&entry.quiet_id)
                            .into_iter()
                            .map(|(_, rel, _, _)| rel)
                            .collect();
                        store
                            .delete(&entry.quiet_id, None)
                            .map_err(|e| SidecarError::from_store_error(e, "redo delete"))?;
                        remove_id_map_entries_for_delete(
                            lib_path,
                            &doc_id,
                            &subtree_rels,
                            entry.is_folder.then_some(entry.rel.as_str()),
                        )?;
                        journal.state = JournalState::FilesMoved;
                        journal.actual_path = Some(tpath.to_string_lossy().into_owned());
                        journal.updated_at = now_iso8601_utc();
                        save_journal_atomic(lib_path, &journal)
                            .map_err(|e| SidecarError::io(format!("update journal: {e}")))?;
                        Ok((tpath, sha))
                    })
                    .map_err(|e| SidecarError::from_store_error(e, "redo delete batch"));
                match res {
                    Ok(Ok((tpath, sha))) => match finalize_committed(store, lib_path, &mut journal, &tpath, &sha) {
                        Ok(()) => RecoveryItem {
                            op_id,
                            doc_id,
                            initial_state: Some(initial_state),
                            action: "redone_preparing",
                            path: Some(tpath.to_string_lossy().into_owned()),
                            sha256: Some(sha),
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: None,
                            message: Some("preparing delete safely redone and committed".to_string()),
                        },
                        Err(e) => conflict_item(op_id, doc_id, initial_state, Some(tpath.to_string_lossy().into_owned()), Some(sha), e.code, e.message),
                    },
                    Ok(Err(e)) | Err(e) => conflict_item(op_id, doc_id, initial_state, Some(src.to_string_lossy().into_owned()), None, e.code, e.message),
                }
            }

            // `rename` or `move` in `preparing` state!
            _ => {
                let Some(src) = source_path else {
                    return conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(dest_path.to_string_lossy().into_owned()),
                        None,
                        "INVALID_REQUEST",
                        "preparing rename/move journal missing source_path; journal preserved".to_string(),
                    );
                };
                let same_case_only =
                    src.to_string_lossy().to_lowercase() == dest_path.to_string_lossy().to_lowercase();
                let src_exists = src.exists();
                let dest_exists = dest_path.exists();

                // Case A: File already moved before crash (source gone, dest present) -> run link rewrite!
                if !src_exists && dest_exists {
                    return complete_links_for_moved(
                        store,
                        lib_path,
                        &mut journal,
                        &src,
                        &dest_path,
                        initial_state,
                        "completed_preparing_after_move",
                    );
                }

                // Case B: Neither exists -> cannot recover.
                if !src_exists && !dest_exists {
                    return conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(src.to_string_lossy().into_owned()),
                        None,
                        "NOT_FOUND",
                        "preparing rename/move: neither source nor destination exists on disk; journal preserved"
                            .to_string(),
                    );
                }

                // Case C: Both exist (and not case-only same path) -> CONFLICT_EXISTS, never overwrite!
                if src_exists && dest_exists && !same_case_only {
                    return conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(dest_path.to_string_lossy().into_owned()),
                        None,
                        "CONFLICT_EXISTS",
                        format!(
                            "preparing rename/move conflict: destination {} already exists; journal preserved",
                            dest_path.display()
                        ),
                    );
                }

                // Case D: Source still at original path, dest absent -> safely redo entire staged move!
                let dest_rel = journal
                    .planned_rel
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| rel_of(lib_path, &dest_path));
                let _ = store.list();

                let redo_res = store
                    .batch(|store| -> Result<(Vec<String>, String), SidecarError> {
                        let Some(entry) = resolve_entry(store, lib_path, &doc_id)?
                            .or_else(|| {
                                journal
                                    .quiet_id
                                    .as_deref()
                                    .and_then(|q| entry_from_quiet_id(store, lib_path, q))
                            })
                            .or_else(|| {
                                let srel = rel_of(lib_path, &src);
                                store
                                    .ids_at(&srel)
                                    .into_iter()
                                    .next()
                                    .and_then(|q| entry_from_quiet_id(store, lib_path, &q))
                            })
                        else {
                            return Err(SidecarError::not_found(format!(
                                "cannot resolve {doc_id:?} during preparing {op_kind} redo"
                            )));
                        };

                        guard_table_op(store, &entry, Some(&dest_rel), true)?;

                        if !entry.is_folder {
                            let disk_sha = sha256_hex(&fs::read(&entry.path).map_err(|e| {
                                SidecarError::from_io(e, &format!("read {}", entry.path.display()))
                            })?);
                            if let Some(exp) = journal
                                .expected_sha256
                                .as_deref()
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                            {
                                if disk_sha != exp {
                                    return Err(SidecarError::conflict_modified(format!(
                                        "preparing {op_kind} conflict for {doc_id:?}: disk sha {disk_sha} != expected {exp}"
                                    )));
                                }
                            }
                        }

                        if dest_rel != entry.rel {
                            check_dest_conflict(&entry.path, &dest_path, &dest_rel)?;
                        }

                        let (file_moves, dir_moves) = if dest_rel != entry.rel {
                            store
                                .relocate_files_only(&[(entry.quiet_id.clone(), dest_rel.clone())])
                                .map_err(|e| SidecarError::from_store_error(e, "redo relocate_files_only"))?
                        } else {
                            (vec![], vec![])
                        };

                        if op_kind == "rename" && !entry.is_folder && journal.kind == "doc" {
                            if let Some(ref t) = journal.title {
                                store
                                    .update_xml_title(&entry.quiet_id, t)
                                    .map_err(|e| SidecarError::from_store_error(e, "redo update_xml_title"))?;
                            }
                        }

                        update_id_map_after_moves(
                            store,
                            lib_path,
                            &doc_id,
                            &dest_path,
                            Some(&entry.quiet_id),
                            &file_moves,
                            &dir_moves,
                        )?;

                        journal.state = JournalState::FilesMoved;
                        journal.actual_path = Some(dest_path.to_string_lossy().into_owned());
                        journal.file_moves = Some(file_moves.clone());
                        journal.dir_moves = Some(dir_moves.clone());
                        journal.updated_at = now_iso8601_utc();
                        save_journal_atomic(lib_path, &journal)
                            .map_err(|e| SidecarError::io(format!("update journal files_moved: {e}")))?;

                        let rewritten = store
                            .rewrite_links_for_moves(&file_moves, &dir_moves)
                            .map_err(|e| SidecarError::from_store_error(e, "redo rewrite_links_for_moves"))?;

                        let final_sha = if entry.is_folder {
                            String::new()
                        } else {
                            sha256_hex(&fs::read(&dest_path).map_err(|e| {
                                SidecarError::from_io(e, &format!("read back {}", dest_path.display()))
                            })?)
                        };

                        journal.state = JournalState::LinksRewritten;
                        journal.payload_sha256 = final_sha.clone();
                        journal.rewritten_docs = Some(rewritten.clone());
                        journal.updated_at = now_iso8601_utc();
                        save_journal_atomic(lib_path, &journal)
                            .map_err(|e| SidecarError::io(format!("update journal links_rewritten: {e}")))?;

                        Ok((rewritten, final_sha))
                    })
                    .map_err(|e| SidecarError::from_store_error(e, "redo preparing tree op batch"));

                match redo_res {
                    Ok(Ok((rewritten, final_sha))) => {
                        match finalize_committed(store, lib_path, &mut journal, &dest_path, &final_sha) {
                            Ok(()) => RecoveryItem {
                                op_id,
                                doc_id,
                                initial_state: Some(initial_state),
                                action: "redone_preparing",
                                path: Some(dest_path.to_string_lossy().into_owned()),
                                sha256: Some(final_sha),
                                rewritten_docs: Some(rewritten),
                                asset: Default::default(),
                                duplicate: Default::default(),
                                code: None,
                                message: Some(format!(
                                    "preparing {op_kind} safely redone and committed"
                                )),
                            },
                            Err(e) => conflict_item(
                                op_id,
                                doc_id,
                                initial_state,
                                Some(dest_path.to_string_lossy().into_owned()),
                                Some(final_sha),
                                e.code,
                                e.message,
                            ),
                        }
                    }
                    Ok(Err(e)) | Err(e) => conflict_item(
                        op_id,
                        doc_id,
                        initial_state,
                        Some(src.to_string_lossy().into_owned()),
                        None,
                        e.code,
                        e.message,
                    ),
                }
            }
        },

        JournalState::BodyCommitted
        | JournalState::Copying
        | JournalState::AssetCopied
        | JournalState::ReferenceWritten => conflict_item(
            op_id,
            doc_id,
            initial_state,
            Some(dest_path.to_string_lossy().into_owned()),
            None,
            "INVALID_REQUEST",
            format!("unexpected state {:?} for tree op {op_kind:?}", journal.state),
        ),
    }
}
