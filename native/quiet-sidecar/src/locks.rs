use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// Two-tier hierarchical lock state for a single Quiet library.
///
/// Strict acquisition order (prevents deadlock by construction):
///   Level 1: `tree_rw` (read for single-doc ops; write for tree-structural ops & recovery)
///   Level 2: `doc_locks[doc_key]` (only acquired while holding `tree_rw.read()`, max 1 per op)
///   Level 3: leaf metadata mutexes (`receipts_lock`, `id_map_lock`, `asset_index_lock`)
///
/// Never upgrade `tree_rw.read()` to `tree_rw.write()` while holding a lock: drop Level 2 and
/// Level 1 first, then re-acquire `tree_rw.write()`.
pub(crate) struct LibraryLocks {
    pub(crate) tree_rw: RwLock<()>,
    doc_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub(crate) receipts_lock: Mutex<()>,
    pub(crate) id_map_lock: Mutex<()>,
    pub(crate) asset_index_lock: Mutex<()>,
    pub(crate) startup_recovered: AtomicBool,
}

impl LibraryLocks {
    fn new() -> Self {
        Self {
            tree_rw: RwLock::new(()),
            doc_locks: Mutex::new(HashMap::new()),
            receipts_lock: Mutex::new(()),
            id_map_lock: Mutex::new(()),
            asset_index_lock: Mutex::new(()),
            startup_recovered: AtomicBool::new(false),
        }
    }

    pub(crate) fn doc_lock(&self, doc_key: &str) -> Arc<Mutex<()>> {
        let mut map = self.doc_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(doc_key.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }
}

pub(crate) struct LockManager {
    libraries: Mutex<HashMap<PathBuf, Arc<LibraryLocks>>>,
}

impl LockManager {
    pub(crate) fn new() -> Self {
        Self {
            libraries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn library(&self, lib_path: &Path) -> Arc<LibraryLocks> {
        let key = normalize_library_key(lib_path);
        let mut map = self.libraries.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(key)
                .or_insert_with(|| Arc::new(LibraryLocks::new())),
        )
    }
}

static GLOBAL_LOCKS: OnceLock<LockManager> = OnceLock::new();

pub(crate) fn global_locks() -> &'static LockManager {
    GLOBAL_LOCKS.get_or_init(LockManager::new)
}

/// Canonicalize existing ancestor + lexical tail so `/tmp/foo` and `/private/tmp/foo/`
/// map to the exact same `LibraryLocks` both before and after the directory is created.
pub(crate) fn normalize_library_key(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => break,
        }
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| clean_lexical(cur));
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    base
}

fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Normalize a document's library-relative path for per-document lock keying.
/// Lowercased so case-insensitive filesystems (macOS APFS / Windows) cannot split locks.
pub(crate) fn normalize_doc_key(rel: &str) -> String {
    rel.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_ascii_lowercase()
}
