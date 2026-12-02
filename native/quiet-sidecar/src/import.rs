use std::fs;
use std::path::{Path, PathBuf};

use fdl_core::markdown;
use fdl_core::siyuan;
use fdl_core::store::Store;
use serde::{Deserialize, Serialize};

use crate::journal::validate_op_id;
use crate::tree;
use crate::{OkResponse, Request, SidecarError, format, library_initialized, rel_of};

const IMPORT_FOLDER_LIMIT: usize = 2000;
const IMPORT_FILE_LIMIT: u64 = 32 * 1024 * 1024;
const MAX_SCAN_DEPTH: usize = 32;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct ImportResultFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) imported_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) created_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) failed_count: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportMode {
    Markdown,
    Folder,
    DocxXml,
    SiYuan,
}

impl ImportMode {
    fn parse(raw: Option<&str>) -> Result<Self, SidecarError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("markdown" | "md") => Ok(Self::Markdown),
            Some("folder" | "dir") => Ok(Self::Folder),
            Some("docxml" | "xml" | "doc") => Ok(Self::DocxXml),
            Some("siyuan") => Ok(Self::SiYuan),
            Some("csv" | "tsv" | "table" | "sqlite") => Err(SidecarError::unsupported_table_op(
                "CSV / SQLite database import is not supported by sidecar",
            )),
            Some(other) => Err(SidecarError::invalid(format!(
                "unsupported import_kind {other:?}; expected \"markdown\", \"folder\", \"docxml\", or \"siyuan\""
            ))),
        }
    }
}

fn is_markdown_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "mdown" | "mark" | "txt"
            )
        })
}

fn is_xml_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xml"))
}

fn is_importable_in_folder(p: &Path) -> bool {
    is_markdown_ext(p) || is_xml_ext(p)
}

fn read_bounded_bytes(path: &Path) -> Result<Vec<u8>, SidecarError> {
    let meta = fs::metadata(path)
        .map_err(|e| SidecarError::from_io(e, &format!("stat {}", path.display())))?;
    if meta.len() > IMPORT_FILE_LIMIT {
        return Err(SidecarError::asset_too_large(format!(
            "import file exceeds 32 MiB limit: {}",
            path.display()
        )));
    }
    fs::read(path).map_err(|e| SidecarError::from_io(e, &format!("read {}", path.display())))
}

fn import_markdown_file(
    store: &mut Store,
    path: &Path,
    parent_qid: Option<&str>,
) -> Result<(String, PathBuf), SidecarError> {
    if !is_markdown_ext(path) {
        return Err(SidecarError::invalid_format(format!(
            "unsupported Markdown file extension: {}",
            path.display()
        )));
    }
    let bytes = read_bounded_bytes(path)?;
    let raw = String::from_utf8_lossy(&bytes);
    let text = raw.trim_start_matches('\u{feff}');
    let siyuan_converted = siyuan::markdown_text(text);
    let effective = siyuan_converted.as_deref().unwrap_or(text);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let doc = markdown::parse_file(effective, &stem, path.parent());
    let front = markdown::front_matter(effective).0;
    let qid = store
        .create_markdown_in(&doc, front, parent_qid)
        .map_err(|e| SidecarError::from_store_error(e, "import_markdown"))?;
    let actual = store
        .file_path(&qid)
        .ok_or_else(|| SidecarError::io(format!("imported doc {qid:?} has no file_path")))?;
    Ok((qid, actual))
}

fn import_docxml_file(
    store: &mut Store,
    path: &Path,
    parent_qid: Option<&str>,
) -> Result<(String, PathBuf), SidecarError> {
    if !is_xml_ext(path) {
        return Err(SidecarError::invalid_format(format!(
            "unsupported DocxXML file extension: {}",
            path.display()
        )));
    }
    let bytes = read_bounded_bytes(path)?;
    let text = String::from_utf8(bytes).map_err(|e| {
        SidecarError::invalid_format(format!("DocxXML {} is not UTF-8: {e}", path.display()))
    })?;
    format::validate_docxml(&text)?;
    let qid = store
        .import_into(path, parent_qid)
        .map_err(|e| SidecarError::from_store_error(e, "import_docxml"))?;
    let actual = store
        .file_path(&qid)
        .ok_or_else(|| SidecarError::io(format!("imported xml {qid:?} has no file_path")))?;
    Ok((qid, actual))
}

struct ScannedFolder {
    name: String,
    dirs: Vec<ScannedFolder>,
    docs: Vec<PathBuf>,
    files: usize,
}

fn scan_folder(dir: &Path, depth: usize, total: &mut usize) -> Result<ScannedFolder, SidecarError> {
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Imported")
        .to_string();
    let mut node = ScannedFolder {
        name,
        dirs: Vec::new(),
        docs: Vec::new(),
        files: 0,
    };
    if depth > MAX_SCAN_DEPTH {
        return Ok(node);
    }
    let rd = fs::read_dir(dir)
        .map_err(|e| SidecarError::from_io(e, &format!("read_dir {}", dir.display())))?;
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name().to_string_lossy().to_lowercase());

    for entry in entries {
        let name_str = entry.file_name().to_string_lossy().into_owned();
        if name_str.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        if ft.is_dir() {
            if matches!(name_str.as_str(), "node_modules" | "target") {
                continue;
            }
            let sub = scan_folder(&p, depth + 1, total)?;
            if sub.files > 0 {
                node.files += sub.files;
                node.dirs.push(sub);
            }
        } else if ft.is_file() && is_importable_in_folder(&p) {
            *total += 1;
            if *total > IMPORT_FOLDER_LIMIT {
                return Err(SidecarError::invalid(format!(
                    "folder contains more than {IMPORT_FOLDER_LIMIT} importable files"
                )));
            }
            node.docs.push(p);
            node.files += 1;
        }
    }
    Ok(node)
}

fn import_scanned_folder(
    store: &mut Store,
    node: &ScannedFolder,
    parent_qid: Option<&str>,
    created_paths: &mut Vec<String>,
    last: &mut Option<(String, PathBuf)>,
    failed: &mut usize,
) -> Result<String, SidecarError> {
    let folder_id = store
        .create_folder(&node.name, parent_qid)
        .map_err(|e| SidecarError::from_store_error(e, "create_folder"))?;
    if parent_qid.is_some() {
        let _ = store.set_parent(&folder_id, parent_qid);
    }
    if let Some(dir_path) = store.folder_dir(Some(&folder_id)) {
        created_paths.push(dir_path.to_string_lossy().into_owned());
        if last.is_none() {
            *last = Some((folder_id.clone(), dir_path));
        }
    }
    for sub in &node.dirs {
        let _ = import_scanned_folder(
            store,
            sub,
            Some(&folder_id),
            created_paths,
            last,
            failed,
        )?;
    }
    for doc_path in &node.docs {
        let res = if is_markdown_ext(doc_path) {
            import_markdown_file(store, doc_path, Some(&folder_id))
        } else {
            import_docxml_file(store, doc_path, Some(&folder_id))
        };
        match res {
            Ok((qid, actual)) => {
                created_paths.push(actual.to_string_lossy().into_owned());
                *last = Some((qid, actual));
            }
            Err(_) => {
                *failed += 1;
            }
        }
    }
    Ok(folder_id)
}

fn import_siyuan_source(
    store: &mut Store,
    path: &Path,
    parent_qid: Option<&str>,
    created_paths: &mut Vec<String>,
    last: &mut Option<(String, PathBuf)>,
    failed: &mut usize,
) -> Result<usize, SidecarError> {
    if !siyuan::recognizes(path) {
        return Err(SidecarError::invalid_format(
            "请选择思源笔记的工作空间、笔记本文件夹或 .sy.zip 文件",
        ));
    }
    let src = siyuan::open(path)
        .map_err(|e| SidecarError::invalid_format(format!("failed to open SiYuan source: {e:#}")))?;
    let effective_parent = if src.notebooks.len() > 1 {
        let wrapper = store
            .create_folder("思源笔记", parent_qid)
            .map_err(|e| SidecarError::from_store_error(e, "create SiYuan wrapper folder"))?;
        if parent_qid.is_some() {
            let _ = store.set_parent(&wrapper, parent_qid);
        }
        Some(wrapper)
    } else {
        parent_qid.map(str::to_string)
    };
    let labels = siyuan::Labels {
        attributes: "思源笔记属性".into(),
        block: "块".into(),
        name: "属性".into(),
        value: "值".into(),
        document: "文档".into(),
        query: "思源笔记嵌入块（查询结果没有导入）：".into(),
    };
    let report = siyuan::import(
        store,
        &src,
        effective_parent.as_deref(),
        &labels,
        &mut siyuan::StaticTables,
    )
    .map_err(|e| SidecarError::from_store_error(e, "import SiYuan"))?;
    *failed += report.failed.len();
    for fid in &report.folders {
        if let Some(p) = store.folder_dir(Some(fid)) {
            created_paths.push(p.to_string_lossy().into_owned());
            *last = Some((fid.clone(), p));
        }
    }
    Ok(report.docs)
}

pub(crate) fn handle_import_paths(req: &Request) -> Result<OkResponse, SidecarError> {
    let lib_str = req.library.trim();
    if lib_str.is_empty() {
        return Err(SidecarError::invalid("`library` must not be empty"));
    }
    let lib_path = PathBuf::from(lib_str);
    let op_id = validate_op_id(req.op_id.as_deref()).map_err(SidecarError::invalid)?;
    let mode = ImportMode::parse(req.import_kind.as_deref()).map_err(|e| e.with_op_id(&op_id))?;

    if !library_initialized(&lib_path) {
        return Err(SidecarError::not_found(format!(
            "library does not exist or is not initialized: {}",
            lib_path.display()
        ))
        .with_op_id(&op_id));
    }

    let raw_paths = req
        .paths
        .as_ref()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| {
            SidecarError::invalid("`paths` must be a non-empty array for import_paths")
                .with_op_id(&op_id)
        })?;

    let mut validated_paths = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(
                SidecarError::invalid_path(format!("invalid import path {raw:?}"))
                    .with_op_id(&op_id),
            );
        }
        let pb = PathBuf::from(trimmed);
        if !pb.exists() {
            return Err(SidecarError::invalid_path(format!(
                "import path does not exist: {}",
                pb.display()
            ))
            .with_op_id(&op_id));
        }
        if tree::is_sqlite_name(trimmed)
            || pb
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "csv" | "tsv"))
        {
            return Err(SidecarError::unsupported_table_op(format!(
                "SQLite / CSV database import is not supported: {}",
                pb.display()
            ))
            .with_op_id(&op_id));
        }
        validated_paths.push(pb);
    }

    let mut store = Store::open_for_tools(lib_path.clone())
        .map_err(|e| SidecarError::from_store_error(e, "open library").with_op_id(&op_id))?;

    let (imported_count, created_paths, failed_count, last_entry) = store
        .batch(|store| -> Result<(usize, Vec<String>, usize, Option<(String, PathBuf)>), SidecarError> {
            let parent_entry = match req.parent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => Some(tree::resolve_folder(store, &lib_path, p)?.ok_or_else(|| {
                    SidecarError::not_found(format!("parent folder {p:?} not found"))
                })?),
                None => None,
            };
            let parent_qid = parent_entry.as_ref().map(|e| e.quiet_id.as_str());

            let mut created_paths = Vec::new();
            let mut last_entry: Option<(String, PathBuf)> = None;
            let mut imported_count = 0usize;
            let mut failed_count = 0usize;

            match mode {
                ImportMode::Markdown => {
                    for p in &validated_paths {
                        if !p.is_file() {
                            return Err(SidecarError::invalid_path(format!(
                                "expected a Markdown file, got directory: {}",
                                p.display()
                            )));
                        }
                        let (qid, actual) = import_markdown_file(store, p, parent_qid)?;
                        created_paths.push(actual.to_string_lossy().into_owned());
                        last_entry = Some((qid, actual));
                        imported_count += 1;
                    }
                }
                ImportMode::DocxXml => {
                    for p in &validated_paths {
                        if !p.is_file() {
                            return Err(SidecarError::invalid_path(format!(
                                "expected a DocxXML file, got directory: {}",
                                p.display()
                            )));
                        }
                        let (qid, actual) = import_docxml_file(store, p, parent_qid)?;
                        created_paths.push(actual.to_string_lossy().into_owned());
                        last_entry = Some((qid, actual));
                        imported_count += 1;
                    }
                }
                ImportMode::Folder => {
                    let mut total_files = 0usize;
                    let mut scanned = Vec::new();
                    for p in &validated_paths {
                        if !p.is_dir() {
                            return Err(SidecarError::invalid_path(format!(
                                "expected a directory for folder import: {}",
                                p.display()
                            )));
                        }
                        let tree_node = scan_folder(p, 0, &mut total_files)?;
                        if tree_node.files > 0 {
                            scanned.push(tree_node);
                        }
                    }
                    if total_files == 0 {
                        return Err(SidecarError::invalid_format(
                            "所选文件夹中没有可导入的 Markdown 或 DocxXML 文件",
                        ));
                    }
                    for tree_node in &scanned {
                        let before_failed = failed_count;
                        let _ = import_scanned_folder(
                            store,
                            tree_node,
                            parent_qid,
                            &mut created_paths,
                            &mut last_entry,
                            &mut failed_count,
                        )?;
                        imported_count += tree_node
                            .files
                            .saturating_sub(failed_count.saturating_sub(before_failed));
                    }
                }
                ImportMode::SiYuan => {
                    for p in &validated_paths {
                        imported_count += import_siyuan_source(
                            store,
                            p,
                            parent_qid,
                            &mut created_paths,
                            &mut last_entry,
                            &mut failed_count,
                        )?;
                    }
                }
            }

            if imported_count == 0 {
                return Err(SidecarError::invalid_format("没有成功导入任何文档"));
            }

            Ok((imported_count, created_paths, failed_count, last_entry))
        })
        .map_err(|e| SidecarError::from_store_error(e, "import_paths batch").with_op_id(&op_id))?
        .map_err(|e| e.with_op_id(&op_id))?;

    let (last_id, last_path) = last_entry
        .unwrap_or_else(|| (String::new(), lib_path.clone()));
    let rel = rel_of(&lib_path, &last_path);

    Ok(OkResponse {
        ok: true,
        id: last_id,
        path: last_path.to_string_lossy().into_owned(),
        rel: (!rel.is_empty()).then_some(rel),
        sha256: String::new(),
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
        import: ImportResultFields {
            imported_count: Some(imported_count),
            created_paths: Some(created_paths),
            failed_count: (failed_count > 0).then_some(failed_count),
        },
    })
}
