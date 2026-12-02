use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use fdl_core::store::{DocKind, Store, file_name_for};

use crate::format;
use crate::journal::{
    DuplicateCompletedItem, DuplicateJournalFields, DuplicatePlanItem, DuplicateResultFields,
    JournalState, OpJournal, OpReceipt, RecoveryItem, journal_path, load_journal, load_receipts,
    now_iso8601_utc, record_receipt_atomic, remove_file_durable, save_journal_atomic, sha256_hex,
    validate_op_id, write_bytes_atomic,
};
use crate::tree::{
    self, ResolvedEntry, base_name_of, is_sqlite_name, join_rel, kind_str_for, parent_rel_of,
};
use crate::{
    IdEntry, OkResponse, Request, SidecarError, ensure_id_map_entry, library_initialized,
    load_id_map, rel_of, resolve_journal_path, save_id_map_atomic,
};

pub(crate) fn is_duplicate_journal(j: &OpJournal) -> bool {
    matches!(j.op.as_deref(), Some("duplicate")) || matches!(j.state, JournalState::Copying)
}

/// Reject any duplicate operation whose source, subtree, or destination involves `.sqlite` / `DocKind::Table`.
/// Strictly read-only: never modifies disk.
fn guard_duplicate_table_op(
    store: &Store,
    lib_path: &Path,
    entry: &ResolvedEntry,
    raw_title: &str,
    dest_root_rel: &str,
) -> Result<(), SidecarError> {
    if entry.kind == DocKind::Table || is_sqlite_name(&entry.rel) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to duplicate SQLite table {:?}",
            entry.rel
        )));
    }
    if is_sqlite_name(raw_title) || is_sqlite_name(dest_root_rel) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to duplicate to SQLite table path {dest_root_rel:?}"
        )));
    }
    let dest_root_path = lib_path.join(dest_root_rel);
    if dest_root_path.is_file() && is_sqlite_name(&dest_root_path.to_string_lossy()) {
        return Err(SidecarError::unsupported_table_op(format!(
            "duplicate destination conflicts with SQLite table {dest_root_rel:?}"
        )));
    }
    for qid in store.ids_at(dest_root_rel) {
        if store.kind(&qid) == DocKind::Table {
            return Err(SidecarError::unsupported_table_op(format!(
                "duplicate destination {dest_root_rel:?} conflicts with indexed SQLite table"
            )));
        }
    }

    for (_qid, rel, _is_folder, kind) in store.collect_subtree(&entry.quiet_id) {
        if kind == DocKind::Table || is_sqlite_name(&rel) {
            return Err(SidecarError::unsupported_table_op(format!(
                "refusing to duplicate folder containing SQLite table {rel:?}"
            )));
        }
    }
    if entry.is_folder && tree::dir_contains_sqlite_on_disk(&entry.path) {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to duplicate folder {:?} containing a .sqlite file",
            entry.rel
        )));
    }

    Ok(())
}

fn file_kind_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("md") => "md",
        Some("xml") => "doc",
        Some("excalidraw") => "board",
        _ => "file",
    }
}

/// Walk the source entry deterministically in parent-before-child sorted order to build the manifest.
fn collect_duplicate_plan(
    store: &Store,
    lib_path: &Path,
    entry: &ResolvedEntry,
    dest_root_rel: &str,
) -> Result<Vec<DuplicatePlanItem>, SidecarError> {
    if !entry.is_folder {
        let bytes = fs::read(&entry.path)
            .map_err(|e| SidecarError::from_io(e, &format!("read {}", entry.path.display())))?;
        let sha = sha256_hex(&bytes);
        return Ok(vec![DuplicatePlanItem {
            rel: entry.rel.clone(),
            id: entry.quiet_id.clone(),
            kind: kind_str_for(store, entry),
            dest_rel: dest_root_rel.to_string(),
            sha256: Some(sha),
        }]);
    }

    let mut plan = vec![DuplicatePlanItem {
        rel: entry.rel.clone(),
        id: entry.quiet_id.clone(),
        kind: "folder".to_string(),
        dest_rel: dest_root_rel.to_string(),
        sha256: None,
    }];

    fn walk_dir(
        store: &Store,
        lib_path: &Path,
        dir: &Path,
        cur_src_rel: &str,
        cur_dst_rel: &str,
        plan: &mut Vec<DuplicatePlanItem>,
    ) -> Result<(), SidecarError> {
        let rd = fs::read_dir(dir)
            .map_err(|e| SidecarError::from_io(e, &format!("read_dir {}", dir.display())))?;
        let mut entries: Vec<(String, PathBuf, fs::FileType)> = Vec::new();
        for item in rd {
            let item = item
                .map_err(|e| SidecarError::from_io(e, &format!("read_dir entry {}", dir.display())))?;
            let Some(name) = item.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let ft = item.file_type().map_err(|e| {
                SidecarError::from_io(e, &format!("file_type {}", item.path().display()))
            })?;
            if ft.is_symlink() {
                continue;
            }
            entries.push((name, item.path(), ft));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, path, ft) in entries {
            let child_src_rel = join_rel(cur_src_rel, &name);
            let child_dst_rel = join_rel(cur_dst_rel, &name);

            if is_sqlite_name(&name) || is_sqlite_name(&child_src_rel) || is_sqlite_name(&child_dst_rel) {
                return Err(SidecarError::unsupported_table_op(format!(
                    "refusing to duplicate folder containing SQLite table {child_src_rel:?}"
                )));
            }

            let dst_abs = lib_path.join(&child_dst_rel);
            if dst_abs.symlink_metadata().is_ok() {
                return Err(SidecarError::conflict_exists(format!(
                    "duplicate target already exists: {child_dst_rel} ({})",
                    dst_abs.display()
                )));
            }

            let qid = store
                .ids_at(&child_src_rel)
                .into_iter()
                .next()
                .unwrap_or_default();

            if ft.is_dir() {
                plan.push(DuplicatePlanItem {
                    rel: child_src_rel.clone(),
                    id: qid,
                    kind: "folder".to_string(),
                    dest_rel: child_dst_rel.clone(),
                    sha256: None,
                });
                walk_dir(store, lib_path, &path, &child_src_rel, &child_dst_rel, plan)?;
            } else if ft.is_file() {
                let bytes = fs::read(&path)
                    .map_err(|e| SidecarError::from_io(e, &format!("read {}", path.display())))?;
                let sha = sha256_hex(&bytes);
                let kind = file_kind_for_path(&path).to_string();
                plan.push(DuplicatePlanItem {
                    rel: child_src_rel,
                    id: qid,
                    kind,
                    dest_rel: child_dst_rel,
                    sha256: Some(sha),
                });
            }
        }
        Ok(())
    }

    walk_dir(
        store,
        lib_path,
        &entry.path,
        &entry.rel,
        dest_root_rel,
        &mut plan,
    )?;

    Ok(plan)
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

fn duplicate_result_fields(journal: &OpJournal) -> DuplicateResultFields {
    let completed = journal.duplicate.completed_items.clone().unwrap_or_default();
    let count = completed.len();
    let root_id = journal
        .duplicate
        .result_root_id
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| journal.quiet_id.clone().filter(|s| !s.is_empty()));
    DuplicateResultFields {
        result_root_id: root_id,
        source_id: Some(journal.doc_id.clone()),
        copied_count: Some(count),
        copied_items: Some(completed),
    }
}

fn finalize_duplicate_committed(
    store: &mut Store,
    lib_path: &Path,
    journal: &mut OpJournal,
    dest_root_path: &Path,
    final_sha256: &str,
) -> Result<(), SidecarError> {
    let dup_fields = duplicate_result_fields(journal);
    let root_id = dup_fields
        .result_root_id
        .clone()
        .unwrap_or_else(|| journal.doc_id.clone());

    store
        .batch(|store| -> Result<(), SidecarError> {
            let _ = ensure_id_map_entry(
                store,
                lib_path,
                &root_id,
                dest_root_path,
                journal.quiet_id.as_deref(),
            );

            let now = now_iso8601_utc();
            let receipt = OpReceipt {
                op_id: journal.op_id.clone(),
                doc_id: journal.doc_id.clone(),
                kind: journal.kind.clone(),
                expected_sha256: journal.expected_sha256.clone(),
                payload_sha256: final_sha256.to_string(),
                raw_body_sha256: journal.raw_body_sha256.clone(),
                op: journal.op.clone(),
                rewritten_docs: journal.rewritten_docs.clone(),
                trashed: None,
                asset: Default::default(),
                duplicate: dup_fields.clone(),
                path: dest_root_path.to_string_lossy().into_owned(),
                sha256: final_sha256.to_string(),
                committed_at: now.clone(),
            };
            record_receipt_atomic(lib_path, receipt)
                .map_err(|e| SidecarError::io(format!("record receipt {}: {e}", journal.op_id)))?;

            journal.state = JournalState::Committed;
            journal.payload_sha256 = final_sha256.to_string();
            journal.actual_path = Some(dest_root_path.to_string_lossy().into_owned());
            journal.updated_at = now;
            save_journal_atomic(lib_path, journal).map_err(|e| {
                SidecarError::io(format!("update journal committed {}: {e}", journal.op_id))
            })?;

            let jpath = journal_path(lib_path, &journal.op_id);
            remove_file_durable(&jpath)
                .map_err(|e| SidecarError::io(format!("remove journal {}: {e}", jpath.display())))?;
            Ok(())
        })
        .map_err(|e| SidecarError::from_store_error(e, "finalize duplicate commit batch"))?
}

fn check_active_or_replay_duplicate(
    lib_path: &Path,
    op_id: &str,
    source_id: &str,
) -> Result<Option<OkResponse>, SidecarError> {
    let jpath = journal_path(lib_path, op_id);
    if let Some(existing_journal) = load_journal(&jpath).map_err(|e| {
        SidecarError::io(format!("load journal {}: {e}", jpath.display())).with_op_id(op_id)
    })? {
        if existing_journal.doc_id != source_id {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} already exists in journal for doc_id {:?}, cannot reuse for {source_id:?}",
                existing_journal.doc_id
            ))
            .with_op_id(op_id));
        }
        let mut store = Store::open_for_tools(lib_path.to_path_buf())
            .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(op_id))?;
        let item = recover_duplicate_op(&mut store, lib_path, existing_journal);
        return crate::recovery_item_to_response(item).map(Some);
    }

    let receipts = load_receipts(lib_path)
        .map_err(|e| SidecarError::io(format!("load op receipts: {e}")).with_op_id(op_id))?;
    let Some(receipt) = receipts.ops.get(op_id) else {
        return Ok(None);
    };
    if receipt.doc_id != source_id {
        return Err(SidecarError::conflict_modified(format!(
            "op_id {op_id:?} was already committed for doc_id {:?}, cannot reuse for {source_id:?}",
            receipt.doc_id
        ))
        .with_op_id(op_id));
    }
    if let Some(prev_op) = receipt.op.as_deref() {
        if prev_op != "duplicate" {
            return Err(SidecarError::conflict_modified(format!(
                "op_id {op_id:?} was already committed for op {prev_op:?}, cannot reuse for \"duplicate\""
            ))
            .with_op_id(op_id));
        }
    }

    let result_id = receipt
        .duplicate
        .result_root_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| receipt.doc_id.clone());

    let receipt_rel = rel_of(lib_path, Path::new(&receipt.path));
    Ok(Some(OkResponse {
        ok: true,
        id: result_id,
        path: receipt.path.clone(),
        rel: (!receipt_rel.is_empty()).then_some(receipt_rel),
        sha256: receipt.sha256.clone(),
        op_id: Some(op_id.to_string()),
        replayed: Some(true),
        recovered: None,
        title: None,
        kind: Some(receipt.kind.clone()),
        body: None,
        rewritten_docs: receipt.rewritten_docs.clone(),
        trashed: None,
        asset: Default::default(),
        duplicate: receipt.duplicate.clone(),
        import: Default::default(),
    }))
}

#[derive(Debug)]
enum CopyStepError {
    SourceMissing(String),
    Sidecar(SidecarError),
}

impl From<SidecarError> for CopyStepError {
    fn from(e: SidecarError) -> Self {
        Self::Sidecar(e)
    }
}

/// Execute all remaining items in `journal.duplicate.source_items`, persisting progress
/// item-by-item to `.quiet/host-ops/<op_id>.json` with fsync.
/// Safe and idempotent for both initial execution and roll-forward crash recovery.
fn execute_copy_items(
    store: &mut Store,
    lib_path: &Path,
    journal: &mut OpJournal,
    custom_root_ext_id: Option<&str>,
) -> Result<(), CopyStepError> {
    let source_items = journal
        .duplicate
        .source_items
        .clone()
        .unwrap_or_default();
    if source_items.is_empty() {
        return Err(CopyStepError::Sidecar(SidecarError::invalid(
            "duplicate journal has empty source_items manifest",
        )));
    }

    let planned_root_rel = journal
        .planned_rel
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| source_items[0].dest_rel.clone());
    let single_item = source_items.len() == 1;

    if journal.state == JournalState::Preparing {
        journal.state = JournalState::Copying;
        journal.updated_at = now_iso8601_utc();
        save_journal_atomic(lib_path, journal)
            .map_err(|e| SidecarError::io(format!("write copying journal: {e}")))?;
    }

    let mut completed_items = journal
        .duplicate
        .completed_items
        .clone()
        .unwrap_or_default();
    let mut completed_by_src: HashMap<String, usize> = HashMap::new();
    let mut dest_rel_to_id: HashMap<String, String> = HashMap::new();
    for (idx, c) in completed_items.iter().enumerate() {
        completed_by_src.insert(c.source_rel.clone(), idx);
        if !c.dest_id.is_empty() {
            dest_rel_to_id.insert(c.dest_rel.clone(), c.dest_id.clone());
        }
    }

    for item in &source_items {
        let src_path = lib_path.join(&item.rel);
        let dst_path = lib_path.join(&item.dest_rel);

        if is_sqlite_name(&item.rel) || is_sqlite_name(&item.dest_rel) {
            return Err(CopyStepError::Sidecar(SidecarError::unsupported_table_op(
                format!("refusing to copy SQLite table item {:?}", item.rel),
            )));
        }

        // Skip items already recorded in `completed_items` AND present on disk.
        if let Some(&idx) = completed_by_src.get(&item.rel) {
            let exists_on_disk = if item.kind == "folder" {
                dst_path.is_dir()
            } else {
                dst_path.is_file()
            };
            if exists_on_disk {
                // Ensure `result_root_id` is populated if root was already completed.
                if item.dest_rel == planned_root_rel
                    && journal
                        .duplicate
                        .result_root_id
                        .as_deref()
                        .unwrap_or("")
                        .is_empty()
                {
                    let root_id = completed_items[idx].dest_id.clone();
                    if !root_id.is_empty() {
                        journal.duplicate.result_root_id = Some(root_id.clone());
                        journal.quiet_id = Some(root_id);
                    }
                }
                continue;
            }
            // Item was listed as completed but missing on disk (e.g. crash before parent dir fsync):
            // remove stale entry and re-copy cleanly below.
            completed_items.remove(idx);
            completed_by_src.clear();
            for (i, c) in completed_items.iter().enumerate() {
                completed_by_src.insert(c.source_rel.clone(), i);
            }
        }

        // Copy the item idempotently.
        let (dest_id, copied_sha) = if item.kind == "folder" {
            if !src_path.is_dir() {
                return Err(CopyStepError::SourceMissing(format!(
                    "source folder missing on disk: {} ({})",
                    item.rel,
                    src_path.display()
                )));
            }
            let folder_qid = if dst_path.is_dir() {
                // Crash-window idempotency: directory already created before journal updated.
                let _ = store.list();
                store
                    .ids_at(&item.dest_rel)
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            } else {
                let parent_rel = parent_rel_of(&item.dest_rel);
                let parent_qid = if parent_rel.is_empty() {
                    None
                } else {
                    dest_rel_to_id
                        .get(parent_rel)
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .or_else(|| store.ids_at(parent_rel).into_iter().next())
                };
                let folder_name = base_name_of(&item.dest_rel);
                if file_name_for(folder_name) == folder_name {
                    let qid = store
                        .create_folder(folder_name, parent_qid.as_deref())
                        .map_err(|e| SidecarError::from_store_error(e, "create_folder during duplicate"))?;
                    sync_parent_dir(&dst_path);
                    qid
                } else {
                    fs::create_dir_all(&dst_path).map_err(|e| {
                        SidecarError::from_io(e, &format!("create_dir_all {}", dst_path.display()))
                    })?;
                    sync_parent_dir(&dst_path);
                    let _ = store.list();
                    store
                        .ids_at(&item.dest_rel)
                        .into_iter()
                        .next()
                        .unwrap_or_default()
                }
            };
            (folder_qid, None)
        } else {
            if !src_path.is_file() {
                return Err(CopyStepError::SourceMissing(format!(
                    "source file missing on disk: {} ({})",
                    item.rel,
                    src_path.display()
                )));
            }
            let mut bytes = fs::read(&src_path)
                .map_err(|e| SidecarError::from_io(e, &format!("read {}", src_path.display())))?;

            // Single DocxXML duplicate updates `<title>` to match the new copy name while preserving all bytes.
            if single_item && item.kind == "doc" {
                if let Some(new_title) = journal.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(text) = std::str::from_utf8(&bytes) {
                        if let Ok(updated) = format::replace_docxml_title_text(text, new_title) {
                            bytes = updated.into_bytes();
                        }
                    }
                }
            }

            let target_sha = sha256_hex(&bytes);
            let already_intact = dst_path.is_file()
                && fs::read(&dst_path)
                    .map(|b| sha256_hex(&b) == target_sha)
                    .unwrap_or(false);
            if !already_intact {
                write_bytes_atomic(&dst_path, &bytes).map_err(|e| {
                    SidecarError::from_io(e, &format!("write copy {}", dst_path.display()))
                })?;
            }
            let verified_sha = crate::verify_disk_readback(
                "duplicate",
                &journal.op_id,
                &item.dest_rel,
                &dst_path,
                &target_sha,
            )?;

            let file_qid = if matches!(item.kind.as_str(), "md" | "doc" | "board") {
                let _ = store.list();
                store
                    .ids_at(&item.dest_rel)
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            } else {
                String::new()
            };
            (file_qid, Some(verified_sha))
        };

        if !dest_id.is_empty() {
            dest_rel_to_id.insert(item.dest_rel.clone(), dest_id.clone());
        }

        if item.dest_rel == planned_root_rel {
            let root_id = custom_root_ext_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| (!dest_id.is_empty()).then(|| dest_id.clone()));
            if let Some(rid) = root_id {
                journal.duplicate.result_root_id = Some(rid);
            }
            if !dest_id.is_empty() {
                journal.quiet_id = Some(dest_id.clone());
            }
            journal.actual_path = Some(dst_path.to_string_lossy().into_owned());
        }

        let completed_entry = DuplicateCompletedItem {
            source_rel: item.rel.clone(),
            source_id: item.id.clone(),
            dest_rel: item.dest_rel.clone(),
            dest_id,
            kind: item.kind.clone(),
            sha256: copied_sha,
            completed_at: now_iso8601_utc(),
        };
        let new_idx = completed_items.len();
        completed_by_src.insert(item.rel.clone(), new_idx);
        completed_items.push(completed_entry);

        journal.duplicate.completed_items = Some(completed_items.clone());
        journal.updated_at = now_iso8601_utc();
        save_journal_atomic(lib_path, journal)
            .map_err(|e| SidecarError::io(format!("persist duplicate progress journal: {e}")))?;
    }

    Ok(())
}

/// After all items are copied, sync `store.list()`, backfill any empty `dest_id`/`result_root_id`,
/// and run idempotent internal link rewriting on copied docs.
fn relink_and_mark_rewritten(
    store: &mut Store,
    lib_path: &Path,
    journal: &mut OpJournal,
    dest_root_path: &Path,
) -> Result<(Vec<String>, String), SidecarError> {
    let _ = store.list();

    let source_items = journal
        .duplicate
        .source_items
        .clone()
        .unwrap_or_default();
    let planned_root_rel = journal
        .planned_rel
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rel_of(lib_path, dest_root_path));

    // Backfill any `dest_id` that was empty before children caused directory indexing.
    if let Some(ref mut completed) = journal.duplicate.completed_items {
        for c in completed.iter_mut() {
            if c.dest_id.is_empty() && c.kind != "file" {
                if let Some(qid) = store.ids_at(&c.dest_rel).into_iter().next() {
                    c.dest_id = qid;
                }
            }
            if c.dest_rel == planned_root_rel {
                if journal
                    .duplicate
                    .result_root_id
                    .as_deref()
                    .unwrap_or("")
                    .is_empty()
                    && !c.dest_id.is_empty()
                {
                    journal.duplicate.result_root_id = Some(c.dest_id.clone());
                }
                if journal.quiet_id.as_deref().unwrap_or("").is_empty() && !c.dest_id.is_empty() {
                    journal.quiet_id = Some(c.dest_id.clone());
                }
            }
        }
    }
    if journal
        .duplicate
        .result_root_id
        .as_deref()
        .unwrap_or("")
        .is_empty()
    {
        if let Some(qid) = store.ids_at(&planned_root_rel).into_iter().next() {
            journal.duplicate.result_root_id = Some(qid.clone());
            journal.quiet_id = Some(qid);
        }
    }

    let mut copied_files = Vec::new();
    let mut copied_dirs = Vec::new();
    for item in &source_items {
        if item.kind == "folder" {
            copied_dirs.push((item.rel.clone(), item.dest_rel.clone()));
        } else {
            copied_files.push((item.rel.clone(), item.dest_rel.clone()));
        }
    }
    copied_files.sort();
    copied_dirs.sort();

    let rewritten_docs = store
        .rewrite_links_for_copies(&copied_files, &copied_dirs)
        .map_err(|e| SidecarError::from_store_error(e, "rewrite_links_for_copies"))?;

    // Refresh copied sha256 for any rewritten doc in `completed_items`.
    if !rewritten_docs.is_empty() {
        let rewritten_set: HashSet<&str> = rewritten_docs.iter().map(String::as_str).collect();
        if let Some(ref mut completed) = journal.duplicate.completed_items {
            for c in completed.iter_mut() {
                if rewritten_set.contains(c.dest_rel.as_str()) {
                    let p = lib_path.join(&c.dest_rel);
                    if let Ok(bytes) = fs::read(&p) {
                        c.sha256 = Some(sha256_hex(&bytes));
                    }
                }
            }
        }
    }

    let final_sha = if journal.kind == "folder" || dest_root_path.is_dir() {
        String::new()
    } else {
        sha256_hex(&fs::read(dest_root_path).map_err(|e| {
            SidecarError::from_io(e, &format!("read back {}", dest_root_path.display()))
        })?)
    };

    journal.state = JournalState::LinksRewritten;
    journal.actual_path = Some(dest_root_path.to_string_lossy().into_owned());
    journal.payload_sha256 = final_sha.clone();
    journal.rewritten_docs = Some(rewritten_docs.clone());
    journal.updated_at = now_iso8601_utc();
    save_journal_atomic(lib_path, journal)
        .map_err(|e| SidecarError::io(format!("write links_rewritten journal: {e}")))?;

    Ok((rewritten_docs, final_sha))
}

/// Remove a partial duplicate destination safely (used only when roll-forward is impossible because
/// a remaining source item vanished during crash).
fn rollback_partial_duplicate(
    store: &mut Store,
    lib_path: &Path,
    journal: &OpJournal,
    dest_root_path: &Path,
    source_path: Option<&Path>,
) -> Result<(), SidecarError> {
    // Safety invariant: never delete library root or the source itself.
    let canon_lib = fs::canonicalize(lib_path).unwrap_or_else(|_| lib_path.to_path_buf());
    if dest_root_path == lib_path || dest_root_path == canon_lib {
        return Err(SidecarError::invalid(
            "refusing rollback targeting library root",
        ));
    }
    if let Some(src) = source_path {
        if src == dest_root_path {
            return Err(SidecarError::invalid(
                "refusing rollback targeting source path",
            ));
        }
    }
    if !dest_root_path.starts_with(lib_path) && !dest_root_path.starts_with(&canon_lib) {
        return Err(SidecarError::invalid_path(format!(
            "refusing rollback outside library: {}",
            dest_root_path.display()
        )));
    }

    if dest_root_path.is_dir() {
        fs::remove_dir_all(dest_root_path).map_err(|e| {
            SidecarError::from_io(e, &format!("remove partial dir {}", dest_root_path.display()))
        })?;
        sync_parent_dir(dest_root_path);
    } else if dest_root_path.symlink_metadata().is_ok() {
        remove_file_durable(dest_root_path).map_err(|e| {
            SidecarError::from_io(e, &format!("remove partial file {}", dest_root_path.display()))
        })?;
    }

    let _ = store.list();

    // Clean any partial id-map entry pointing to `result_root_id` or `dest_root_rel`.
    let dest_rel = journal
        .planned_rel
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rel_of(lib_path, dest_root_path));
    if let Ok(mut map) = load_id_map(lib_path) {
        let before = map.docs.len();
        let root_id = journal.duplicate.result_root_id.as_deref();
        map.docs.retain(|k, v| {
            if root_id == Some(k.as_str()) {
                return false;
            }
            if !dest_rel.is_empty()
                && (v.rel == dest_rel || v.rel.starts_with(&format!("{dest_rel}/")))
            {
                return false;
            }
            true
        });
        if map.docs.len() != before {
            map.version = 1;
            let _ = save_id_map_atomic(lib_path, &map);
        }
    }

    let jpath = journal_path(lib_path, &journal.op_id);
    remove_file_durable(&jpath)
        .map_err(|e| SidecarError::io(format!("remove rolled-back journal: {e}")))?;
    Ok(())
}

pub(crate) fn handle_duplicate(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_str = req.library.trim();
    let id = req.id.trim();
    if lib_str.is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    if id.is_empty() {
        return Err(SidecarError::invalid("`id` must not be empty"));
    }
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    if is_sqlite_name(id)
        || req.title.as_deref().is_some_and(is_sqlite_name)
        || req.parent.as_deref().is_some_and(is_sqlite_name)
    {
        return Err(SidecarError::unsupported_table_op(format!(
            "refusing to duplicate SQLite table or companion file {id:?}"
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

    if let Some(replayed) = check_active_or_replay_duplicate(&lib_path, &op_id, id)? {
        return Ok(replayed);
    }

    let custom_dest_id = req
        .dest_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    let (dest_root_path, dest_title, kind_str, final_sha, rewritten_docs, mut journal) = store
        .batch(
            |store| -> Result<(PathBuf, String, String, String, Vec<String>, OpJournal), SidecarError> {
                // Sync externally created folders/files before resolving.
                let _ = store.list();

                let Some(entry) = tree::resolve_entry(store, &lib_path, id)? else {
                    return Err(SidecarError::not_found(format!(
                        "entry {id:?} not found in {}",
                        lib_path.display()
                    )));
                };

                // Resolve destination parent folder: omitted => beside source; "" / "/" => library root.
                let (dest_parent_rel, dest_parent_qid) = match req.parent.as_deref() {
                    None => (
                        parent_rel_of(&entry.rel).to_string(),
                        store.parent_of(&entry.quiet_id).map(str::to_string),
                    ),
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() || trimmed == "/" {
                            (String::new(), None)
                        } else {
                            let parent_entry = tree::resolve_folder(store, &lib_path, trimmed)?
                                .ok_or_else(|| {
                                    SidecarError::not_found(format!(
                                        "target parent folder {trimmed:?} not found"
                                    ))
                                })?;
                            if entry.is_folder
                                && (parent_entry.rel == entry.rel
                                    || parent_entry.rel.starts_with(&format!("{}/", entry.rel)))
                            {
                                return Err(SidecarError::invalid(
                                    "cannot duplicate a folder into itself or a descendant folder",
                                ));
                            }
                            (parent_entry.rel, Some(parent_entry.quiet_id))
                        }
                    }
                };

                // Compute destination root name & path.
                let (raw_title, dest_root_rel) = if entry.is_folder {
                    let t = req
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{} copy", base_name_of(&entry.rel)));
                    let base = file_name_for(&t);
                    let rel = join_rel(&dest_parent_rel, &base);
                    (t, rel)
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
                    let src_stem = entry
                        .path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_else(|| base_name_of(&entry.rel));
                    let t = req
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{src_stem} copy"));
                    let base = file_name_for(&t);
                    let rel = join_rel(&dest_parent_rel, &format!("{base}.{ext}"));
                    (t, rel)
                };
                let dest_root_path = lib_path.join(&dest_root_rel);

                // 1. Table protection FIRST (zero disk writes, zero journal).
                guard_duplicate_table_op(store, &lib_path, &entry, &raw_title, &dest_root_rel)?;

                // 2. Destination conflict check (zero disk writes, zero journal).
                if dest_root_rel == entry.rel || dest_root_path.symlink_metadata().is_ok() {
                    return Err(SidecarError::conflict_exists(format!(
                        "duplicate target already exists: {dest_root_rel} ({})",
                        dest_root_path.display()
                    )));
                }
                if let Some(ref ext_id) = custom_dest_id {
                    if let Some(existing) = tree::resolve_entry(store, &lib_path, ext_id)? {
                        return Err(SidecarError::conflict_exists(format!(
                            "dest_id {ext_id:?} already exists at {}",
                            existing.path.display()
                        )));
                    }
                }

                // 3. Collect full source subtree manifest (also checks nested conflicts & .sqlite).
                let source_items =
                    collect_duplicate_plan(store, &lib_path, &entry, &dest_root_rel)?;
                let kind_str = kind_str_for(store, &entry);

                // 4. Write-Ahead Journal: `preparing` BEFORE touching any files.
                let now = now_iso8601_utc();
                let mut journal = OpJournal {
                    op_id: op_id.clone(),
                    doc_id: id.to_string(),
                    kind: kind_str.clone(),
                    expected_sha256: None,
                    payload_sha256: String::new(),
                    planned_path: dest_root_path.to_string_lossy().into_owned(),
                    state: JournalState::Preparing,
                    started_at: now.clone(),
                    updated_at: now,
                    op: Some("duplicate".to_string()),
                    title: Some(raw_title.clone()),
                    body: None,
                    raw_body_sha256: None,
                    source_path: Some(entry.path.to_string_lossy().into_owned()),
                    source_rel: Some(entry.rel.clone()),
                    planned_rel: Some(dest_root_rel.clone()),
                    target_parent: dest_parent_qid,
                    actual_path: None,
                    quiet_id: None,
                    file_moves: None,
                    dir_moves: None,
                    rewritten_docs: None,
                    asset: Default::default(),
                    duplicate: DuplicateJournalFields {
                        result_root_id: custom_dest_id.clone(),
                        source_items: Some(source_items),
                        completed_items: Some(Vec::new()),
                    },
                };
                save_journal_atomic(&lib_path, &journal)
                    .map_err(|e| SidecarError::io(format!("write preparing journal: {e}")))?;

                // 5. Phase 1: Item-by-item copy with per-item journal persistence.
                if let Err(err) =
                    execute_copy_items(store, &lib_path, &mut journal, custom_dest_id.as_deref())
                {
                    let sidecar_err = match err {
                        CopyStepError::SourceMissing(msg) => SidecarError::not_found(msg),
                        CopyStepError::Sidecar(se) => se,
                    };
                    // Avoid leaving half-finished state if copy fails mid-flight synchronously.
                    let _ = rollback_partial_duplicate(
                        store,
                        &lib_path,
                        &journal,
                        &dest_root_path,
                        Some(&entry.path),
                    );
                    return Err(sidecar_err);
                }

                // 6. Phase 2: Rewrite internal links inside copied docs -> `links_rewritten`.
                let (rewritten_docs, final_sha) =
                    relink_and_mark_rewritten(store, &lib_path, &mut journal, &dest_root_path)?;

                // Register custom external root ID if caller supplied one.
                if let Some(ref ext_id) = custom_dest_id {
                    if let Some(ref qid) = journal.quiet_id {
                        let mut map = load_id_map(&lib_path)?;
                        map.version = 1;
                        map.docs.insert(
                            ext_id.clone(),
                            IdEntry {
                                quiet_id: qid.clone(),
                                rel: dest_root_rel.clone(),
                            },
                        );
                        save_id_map_atomic(&lib_path, &map)?;
                    }
                }

                Ok((
                    dest_root_path,
                    raw_title,
                    kind_str,
                    final_sha,
                    rewritten_docs,
                    journal,
                ))
            },
        )
        .map_err(|e| SidecarError::from_store_error(e, "duplicate batch").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    // 7. Phase 3: Record receipt, mark `committed`, durably delete journal.
    finalize_duplicate_committed(&mut store, &lib_path, &mut journal, &dest_root_path, &final_sha)
        .map_err(|e| e.with_op_id(&op_id))?;

    let dup_fields = duplicate_result_fields(&journal);
    let root_id = dup_fields
        .result_root_id
        .clone()
        .unwrap_or_else(|| id.to_string());

    let dest_rel = rel_of(&lib_path, &dest_root_path);
    Ok(OkResponse {
        ok: true,
        id: root_id,
        path: dest_root_path.to_string_lossy().into_owned(),
        rel: (!dest_rel.is_empty()).then_some(dest_rel),
        sha256: final_sha,
        op_id: Some(op_id),
        replayed: None,
        recovered: None,
        title: Some(dest_title),
        kind: Some(kind_str),
        body: None,
        rewritten_docs: Some(rewritten_docs),
        trashed: None,
        asset: Default::default(),
        duplicate: dup_fields,
        import: Default::default(),
    })
}

fn dup_conflict_item(
    op_id: String,
    doc_id: String,
    initial_state: JournalState,
    path: Option<String>,
    sha256: Option<String>,
    duplicate: DuplicateResultFields,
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
        duplicate,
        code: Some(code),
        message: Some(message),
    }
}

/// Recover an interrupted `duplicate` operation using **Roll-Forward (补齐)** as primary strategy,
/// with **Clean Rollback** fallback if a remaining source item disappeared during the crash so a
/// half-finished copy can NEVER remain on disk.
pub(crate) fn recover_duplicate_op(
    store: &mut Store,
    lib_path: &Path,
    mut journal: OpJournal,
) -> RecoveryItem {
    let initial_state = journal.state;
    let op_id = journal.op_id.clone();
    let source_id = journal.doc_id.clone();
    let dest_root_path = journal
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
            let dup_fields = duplicate_result_fields(&journal);
            let res = store
                .batch(|_| -> Result<(), SidecarError> {
                    let receipts = load_receipts(lib_path)
                        .map_err(|e| SidecarError::io(format!("load receipts: {e}")))?;
                    if !receipts.ops.contains_key(&op_id) {
                        let receipt = OpReceipt {
                            op_id: op_id.clone(),
                            doc_id: source_id.clone(),
                            kind: journal.kind.clone(),
                            expected_sha256: journal.expected_sha256.clone(),
                            payload_sha256: final_sha.clone(),
                            raw_body_sha256: journal.raw_body_sha256.clone(),
                            op: journal.op.clone(),
                            rewritten_docs: journal.rewritten_docs.clone(),
                            trashed: None,
                            asset: Default::default(),
                            duplicate: dup_fields.clone(),
                            path: dest_root_path.to_string_lossy().into_owned(),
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
                .map_err(|e| SidecarError::from_store_error(e, "cleanup committed duplicate"));

            match res {
                Ok(Ok(())) => RecoveryItem {
                    op_id,
                    doc_id: dup_fields
                        .result_root_id
                        .clone()
                        .unwrap_or(source_id),
                    initial_state: Some(initial_state),
                    action: "cleaned_committed",
                    path: Some(dest_root_path.to_string_lossy().into_owned()),
                    sha256: Some(final_sha),
                    rewritten_docs: journal.rewritten_docs,
                    asset: Default::default(),
                    duplicate: dup_fields,
                    code: None,
                    message: None,
                },
                Ok(Err(e)) | Err(e) => dup_conflict_item(
                    op_id,
                    source_id,
                    initial_state,
                    Some(dest_root_path.to_string_lossy().into_owned()),
                    None,
                    dup_fields,
                    e.code,
                    e.message,
                ),
            }
        }

        JournalState::LinksRewritten => {
            if !dest_root_path.exists() {
                return dup_conflict_item(
                    op_id,
                    source_id,
                    initial_state,
                    Some(dest_root_path.to_string_lossy().into_owned()),
                    None,
                    duplicate_result_fields(&journal),
                    "CONFLICT_MODIFIED",
                    format!(
                        "duplicate links_rewritten target missing on disk ({}); journal preserved",
                        dest_root_path.display()
                    ),
                );
            }
            let _ = store.list();
            let final_sha = if journal.kind == "folder" || dest_root_path.is_dir() {
                String::new()
            } else {
                match fs::read(&dest_root_path) {
                    Ok(b) => sha256_hex(&b),
                    Err(e) => {
                        let se = SidecarError::from_io(
                            e,
                            &format!("read {}", dest_root_path.display()),
                        );
                        return dup_conflict_item(
                            op_id,
                            source_id,
                            initial_state,
                            Some(dest_root_path.to_string_lossy().into_owned()),
                            None,
                            duplicate_result_fields(&journal),
                            se.code,
                            se.message,
                        );
                    }
                }
            };
            let dest_rel = rel_of(lib_path, &dest_root_path);
            if journal
                .duplicate
                .result_root_id
                .as_deref()
                .unwrap_or("")
                .is_empty()
            {
                if let Some(qid) = store.ids_at(&dest_rel).into_iter().next() {
                    journal.duplicate.result_root_id = Some(qid.clone());
                    journal.quiet_id = Some(qid);
                }
            }
            match finalize_duplicate_committed(
                store,
                lib_path,
                &mut journal,
                &dest_root_path,
                &final_sha,
            ) {
                Ok(()) => {
                    let dup_fields = duplicate_result_fields(&journal);
                    RecoveryItem {
                        op_id,
                        doc_id: dup_fields
                            .result_root_id
                            .clone()
                            .unwrap_or(source_id),
                        initial_state: Some(initial_state),
                        action: "finalized_links_rewritten",
                        path: Some(dest_root_path.to_string_lossy().into_owned()),
                        sha256: Some(final_sha),
                        rewritten_docs: journal.rewritten_docs,
                        asset: Default::default(),
                        duplicate: dup_fields,
                        code: None,
                        message: Some(
                            "duplicate links already rewritten; marked committed and cleaned journal"
                                .to_string(),
                        ),
                    }
                }
                Err(e) => dup_conflict_item(
                    op_id,
                    source_id,
                    initial_state,
                    Some(dest_root_path.to_string_lossy().into_owned()),
                    Some(final_sha),
                    duplicate_result_fields(&journal),
                    e.code,
                    e.message,
                ),
            }
        }

        JournalState::Preparing | JournalState::Copying => {
            let source_items = journal
                .duplicate
                .source_items
                .clone()
                .unwrap_or_default();
            if source_items.is_empty() {
                if !dest_root_path.exists() {
                    let _ = remove_file_durable(&journal_path(lib_path, &op_id));
                    return RecoveryItem {
                        op_id,
                        doc_id: source_id,
                        initial_state: Some(initial_state),
                        action: "aborted_preparing_no_payload",
                        path: Some(dest_root_path.to_string_lossy().into_owned()),
                        sha256: None,
                        rewritten_docs: None,
                        asset: Default::default(),
                        duplicate: Default::default(),
                        code: None,
                        message: Some(
                            "duplicate journal missing source_items and nothing on disk; cleaned"
                                .to_string(),
                        ),
                    };
                }
                return dup_conflict_item(
                    op_id,
                    source_id,
                    initial_state,
                    Some(dest_root_path.to_string_lossy().into_owned()),
                    None,
                    Default::default(),
                    "INVALID_REQUEST",
                    "duplicate journal missing source_items while destination exists; journal preserved"
                        .to_string(),
                );
            }

            // Table protection check across the entire manifest before doing anything.
            if source_items
                .iter()
                .any(|it| is_sqlite_name(&it.rel) || is_sqlite_name(&it.dest_rel))
            {
                let _ = rollback_partial_duplicate(
                    store,
                    lib_path,
                    &journal,
                    &dest_root_path,
                    source_path.as_deref(),
                );
                return dup_conflict_item(
                    op_id,
                    source_id,
                    initial_state,
                    Some(dest_root_path.to_string_lossy().into_owned()),
                    None,
                    duplicate_result_fields(&journal),
                    "UNSUPPORTED_TABLE_OP",
                    "refusing duplicate recovery involving SQLite table; rolled back partial output"
                        .to_string(),
                );
            }

            // Pre-flight check: can we roll forward all remaining items?
            let completed_rels: HashSet<String> = journal
                .duplicate
                .completed_items
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|c| {
                    let p = lib_path.join(&c.dest_rel);
                    if c.kind == "folder" {
                        p.is_dir()
                    } else {
                        p.is_file()
                    }
                })
                .map(|c| c.source_rel.clone())
                .collect();

            let mut missing_sources = Vec::new();
            let mut remaining_count = 0usize;
            for item in &source_items {
                if completed_rels.contains(&item.rel) {
                    continue;
                }
                remaining_count += 1;
                let src_abs = lib_path.join(&item.rel);
                let ok = if item.kind == "folder" {
                    src_abs.is_dir()
                } else {
                    src_abs.is_file()
                };
                if !ok {
                    missing_sources.push(item.rel.clone());
                }
            }

            // Fallback: if any remaining source item disappeared during crash, roll-forward cannot
            // produce a complete copy -> cleanly roll back so NO half-copy remains on disk!
            if !missing_sources.is_empty() {
                return match rollback_partial_duplicate(
                    store,
                    lib_path,
                    &journal,
                    &dest_root_path,
                    source_path.as_deref(),
                ) {
                    Ok(()) => RecoveryItem {
                        op_id,
                        doc_id: source_id,
                        initial_state: Some(initial_state),
                        action: "rolled_back_duplicate",
                        path: Some(dest_root_path.to_string_lossy().into_owned()),
                        sha256: None,
                        rewritten_docs: None,
                        asset: Default::default(),
                        duplicate: DuplicateResultFields {
                            result_root_id: None,
                            source_id: Some(journal.doc_id.clone()),
                            copied_count: Some(0),
                            copied_items: Some(Vec::new()),
                        },
                        code: None,
                        message: Some(format!(
                            "rolled back partial duplicate because remaining source item(s) vanished: {}",
                            missing_sources.join(", ")
                        )),
                    },
                    Err(e) => dup_conflict_item(
                        op_id,
                        source_id,
                        initial_state,
                        Some(dest_root_path.to_string_lossy().into_owned()),
                        None,
                        duplicate_result_fields(&journal),
                        e.code,
                        format!("failed to roll back partial duplicate: {}", e.message),
                    ),
                };
            }

            // Primary strategy: Roll-Forward (补齐) remaining items, then rewrite internal links, then commit.
            let already_completed = completed_rels.len();
            let batch_res = store
                .batch(|store| -> Result<(Vec<String>, String), CopyStepError> {
                    let _ = store.list();
                    execute_copy_items(store, lib_path, &mut journal, None)?;
                    let (rewritten, final_sha) =
                        relink_and_mark_rewritten(store, lib_path, &mut journal, &dest_root_path)?;
                    Ok((rewritten, final_sha))
                })
                .map_err(|e| {
                    CopyStepError::Sidecar(SidecarError::from_store_error(
                        e,
                        "recover duplicate batch",
                    ))
                });

            let (rewritten_docs, final_sha) = match batch_res {
                Ok(Ok(v)) => v,
                Ok(Err(CopyStepError::SourceMissing(msg))) => {
                    // Race: source vanished mid-recovery -> roll back cleanly!
                    return match rollback_partial_duplicate(
                        store,
                        lib_path,
                        &journal,
                        &dest_root_path,
                        source_path.as_deref(),
                    ) {
                        Ok(()) => RecoveryItem {
                            op_id,
                            doc_id: source_id,
                            initial_state: Some(initial_state),
                            action: "rolled_back_duplicate",
                            path: Some(dest_root_path.to_string_lossy().into_owned()),
                            sha256: None,
                            rewritten_docs: None,
                            asset: Default::default(),
                            duplicate: Default::default(),
                            code: None,
                            message: Some(format!(
                                "rolled back partial duplicate during recovery: {msg}"
                            )),
                        },
                        Err(e) => dup_conflict_item(
                            op_id,
                            source_id,
                            initial_state,
                            Some(dest_root_path.to_string_lossy().into_owned()),
                            None,
                            duplicate_result_fields(&journal),
                            e.code,
                            e.message,
                        ),
                    };
                }
                Ok(Err(CopyStepError::Sidecar(e))) | Err(CopyStepError::Sidecar(e)) => {
                    return dup_conflict_item(
                        op_id,
                        source_id,
                        initial_state,
                        Some(dest_root_path.to_string_lossy().into_owned()),
                        None,
                        duplicate_result_fields(&journal),
                        e.code,
                        e.message,
                    );
                }
                Err(CopyStepError::SourceMissing(msg)) => {
                    return dup_conflict_item(
                        op_id,
                        source_id,
                        initial_state,
                        Some(dest_root_path.to_string_lossy().into_owned()),
                        None,
                        duplicate_result_fields(&journal),
                        "NOT_FOUND",
                        msg,
                    );
                }
            };

            // Verify completeness invariant before committing: every planned item must exist on disk.
            for item in &source_items {
                let dst = lib_path.join(&item.dest_rel);
                let ok = if item.kind == "folder" {
                    dst.is_dir()
                } else {
                    dst.is_file()
                };
                if !ok {
                    return dup_conflict_item(
                        op_id,
                        source_id,
                        initial_state,
                        Some(dest_root_path.to_string_lossy().into_owned()),
                        None,
                        duplicate_result_fields(&journal),
                        "IO_ERROR",
                        format!(
                            "post-recovery completeness check failed: missing {}",
                            item.dest_rel
                        ),
                    );
                }
            }

            match finalize_duplicate_committed(
                store,
                lib_path,
                &mut journal,
                &dest_root_path,
                &final_sha,
            ) {
                Ok(()) => {
                    let dup_fields = duplicate_result_fields(&journal);
                    RecoveryItem {
                        op_id,
                        doc_id: dup_fields
                            .result_root_id
                            .clone()
                            .unwrap_or(source_id),
                        initial_state: Some(initial_state),
                        action: "completed_duplicate",
                        path: Some(dest_root_path.to_string_lossy().into_owned()),
                        sha256: Some(final_sha),
                        rewritten_docs: Some(rewritten_docs),
                        asset: Default::default(),
                        duplicate: dup_fields,
                        code: None,
                        message: Some(format!(
                            "rolled forward partial duplicate: {already_completed} already done, {remaining_count} remaining item(s) completed, internal links rewritten and committed"
                        )),
                    }
                }
                Err(e) => dup_conflict_item(
                    op_id,
                    source_id,
                    initial_state,
                    Some(dest_root_path.to_string_lossy().into_owned()),
                    Some(final_sha),
                    duplicate_result_fields(&journal),
                    e.code,
                    e.message,
                ),
            }
        }

        _ => dup_conflict_item(
            op_id,
            source_id,
            initial_state,
            Some(dest_root_path.to_string_lossy().into_owned()),
            None,
            duplicate_result_fields(&journal),
            "INVALID_REQUEST",
            format!("unexpected journal state {initial_state:?} for duplicate op"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{host_ops_dir, list_journal_files};
    use crate::{dispatch, recover_library};
    use fdl_core::table::Base;
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use uuid::Uuid;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run_req(req: Value) -> Value {
        let mut recovered = HashSet::new();
        let line = serde_json::to_string(&req).unwrap();
        let resp = dispatch(&line, &mut recovered);
        serde_json::from_str(&resp).unwrap()
    }

    /// Build a 2-level folder `A/` with 3 docs (`doc1.md`, `doc2.md`, `sub/doc3.md`) and 1 attachment (`sub/attach.png`),
    /// plus an external doc `Outside.md`.
    fn setup_fixture_library() -> (TestDir, PathBuf) {
        let tmp = TestDir::new("quiet-sidecar-dup");
        let lib = tmp.path().join("lib");
        let lib_s = lib.to_string_lossy().into_owned();

        let f_a = run_req(json!({
            "op": "create_folder",
            "library": &lib_s,
            "id": "folder-a",
            "title": "A",
            "op_id": "op-mk-a"
        }));
        assert_eq!(f_a["ok"], true, "{f_a}");

        let f_sub = run_req(json!({
            "op": "create_folder",
            "library": &lib_s,
            "id": "folder-sub",
            "title": "sub",
            "parent": "folder-a",
            "op_id": "op-mk-sub"
        }));
        assert_eq!(f_sub["ok"], true, "{f_sub}");

        let ext = run_req(json!({
            "op": "create",
            "library": &lib_s,
            "id": "doc-outside",
            "title": "Outside",
            "body": "# Outside\n\nExternal note.\n",
            "op_id": "op-mk-out"
        }));
        assert_eq!(ext["ok"], true, "{ext}");

        let d2 = run_req(json!({
            "op": "create",
            "library": &lib_s,
            "id": "doc-2",
            "title": "doc2",
            "parent": "folder-a",
            "body": "# Doc 2\n\nSecond document in A, links to [[A/sub/doc3]].\n",
            "op_id": "op-mk-d2"
        }));
        assert_eq!(d2["ok"], true, "{d2}");

        let d3 = run_req(json!({
            "op": "create",
            "library": &lib_s,
            "id": "doc-3",
            "title": "doc3",
            "parent": "folder-sub",
            "body": "# Doc 3\n\nNested document linking back to [[A/doc1]] and ![att](attach.png).\n",
            "op_id": "op-mk-d3"
        }));
        assert_eq!(d3["ok"], true, "{d3}");

        let d1 = run_req(json!({
            "op": "create",
            "library": &lib_s,
            "id": "doc-1",
            "title": "doc1",
            "parent": "folder-a",
            "body": "# Doc 1\n\nWiki link: [[A/doc2]]\nRelative link: [Doc 2](../A/doc2.md)\nExternal link: [[Outside]]\n",
            "op_id": "op-mk-d1"
        }));
        assert_eq!(d1["ok"], true, "{d1}");

        // Place a real PNG attachment inside `A/sub/attach.png`.
        let png_bytes: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-png-attachment-bytes";
        fs::write(lib.join("A/sub/attach.png"), png_bytes).unwrap();

        (tmp, lib)
    }

    #[test]
    fn duplicate_recursive_folder_and_rewrites_internal_links() {
        let (_tmp, lib) = setup_fixture_library();
        let lib_s = lib.to_string_lossy().into_owned();

        let resp = run_req(json!({
            "op": "duplicate",
            "library": &lib_s,
            "id": "folder-a",
            "title": "A copy",
            "op_id": "op-dup-1"
        }));
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["kind"], "folder");
        assert_eq!(resp["copied_count"], 6);
        assert!(resp["result_root_id"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(resp["id"], resp["result_root_id"]);

        // All copied files exist with intact content.
        assert!(lib.join("A copy").is_dir());
        assert!(lib.join("A copy/doc1.md").is_file());
        assert!(lib.join("A copy/doc2.md").is_file());
        assert!(lib.join("A copy/sub").is_dir());
        assert!(lib.join("A copy/sub/doc3.md").is_file());
        assert_eq!(
            fs::read(lib.join("A copy/sub/attach.png")).unwrap(),
            fs::read(lib.join("A/sub/attach.png")).unwrap()
        );

        // Internal links inside copies point to the copy, NOT the original!
        let copy_d1 = fs::read_to_string(lib.join("A copy/doc1.md")).unwrap();
        assert!(copy_d1.contains("[[A copy/doc2]]"), "expected rewritten wiki link in: {copy_d1}");
        assert!(!copy_d1.contains("[[A/doc2]]"), "must not still point to original: {copy_d1}");
        assert!(copy_d1.contains("(doc2.md)"), "expected rewritten relative link in: {copy_d1}");
        assert!(!copy_d1.contains("../A/doc2.md"), "must not still point to ../A/doc2.md: {copy_d1}");
        assert!(copy_d1.contains("[[Outside]]"), "external link must stay intact: {copy_d1}");

        let copy_d2 = fs::read_to_string(lib.join("A copy/doc2.md")).unwrap();
        assert!(copy_d2.contains("[[A copy/sub/doc3]]"), "expected rewritten nested wiki link: {copy_d2}");

        let copy_d3 = fs::read_to_string(lib.join("A copy/sub/doc3.md")).unwrap();
        assert!(copy_d3.contains("[[A copy/doc1]]"), "expected rewritten parent wiki link: {copy_d3}");

        // Originals remain untouched!
        let orig_d1 = fs::read_to_string(lib.join("A/doc1.md")).unwrap();
        assert!(orig_d1.contains("[[A/doc2]]"), "original doc1 must stay untouched: {orig_d1}");

        // Journal cleaned and receipt recorded; replay is idempotent.
        assert!(list_journal_files(&lib).unwrap().is_empty());
        let replay = run_req(json!({
            "op": "duplicate",
            "library": &lib_s,
            "id": "folder-a",
            "title": "A copy",
            "op_id": "op-dup-1"
        }));
        assert_eq!(replay["ok"], true, "{replay}");
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["id"], resp["id"]);
    }

    #[test]
    fn duplicate_conflict_exists_leaves_disk_and_journal_untouched() {
        let (_tmp, lib) = setup_fixture_library();
        let lib_s = lib.to_string_lossy().into_owned();

        // Create existing target directory `A copy`.
        fs::create_dir_all(lib.join("A copy")).unwrap();
        fs::write(lib.join("A copy/sentinel.md"), "# Sentinel\n").unwrap();
        let before_sha = sha256_hex(&fs::read(lib.join("A copy/sentinel.md")).unwrap());

        let resp = run_req(json!({
            "op": "duplicate",
            "library": &lib_s,
            "id": "folder-a",
            "title": "A copy",
            "op_id": "op-dup-conflict"
        }));
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["code"], "CONFLICT_EXISTS");

        // Sentinel untouched, no extra files written, no journal created.
        assert_eq!(
            sha256_hex(&fs::read(lib.join("A copy/sentinel.md")).unwrap()),
            before_sha
        );
        assert!(!lib.join("A copy/doc1.md").exists());
        assert!(list_journal_files(&lib).unwrap().is_empty());
    }

    #[test]
    fn duplicate_rejects_folder_containing_sqlite_table_with_zero_writes() {
        let (_tmp, lib) = setup_fixture_library();
        let lib_s = lib.to_string_lossy().into_owned();

        // Create a real Quiet SQLite table inside `A/sub/`.
        let mut store = Store::open_for_tools(lib.clone()).unwrap();
        let _ = store.list();
        let sub_qid = store.ids_at("A/sub").into_iter().next().unwrap();
        let base = Base::blank(1_700_000_000_000);
        store.create_table_in("Tasks", &base, Some(&sub_qid)).unwrap();
        drop(store);

        let resp = run_req(json!({
            "op": "duplicate",
            "library": &lib_s,
            "id": "folder-a",
            "title": "A copy",
            "op_id": "op-dup-table"
        }));
        assert_eq!(resp["ok"], false, "{resp}");
        assert_eq!(resp["code"], "UNSUPPORTED_TABLE_OP");
        assert!(!lib.join("A copy").exists(), "disk must be untouched");
        assert!(list_journal_files(&lib).unwrap().is_empty());

        // Also reject targeting a `.sqlite` name directly.
        let resp2 = run_req(json!({
            "op": "duplicate",
            "library": &lib_s,
            "id": "doc-outside",
            "title": "evil.sqlite",
            "op_id": "op-dup-table-dest"
        }));
        assert_eq!(resp2["ok"], false, "{resp2}");
        assert_eq!(resp2["code"], "UNSUPPORTED_TABLE_OP");
        assert!(!lib.join("evil.sqlite").exists());
    }

    #[test]
    fn recover_partial_duplicate_rolls_forward_without_duplicates_and_rewrites_links() {
        let (_tmp, lib) = setup_fixture_library();

        // Build realistic half-finished state on disk:
        // `A copy/` and `A copy/doc1.md` exist (with UN-REWRITTEN links!),
        // plus crash-window file `A copy/doc2.md` written on disk BEFORE journal recorded it,
        // while `A copy/sub/`, `A copy/sub/doc3.md`, `A copy/sub/attach.png` are NOT yet copied!
        let mut store = Store::open_for_tools(lib.clone()).unwrap();
        let _ = store.list();
        let root_copy_qid = store.create_folder("A copy", None).unwrap();
        let d1_bytes = fs::read(lib.join("A/doc1.md")).unwrap();
        let d2_bytes = fs::read(lib.join("A/doc2.md")).unwrap();
        let d3_bytes = fs::read(lib.join("A/sub/doc3.md")).unwrap();
        let att_bytes = fs::read(lib.join("A/sub/attach.png")).unwrap();
        fs::write(lib.join("A copy/doc1.md"), &d1_bytes).unwrap();
        // Simulate crash-window: doc2.md was written to disk right before crash, NOT yet in completed_items!
        fs::write(lib.join("A copy/doc2.md"), &d2_bytes).unwrap();
        let _ = store.list();

        let qid_a = store.ids_at("A").into_iter().next().unwrap();
        let qid_d1 = store.ids_at("A/doc1.md").into_iter().next().unwrap();
        let qid_d2 = store.ids_at("A/doc2.md").into_iter().next().unwrap();
        let qid_sub = store.ids_at("A/sub").into_iter().next().unwrap();
        let qid_d3 = store.ids_at("A/sub/doc3.md").into_iter().next().unwrap();
        let copy_d1_qid = store.ids_at("A copy/doc1.md").into_iter().next().unwrap();
        drop(store);

        let now = now_iso8601_utc();
        let journal = OpJournal {
            op_id: "op-crash-dup-1".to_string(),
            doc_id: "folder-a".to_string(),
            kind: "folder".to_string(),
            expected_sha256: None,
            payload_sha256: String::new(),
            planned_path: lib.join("A copy").to_string_lossy().into_owned(),
            state: JournalState::Copying,
            started_at: now.clone(),
            updated_at: now.clone(),
            op: Some("duplicate".to_string()),
            title: Some("A copy".to_string()),
            body: None,
            raw_body_sha256: None,
            source_path: Some(lib.join("A").to_string_lossy().into_owned()),
            source_rel: Some("A".to_string()),
            planned_rel: Some("A copy".to_string()),
            target_parent: None,
            actual_path: Some(lib.join("A copy").to_string_lossy().into_owned()),
            quiet_id: Some(root_copy_qid.clone()),
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: DuplicateJournalFields {
                result_root_id: Some(root_copy_qid.clone()),
                source_items: Some(vec![
                    DuplicatePlanItem {
                        rel: "A".into(),
                        id: qid_a.clone(),
                        kind: "folder".into(),
                        dest_rel: "A copy".into(),
                        sha256: None,
                    },
                    DuplicatePlanItem {
                        rel: "A/doc1.md".into(),
                        id: qid_d1.clone(),
                        kind: "md".into(),
                        dest_rel: "A copy/doc1.md".into(),
                        sha256: Some(sha256_hex(&d1_bytes)),
                    },
                    DuplicatePlanItem {
                        rel: "A/doc2.md".into(),
                        id: qid_d2,
                        kind: "md".into(),
                        dest_rel: "A copy/doc2.md".into(),
                        sha256: Some(sha256_hex(&d2_bytes)),
                    },
                    DuplicatePlanItem {
                        rel: "A/sub".into(),
                        id: qid_sub,
                        kind: "folder".into(),
                        dest_rel: "A copy/sub".into(),
                        sha256: None,
                    },
                    DuplicatePlanItem {
                        rel: "A/sub/doc3.md".into(),
                        id: qid_d3,
                        kind: "md".into(),
                        dest_rel: "A copy/sub/doc3.md".into(),
                        sha256: Some(sha256_hex(&d3_bytes)),
                    },
                    DuplicatePlanItem {
                        rel: "A/sub/attach.png".into(),
                        id: String::new(),
                        kind: "file".into(),
                        dest_rel: "A copy/sub/attach.png".into(),
                        sha256: Some(sha256_hex(&att_bytes)),
                    },
                ]),
                completed_items: Some(vec![
                    DuplicateCompletedItem {
                        source_rel: "A".into(),
                        source_id: qid_a,
                        dest_rel: "A copy".into(),
                        dest_id: root_copy_qid.clone(),
                        kind: "folder".into(),
                        sha256: None,
                        completed_at: now.clone(),
                    },
                    DuplicateCompletedItem {
                        source_rel: "A/doc1.md".into(),
                        source_id: qid_d1,
                        dest_rel: "A copy/doc1.md".into(),
                        dest_id: copy_d1_qid,
                        kind: "md".into(),
                        sha256: Some(sha256_hex(&d1_bytes)),
                        completed_at: now,
                    },
                ]),
            },
        };
        save_journal_atomic(&lib, &journal).unwrap();
        assert_eq!(list_journal_files(&lib).unwrap().len(), 1);

        // Run recovery!
        let report = recover_library(&lib, Some("startup_recovery"));
        assert!(report.ok, "{report:?}");
        assert_eq!(report.scanned, 1);
        assert_eq!(report.recovered, 1);
        assert_eq!(report.conflicts, 0);
        assert_eq!(report.items[0].action, "completed_duplicate");
        assert_eq!(
            report.items[0].duplicate.result_root_id.as_deref(),
            Some(root_copy_qid.as_str())
        );
        assert_eq!(report.items[0].duplicate.copied_count, Some(6));

        // Verify ALL 6 items exist and NO `(2)` duplicate files were created!
        let top_entries: Vec<String> = fs::read_dir(lib.join("A copy"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(top_entries.len(), 3, "unexpected entries in A copy: {top_entries:?}");
        assert!(lib.join("A copy/sub/doc3.md").is_file());
        assert_eq!(fs::read(lib.join("A copy/sub/attach.png")).unwrap(), att_bytes);

        // Links were rewritten after roll-forward!
        let copy_d1 = fs::read_to_string(lib.join("A copy/doc1.md")).unwrap();
        assert!(copy_d1.contains("[[A copy/doc2]]"), "{copy_d1}");
        assert!(copy_d1.contains("(doc2.md)"), "{copy_d1}");

        // Journal cleaned!
        assert!(list_journal_files(&lib).unwrap().is_empty());
        assert!(host_ops_dir(&lib).is_dir());
    }

    #[test]
    fn recover_partial_duplicate_rolls_back_cleanly_when_remaining_source_vanished() {
        let (_tmp, lib) = setup_fixture_library();

        // Create partial `A copy/` with only `A copy/doc1.md`, then delete `A/sub/doc3.md` externally!
        fs::create_dir_all(lib.join("A copy")).unwrap();
        let d1_bytes = fs::read(lib.join("A/doc1.md")).unwrap();
        fs::write(lib.join("A copy/doc1.md"), &d1_bytes).unwrap();
        fs::remove_file(lib.join("A/sub/doc3.md")).unwrap();

        let now = now_iso8601_utc();
        let journal = OpJournal {
            op_id: "op-crash-dup-rollback".to_string(),
            doc_id: "folder-a".to_string(),
            kind: "folder".to_string(),
            expected_sha256: None,
            payload_sha256: String::new(),
            planned_path: lib.join("A copy").to_string_lossy().into_owned(),
            state: JournalState::Copying,
            started_at: now.clone(),
            updated_at: now.clone(),
            op: Some("duplicate".to_string()),
            title: Some("A copy".to_string()),
            body: None,
            raw_body_sha256: None,
            source_path: Some(lib.join("A").to_string_lossy().into_owned()),
            source_rel: Some("A".to_string()),
            planned_rel: Some("A copy".to_string()),
            target_parent: None,
            actual_path: Some(lib.join("A copy").to_string_lossy().into_owned()),
            quiet_id: Some("partial-root-id".to_string()),
            file_moves: None,
            dir_moves: None,
            rewritten_docs: None,
            asset: Default::default(),
            duplicate: DuplicateJournalFields {
                result_root_id: Some("partial-root-id".to_string()),
                source_items: Some(vec![
                    DuplicatePlanItem {
                        rel: "A".into(),
                        id: "src-a".into(),
                        kind: "folder".into(),
                        dest_rel: "A copy".into(),
                        sha256: None,
                    },
                    DuplicatePlanItem {
                        rel: "A/doc1.md".into(),
                        id: "src-d1".into(),
                        kind: "md".into(),
                        dest_rel: "A copy/doc1.md".into(),
                        sha256: Some(sha256_hex(&d1_bytes)),
                    },
                    DuplicatePlanItem {
                        rel: "A/sub/doc3.md".into(),
                        id: "src-d3".into(),
                        kind: "md".into(),
                        dest_rel: "A copy/sub/doc3.md".into(),
                        sha256: None,
                    },
                ]),
                completed_items: Some(vec![
                    DuplicateCompletedItem {
                        source_rel: "A".into(),
                        source_id: "src-a".into(),
                        dest_rel: "A copy".into(),
                        dest_id: "partial-root-id".into(),
                        kind: "folder".into(),
                        sha256: None,
                        completed_at: now.clone(),
                    },
                    DuplicateCompletedItem {
                        source_rel: "A/doc1.md".into(),
                        source_id: "src-d1".into(),
                        dest_rel: "A copy/doc1.md".into(),
                        dest_id: "partial-d1".into(),
                        kind: "md".into(),
                        sha256: Some(sha256_hex(&d1_bytes)),
                        completed_at: now,
                    },
                ]),
            },
        };
        save_journal_atomic(&lib, &journal).unwrap();

        let report = recover_library(&lib, Some("startup_recovery"));
        assert!(report.ok, "{report:?}");
        assert_eq!(report.items[0].action, "rolled_back_duplicate");
        // Zero partial directory remnants!
        assert!(!lib.join("A copy").exists(), "partial copy must be completely removed");
        // Source folder A still intact!
        assert!(lib.join("A/doc1.md").is_file());
        assert!(list_journal_files(&lib).unwrap().is_empty());
    }

    #[test]
    fn duplicate_into_deeper_parent_rebases_assets_external_links_docxml_mentions_and_bare_wiki() {
        let (_tmp, lib) = setup_fixture_library();
        let lib_s = lib.to_string_lossy().into_owned();

        // Create destination parent folder `Archive`.
        let arch = run_req(json!({
            "op": "create_folder",
            "library": &lib_s,
            "id": "folder-archive",
            "title": "Archive",
            "op_id": "op-mk-arch"
        }));
        assert_eq!(arch["ok"], true, "{arch}");

        // Import a real library `.assets/` image into `A/doc1.md` AND add bare `[[doc2]]` + relative `[Out](../Outside.md)`.
        let src_png = lib.parent().unwrap().join("imported.png");
        fs::write(&src_png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRassets-pool-image").unwrap();
        let imp = run_req(json!({
            "op": "import_asset",
            "library": &lib_s,
            "id": "doc-1",
            "source_path": src_png.to_string_lossy(),
            "op_id": "op-imp-1"
        }));
        assert_eq!(imp["ok"], true, "{imp}");
        let asset_rel = imp["asset_rel"].as_str().unwrap().to_string();

        let d1_read = run_req(json!({ "op": "read", "library": &lib_s, "id": "doc-1" }));
        let d1_body = format!(
            "{}\nBare wiki: [[doc2]]\nExternal rel: [Out](../Outside.md)\n",
            d1_read["body"].as_str().unwrap()
        );
        let d1_save = run_req(json!({
            "op": "save",
            "library": &lib_s,
            "id": "doc-1",
            "expected_sha256": d1_read["sha256"].as_str().unwrap(),
            "body": d1_body,
            "op_id": "op-save-d1-ext"
        }));
        assert_eq!(d1_save["ok"], true, "{d1_save}");

        // Add DocxXML docs in A with an `@mention` using `../A/xml2.xml`.
        let x2 = run_req(json!({
            "op": "create",
            "library": &lib_s,
            "id": "xml-2",
            "kind": "doc",
            "title": "xml2",
            "parent": "folder-a",
            "body": "<title>xml2</title>\n<p>Target XML doc.</p>\n",
            "op_id": "op-mk-x2"
        }));
        assert_eq!(x2["ok"], true, "{x2}");

        let x1 = run_req(json!({
            "op": "create",
            "library": &lib_s,
            "id": "xml-1",
            "kind": "doc",
            "title": "xml1",
            "parent": "folder-a",
            "body": "<title>xml1</title>\n<p>Mentions <cite type=\"doc\" href=\"../A/xml2.xml\" file-type=\"docx\">xml2</cite></p>\n",
            "op_id": "op-mk-x1"
        }));
        assert_eq!(x1["ok"], true, "{x1}");

        // Reject duplicating `A` into its own descendant `A/sub`.
        let bad = run_req(json!({
            "op": "duplicate",
            "library": &lib_s,
            "id": "folder-a",
            "parent": "folder-sub",
            "title": "LoopCopy",
            "op_id": "op-dup-loop"
        }));
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["code"], "INVALID_REQUEST");
        assert!(!lib.join("A/sub/LoopCopy").exists());

        // Duplicate `A` into deeper parent `Archive` as `A copy`.
        let dup = run_req(json!({
            "op": "duplicate",
            "library": &lib_s,
            "id": "folder-a",
            "parent": "folder-archive",
            "title": "A copy",
            "op_id": "op-dup-deep"
        }));
        assert_eq!(dup["ok"], true, "{dup}");

        let copy_d1 = fs::read_to_string(lib.join("Archive/A copy/doc1.md")).unwrap();
        assert!(copy_d1.contains("[[Archive/A copy/doc2]]"), "bare wiki must be rewritten: {copy_d1}");
        assert!(copy_d1.contains(&format!("../../{asset_rel}")), "asset path must rebase depth: {copy_d1}");
        assert!(copy_d1.contains("(../../Outside.md)"), "external rel link must rebase depth: {copy_d1}");

        let copy_x1 = fs::read_to_string(lib.join("Archive/A copy/xml1.xml")).unwrap();
        assert!(copy_x1.contains("href=\"xml2.xml\""), "DocxXML mention must point to copied xml2: {copy_x1}");
        assert!(!copy_x1.contains("../A/xml2.xml"), "DocxXML mention must not point back to A: {copy_x1}");
    }
}
