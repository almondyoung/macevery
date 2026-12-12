use crate::db::{Database, FileUpsert, SCANNER_SEEN_MAX_PAGES};
use crate::error::{MacEveryError, Result};
use crate::model::{FileKind, FileRecord};
use std::borrow::Cow;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct IndexRequest {
    pub roots: Vec<PathBuf>,
    pub excludes: Vec<String>,
    pub rebuild: bool,
}

#[derive(Clone, Debug, Default)]
pub struct IndexSummary {
    pub indexed: u64,
    /// Outer files INSERT/UPDATE rows. Complete refreshes preserve unchanged
    /// rows; legacy scans also count generation-only changes.
    pub rows_written: u64,
    pub unchanged: u64,
    pub deleted: u64,
    pub warnings: Vec<String>,
    pub retry_paths: Vec<PathBuf>,
    pub deferred_cleanups: Vec<(PathBuf, i64)>,
    /// An exact refresh was rolled back before retrying with legacy generations.
    pub legacy_fallback: bool,
}

pub fn index_paths(db: &Database, request: &IndexRequest) -> Result<IndexSummary> {
    if request.roots.is_empty() {
        return Err(MacEveryError::Cli(
            "index requires at least one root".into(),
        ));
    }
    let matcher = ExcludeMatcher::new(&crate::config::runtime_excludes(
        request.excludes.clone(),
        db.path(),
    ));
    // Fail before a potentially large DELETE. Recheck scan-time I/O failures
    // below as a mount can disappear between validation and enumeration.
    if request.rebuild {
        for root in &request.roots {
            if matcher.is_excluded(root) {
                return Err(MacEveryError::Cli(format!(
                    "index root {} is excluded",
                    root.display()
                )));
            }
            fs::symlink_metadata(root)
                .and_then(|meta| {
                    if meta.is_dir() {
                        fs::read_dir(root).map(drop)
                    } else {
                        Ok(())
                    }
                })
                .map_err(|e| MacEveryError::Cli(format!("index root {}: {e}", root.display())))?;
        }
    }

    let roots = request
        .roots
        .iter()
        .map(|path| path.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    let mut summary = IndexSummary::default();
    db.begin()?;
    let result = (|| {
        if request.rebuild {
            db.clear_index()?;
        }
        db.set_roots(&roots)?;
        db.set_excludes(&request.excludes)?;

        // Capture *before* walking: the next watcher must replay changes
        // made while we were scanning, even if the old roots were different.
        let boundary = request.rebuild.then(crate::watch::current_event_id);
        let indexed_at = now_index_generation();
        let mut upsert = db.prepare_file_upsert()?;
        for root in &request.roots {
            let from = summary.retry_paths.len();
            scan_path(&mut upsert, root, &matcher, indexed_at, &mut summary)?;
            if request.rebuild && summary.retry_paths[from..].contains(root) {
                return Err(MacEveryError::Cli(format!(
                    "cannot fully read index root {}",
                    root.display()
                )));
            }
        }
        drop(upsert);
        if !request.rebuild {
            cleanup_stale_if_complete(db, &request.roots, indexed_at, &mut summary)?;
        }
        if !summary.warnings.is_empty() {
            // The one-shot command cannot retain watch's retry plan in RAM.
            // Zero forces startup recovery even if no more events arrive.
            db.set_meta(crate::watch::META_LAST_EVENT_ID, "0")?;
        } else if let Some(id) = boundary {
            db.set_meta(crate::watch::META_LAST_EVENT_ID, &id.to_string())?;
        }
        db.set_meta("last_indexed_at", &now_epoch().to_string())?;
        Ok(())
    })();
    finish_write(db, result)?;
    Ok(summary)
}

pub fn refresh_path(db: &Database, path: &Path, excludes: &[String]) -> Result<IndexSummary> {
    refresh_path_with_budget(db, path, excludes, Some(SCANNER_SEEN_MAX_PAGES))
}

/// Existing deferred generation cleanup requires every recovered row to be
/// stamped again. Watch keeps this conservative path until that debt retires.
pub(crate) fn refresh_path_legacy(
    db: &Database,
    path: &Path,
    excludes: &[String],
) -> Result<IndexSummary> {
    refresh_path_with_budget(db, path, excludes, None)
}

fn refresh_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    // Permission and transient I/O errors are not evidence of deletion.
    Ok(match fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(err) => return Err(err.into()),
    })
}

fn write_metadata(
    upsert: &mut FileUpsert<'_>,
    path: &Path,
    metadata: &fs::Metadata,
    indexed_at: i64,
    summary: &mut IndexSummary,
) -> Result<()> {
    let kind = classify(path, metadata);
    let mut record = FileRecord::new(path.to_string_lossy().to_string(), kind, indexed_at);
    record.size = if metadata.is_file() {
        Some(metadata.len() as i64)
    } else {
        None
    };
    record.mtime = Some(metadata.mtime());
    record.ctime = Some(metadata.ctime());
    record.dev = Some(metadata.dev() as i64);
    record.inode = Some(metadata.ino() as i64);
    if upsert.upsert(&record)? {
        summary.rows_written += 1;
    } else {
        summary.unchanged += 1;
    }
    summary.indexed += 1;

    Ok(())
}

fn write_leaf(
    db: &Database,
    upsert: &mut FileUpsert<'_>,
    path: &Path,
    metadata: &fs::Metadata,
    indexed_at: i64,
    summary: &mut IndexSummary,
) -> Result<()> {
    let path_text = path.to_string_lossy();
    if matches!(
        db.kind_for_path(&path_text)?,
        Some(FileKind::Directory | FileKind::App)
    ) {
        db.delete_path_prefix(&path_text)?;
    }
    write_metadata(upsert, path, metadata, indexed_at, summary)?;
    summary.deleted += db.delete_nfc_aliases_for_path(&path_text)?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) const LEAF_BATCH_SIZE: usize = 128;

/// Only independent, existing leaves after watch's path folding. A directory
/// or removal needs the ordinary subtree path. Probe before taking the writer
/// lock, and never publish a success for a partial or failed transaction.
#[cfg(target_os = "macos")]
pub(crate) fn refresh_leaf_batch(
    db: &Database,
    paths: &[String],
    excludes: &[String],
) -> Result<Option<IndexSummary>> {
    if !(2..=LEAF_BATCH_SIZE).contains(&paths.len()) {
        return Ok(None);
    }
    let matcher = ExcludeMatcher::new(excludes);
    let mut leaves = Vec::with_capacity(paths.len());
    for name in paths {
        let path = Path::new(name);
        if matcher.is_excluded(path) {
            continue;
        }
        let Some(metadata) = refresh_metadata(path)? else {
            return Ok(None);
        };
        if metadata.is_dir() {
            return Ok(None);
        }
        leaves.push((path, metadata));
    }
    let mut summary = IndexSummary::default();
    if !leaves.is_empty() {
        db.begin()?;
        let result = (|| {
            // Each leaf can contribute at most one seen ID, even with sparse IDs.
            let mut upsert = db.prepare_scanner_upsert(leaves.len())?;
            let indexed_at = now_index_generation();
            for (path, metadata) in leaves {
                write_leaf(db, &mut upsert, path, &metadata, indexed_at, &mut summary)?;
            }
            Ok(())
        })();
        finish_write(db, result)?;
    }
    Ok(Some(summary))
}

fn refresh_path_with_budget(
    db: &Database,
    path: &Path,
    excludes: &[String],
    exact_pages: Option<usize>,
) -> Result<IndexSummary> {
    let mut summary = IndexSummary::default();
    let matcher = ExcludeMatcher::new(excludes);
    if matcher.is_excluded(path) {
        return Ok(summary);
    }
    let metadata = refresh_metadata(path)?;
    db.begin()?;
    let mut fallback = false;
    let result = (|| {
        let Some(metadata) = metadata else {
            // Coalesced subtree events may arrive after the parent row vanished.
            return db.delete_path_prefix(&path.to_string_lossy());
        };
        let indexed_at = now_index_generation();
        let mut upsert = prepare_refresh_upsert(db, exact_pages)?;
        if !metadata.is_dir() {
            return write_leaf(db, &mut upsert, path, &metadata, indexed_at, &mut summary);
        }
        scan_path(&mut upsert, path, &matcher, indexed_at, &mut summary)?;
        fallback =
            exact_pages.is_some() && (upsert.seen_limit_exceeded() || !summary.warnings.is_empty());
        if !fallback {
            if let Some(seen) = upsert.into_seen_ids() {
                summary.deleted += db.delete_unseen_under_roots(&[path.to_path_buf()], &seen)?;
            } else {
                cleanup_stale_if_complete(db, &[path.to_path_buf()], indexed_at, &mut summary)?;
            }
        }
        Ok(())
    })();

    if result.is_ok() && fallback {
        // Partial scans cannot safely use a transient seen set for later
        // generation-based cleanup. Discard ALL fast writes, then preserve the
        // established partial-scan/retry semantics in one legacy transaction.
        db.rollback()?;
        let mut summary = refresh_path_legacy(db, path, excludes)?;
        summary.legacy_fallback = true;
        return Ok(summary);
    }

    finish_write(db, result)?;

    Ok(summary)
}

pub fn refresh_roots(
    db: &Database,
    roots: &[PathBuf],
    excludes: &[String],
) -> Result<IndexSummary> {
    refresh_roots_with_budget(db, roots, excludes, Some(SCANNER_SEEN_MAX_PAGES))
}

pub(crate) fn refresh_roots_legacy(
    db: &Database,
    roots: &[PathBuf],
    excludes: &[String],
) -> Result<IndexSummary> {
    refresh_roots_with_budget(db, roots, excludes, None)
}

fn refresh_roots_with_budget(
    db: &Database,
    roots: &[PathBuf],
    excludes: &[String],
    exact_pages: Option<usize>,
) -> Result<IndexSummary> {
    let mut summary = IndexSummary::default();
    let matcher = ExcludeMatcher::new(excludes);
    db.begin()?;
    let mut fallback = false;
    let result = (|| {
        let indexed_at = now_index_generation();
        let mut upsert = prepare_refresh_upsert(db, exact_pages)?;
        for root in roots {
            scan_path(&mut upsert, root, &matcher, indexed_at, &mut summary)?;
            if upsert.seen_limit_exceeded() {
                break;
            }
        }
        fallback =
            exact_pages.is_some() && (upsert.seen_limit_exceeded() || !summary.warnings.is_empty());
        let seen = upsert.into_seen_ids();
        if fallback {
            return Ok(());
        }
        if let Some(seen) = seen {
            summary.deleted += db.delete_unseen_under_roots(roots, &seen)?;
        } else {
            cleanup_stale_if_complete(db, roots, indexed_at, &mut summary)?;
        }
        db.set_meta("last_indexed_at", &now_epoch().to_string())?;
        Ok(())
    })();

    if result.is_ok() && fallback {
        db.rollback()?;
        let mut summary = refresh_roots_legacy(db, roots, excludes)?;
        summary.legacy_fallback = true;
        return Ok(summary);
    }

    finish_write(db, result)?;

    Ok(summary)
}

fn prepare_refresh_upsert(db: &Database, exact_pages: Option<usize>) -> Result<FileUpsert<'_>> {
    match exact_pages {
        Some(max_pages) => db.prepare_scanner_upsert(max_pages),
        None => db.prepare_file_upsert(),
    }
}

const MAX_SCAN_DEPTH: u32 = 256;

fn finish_write(db: &Database, result: Result<()>) -> Result<()> {
    let result = result.and_then(|()| db.commit());
    if result.is_err() {
        // COMMIT failures can leave an active SQLite transaction too.
        let _ = db.rollback();
    }
    result
}

fn scan_path(
    upsert: &mut FileUpsert<'_>,
    path: &Path,
    excludes: &ExcludeMatcher,
    indexed_at: i64,
    summary: &mut IndexSummary,
) -> Result<()> {
    if upsert.seen_limit_exceeded() {
        return Ok(());
    }
    scan_path_inner(upsert, path, excludes, indexed_at, summary, 0)
}

fn scan_path_inner(
    upsert: &mut FileUpsert<'_>,
    path: &Path,
    excludes: &ExcludeMatcher,
    indexed_at: i64,
    summary: &mut IndexSummary,
    depth: u32,
) -> Result<()> {
    if depth > MAX_SCAN_DEPTH {
        summary.retry_paths.push(path.to_path_buf());
        summary.warnings.push(format!(
            "{}: exceeded max depth {MAX_SCAN_DEPTH}",
            path.to_string_lossy()
        ));
        return Ok(());
    }

    if excludes.is_excluded(path) {
        return Ok(());
    }

    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) => {
            summary.retry_paths.push(path.to_path_buf());
            summary
                .warnings
                .push(format!("{}: {}", path.to_string_lossy(), err));
            return Ok(());
        }
    };

    write_metadata(upsert, path, &metadata, indexed_at, summary)?;
    if metadata.is_dir() {
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(err) => {
                summary.retry_paths.push(path.to_path_buf());
                summary
                    .warnings
                    .push(format!("{}: {}", path.to_string_lossy(), err));
                return Ok(());
            }
        };
        for entry in entries {
            if upsert.seen_limit_exceeded() {
                break;
            }
            match entry {
                Ok(entry) => scan_path_inner(
                    upsert,
                    &entry.path(),
                    excludes,
                    indexed_at,
                    summary,
                    depth + 1,
                )?,
                Err(err) => {
                    summary.retry_paths.push(path.to_path_buf());
                    summary
                        .warnings
                        .push(format!("{}: {}", path.to_string_lossy(), err));
                }
            }
        }
    }

    Ok(())
}

fn cleanup_stale_if_complete(
    db: &Database,
    roots: &[PathBuf],
    indexed_at: i64,
    summary: &mut IndexSummary,
) -> Result<()> {
    if summary.warnings.is_empty() {
        summary.deleted += db.delete_stale_under_roots(roots, indexed_at)?;
    } else {
        summary
            .deferred_cleanups
            .extend(roots.iter().cloned().map(|root| (root, indexed_at)));
        summary
            .warnings
            .push("stale cleanup deferred until incomplete subtrees recover".to_string());
    }
    Ok(())
}

fn classify(path: &Path, metadata: &fs::Metadata) -> FileKind {
    if metadata.file_type().is_symlink() {
        FileKind::Symlink
    } else if metadata.is_dir()
        && path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| value.eq_ignore_ascii_case("app"))
            .unwrap_or(false)
    {
        FileKind::App
    } else if metadata.is_dir() {
        FileKind::Directory
    } else if metadata.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ExcludeMatcher {
    // Group suffixes by their first component. The callback and scanner can
    // reject a path without allocating a Vec for every filesystem event.
    patterns: std::collections::HashMap<String, Vec<Vec<String>>>,
    working_dir: std::sync::OnceLock<Option<PathBuf>>,
}

impl ExcludeMatcher {
    pub(crate) fn new(excludes: &[String]) -> Self {
        let mut patterns = std::collections::HashMap::<String, Vec<Vec<String>>>::new();
        for pattern in excludes {
            let normalized = crate::unicode::normalize_nfc(pattern.trim());
            let mut parts = normalized.split('/').filter(|part| !part.is_empty());
            if let Some(first) = parts.next() {
                let suffix = parts.map(str::to_string).collect::<Vec<_>>();
                let choices = patterns.entry(first.to_string()).or_default();
                if !choices.contains(&suffix) {
                    choices.push(suffix);
                }
            }
        }
        Self {
            patterns,
            working_dir: Default::default(),
        }
    }

    pub(crate) fn is_excluded(&self, path: &Path) -> bool {
        // Keep relative paths in the index, but compare them with absolute
        // controls as well. Resolve the working directory once per scan.
        self.matches_components(path)
            || (path.is_relative()
                && self
                    .working_dir
                    .get_or_init(|| std::env::current_dir().ok())
                    .as_ref()
                    .is_some_and(|cwd| self.matches_components(&cwd.join(path))))
    }

    fn matches_components(&self, path: &Path) -> bool {
        let mut components = path.components().filter_map(component_text);
        while let Some(first) = components.next() {
            // Non-ASCII names can normalize to ASCII rules (e.g. K -> K).
            let first_key = crate::unicode::normalize_nfc(first.as_ref());
            if let Some(suffixes) = self.patterns.get(first_key.as_ref()) {
                for suffix in suffixes {
                    let mut tail = components.clone();
                    if suffix.iter().all(|expected| {
                        tail.next()
                            .is_some_and(|value| crate::unicode::paths_nfc_eq(&value, expected))
                    }) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

#[cfg(test)]
fn should_exclude(path: &Path, excludes: &[String]) -> bool {
    ExcludeMatcher::new(excludes).is_excluded(path)
}

fn component_text(component: Component<'_>) -> Option<Cow<'_, str>> {
    match component {
        Component::Prefix(prefix) => Some(prefix.as_os_str().to_string_lossy()),
        Component::Normal(value) => Some(value.to_string_lossy()),
        Component::CurDir => Some(Cow::Borrowed(".")),
        Component::ParentDir => Some(Cow::Borrowed("..")),
        Component::RootDir => None,
    }
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

fn now_index_generation() -> i64 {
    static LAST_GENERATION: AtomicI64 = AtomicI64::new(0);
    let wall_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    next_index_generation(&LAST_GENERATION, wall_now)
}

fn next_index_generation(last: &AtomicI64, wall_now: i64) -> i64 {
    // Deferred cleanup must never see a later scan as older after a clock rollback.
    // This orders this process's scans; persisted history from other processes is
    // still wall-clock based, as before.
    let previous = last
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
            Some(wall_now.max(previous.saturating_add(1)))
        })
        .expect("generation update always returns Some");
    wall_now.max(previous.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::{index_paths, refresh_path, refresh_roots, should_exclude, IndexRequest};
    use crate::db::Database;
    use crate::model::FileKind;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn rebuild_failure_keeps_rows_configuration_revision_and_checkpoint() {
        let temp = unique_temp_dir("macevery-rebuild-atomic");
        let old = temp.join("old");
        let root = temp.join("new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(old.join("keep"), b"keep").unwrap();
        fs::write(root.join("new.txt"), b"new").unwrap();
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        let mut request = IndexRequest {
            roots: vec![old],
            excludes: vec!["old-ignore".into()],
            rebuild: true,
        };
        index_paths(&db, &request).unwrap();
        db.set_meta("watch_last_event_id", "23").unwrap();
        db.set_meta("last_indexed_at", "42").unwrap();
        let state = || {
            (
                db.all_records().unwrap(),
                db.roots_and_excludes().unwrap(),
                db.content_stamp().unwrap(),
                db.get_meta("watch_last_event_id").unwrap(),
                db.get_meta("last_indexed_at").unwrap(),
            )
        };
        let before = state();
        request.roots = vec![root];
        request.excludes = vec!["new-ignore".into()];
        let conn = crate::sqlite::Connection::open_existing(db.path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_file BEFORE INSERT ON files
            WHEN NEW.basename='new.txt' BEGIN SELECT RAISE(ABORT,'simulated write error'); END;",
        )
        .unwrap();
        assert!(index_paths(&db, &request).is_err());
        assert_eq!(before, state());
        conn.execute_batch("DROP TRIGGER reject_file;").unwrap();
        request.roots.push(temp.join("unmounted"));
        assert!(index_paths(&db, &request).is_err());
        assert_eq!(before, state());
        request.roots.pop();
        let lower = crate::watch::current_event_id();
        assert_eq!(index_paths(&db, &request).unwrap().indexed, 2);
        let upper = crate::watch::current_event_id();
        let replay = db
            .get_meta("watch_last_event_id")
            .unwrap()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((lower..=upper).contains(&replay));
        assert!(db
            .all_records()
            .unwrap()
            .iter()
            .all(|r| r.basename != "keep"));
        assert_eq!(db.roots_and_excludes().unwrap().1, request.excludes);
        request.roots.clear();
        assert!(index_paths(&db, &request).is_err());
        drop(conn);
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn incomplete_rebuild_requests_startup_recovery_and_excludes_controls_only() {
        let temp = unique_temp_dir("macevery-rebuild-partial");
        let deep = (0..=super::MAX_SCAN_DEPTH).fold(temp.clone(), |p, _| p.join("d"));
        fs::create_dir_all(&deep).unwrap();
        fs::write(temp.join("visible"), b"1").unwrap();
        fs::write(temp.join("macevery-watch-trigger.jsonl"), b"log").unwrap();
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        db.set_meta("watch_last_event_id", "456").unwrap();
        let request = IndexRequest {
            roots: vec![temp.clone()],
            excludes: vec![],
            rebuild: true,
        };
        let summary = index_paths(&db, &request).unwrap();
        assert!(!summary.warnings.is_empty());
        assert_eq!(summary.retry_paths, [deep]);
        assert_eq!(
            db.get_meta("watch_last_event_id").unwrap().as_deref(),
            Some("0")
        );
        let names = db
            .all_records()
            .unwrap()
            .into_iter()
            .map(|r| r.basename)
            .collect::<Vec<_>>();
        assert!(names.iter().any(|name| name == "visible"));
        assert!(!names
            .iter()
            .any(|name| name.starts_with("index.sqlite") || name.ends_with(".jsonl")));
        assert!(db.roots_and_excludes().unwrap().1.is_empty());
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn ascii_excludes_and_single_refresh_include_canonical_spellings() {
        for excludes in [vec!["K".to_string()], vec!["K".to_string(), "其他".into()]] {
            assert!(should_exclude(Path::new("/tmp/K/file"), &excludes));
            assert!(!should_exclude(Path::new("/tmp/k/file"), &excludes));
        }
        assert!(should_exclude(
            Path::new("/tmp/one/K/file"),
            &["one/K".into()]
        ));
        let temp = unique_temp_dir("macevery-ascii-alias");
        fs::create_dir_all(&temp).unwrap();
        fs::write(temp.join("K"), b"data").unwrap();
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        db.upsert_file(&crate::model::FileRecord::new(
            temp.join("K").to_string_lossy().into_owned(),
            FileKind::File,
            1,
        ))
        .unwrap();
        let summary = refresh_path(&db, &temp.join("K"), &[]).unwrap();
        assert_eq!(summary.deleted, 1);
        assert_eq!(db.all_records().unwrap().len(), 1);
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn compiled_excludes_preserve_component_window_semantics() {
        use super::{component_text, ExcludeMatcher};
        use std::os::unix::ffi::OsStringExt;
        let excludes = [
            "",
            " / ",
            ".git",
            "Library/Caches",
            "Library/Mail",
            "a/a/b",
            "a/b",
            "./x",
            "../x",
            "重复/目录",
            " bad�/x ",
            "//a///b//",
        ]
        .map(str::to_string);
        let matcher = ExcludeMatcher::new(&excludes);
        // The pre-optimization component-window contract is the oracle. Include
        // overlapping starts, relative components, lookalikes and lossy paths.
        let mut paths = [
            "/",
            "",
            "./x",
            "../x",
            "/x/a/a/b/c",
            "a/a/a/b",
            "a/b-old",
            "a/b",
            "/Library/Caches/x",
            "Library/Mail",
            "Library/Caches-old/x",
            "/重复/目录/x",
            "/重复/目录外/x",
            "/foo/.git/x",
            "/foo/.github/x",
        ]
        .map(PathBuf::from)
        .to_vec();
        paths.push(PathBuf::from(std::ffi::OsString::from_vec(
            b"/foo/bad\xff/x".to_vec(),
        )));
        for path in paths {
            let components = path
                .components()
                .filter_map(component_text)
                .collect::<Vec<_>>();
            let expected = excludes.iter().any(|pattern| {
                let parts = pattern
                    .trim()
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>();
                !parts.is_empty()
                    && components.windows(parts.len()).any(|window| {
                        window
                            .iter()
                            .zip(&parts)
                            .all(|(value, part)| value.as_ref() == *part)
                    })
            });
            assert_eq!(matcher.is_excluded(&path), expected, "{}", path.display());
        }
    }

    #[test]
    fn clock_rollback_keeps_recovered_rows_newer_than_deferred_cleanup() {
        use super::next_index_generation;
        use crate::model::FileRecord;
        use std::sync::atomic::AtomicI64;
        let clock = AtomicI64::new(0);
        let deferred_generation = next_index_generation(&clock, 100);
        let recovered_generation = next_index_generation(&clock, 90);
        assert_eq!(deferred_generation, 100);
        assert_eq!(recovered_generation, 101);
        assert_eq!(next_index_generation(&clock, 90), 102);
        assert_eq!(next_index_generation(&clock, 200), 200);

        let temp = unique_temp_dir("macevery-clock-rollback");
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        for (path, generation) in [
            ("/root/stale.txt", 1),
            ("/root/recovered.txt", recovered_generation),
        ] {
            db.upsert_file(&FileRecord::new(
                path.to_string(),
                FileKind::File,
                generation,
            ))
            .unwrap();
        }
        assert_eq!(
            db.delete_stale_under_roots(&[PathBuf::from("/root")], deferred_generation)
                .unwrap(),
            1
        );
        assert!(db.kind_for_path("/root/stale.txt").unwrap().is_none());
        assert!(db.kind_for_path("/root/recovered.txt").unwrap().is_some());
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn excludes_components_and_suffixes() {
        let excludes = vec!["node_modules".to_string(), "Library/Caches".to_string()];
        assert!(should_exclude(
            Path::new("/tmp/project/node_modules/pkg"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/Users/me/Library/Caches"),
            &excludes
        ));
        assert!(!should_exclude(Path::new("/tmp/project/src"), &excludes));
    }

    #[test]
    fn exclude_does_not_match_partial_names() {
        let excludes = vec!["build".to_string()];
        assert!(should_exclude(Path::new("/tmp/project/build"), &excludes));
        assert!(should_exclude(
            Path::new("/tmp/project/build/output/file.o"),
            &excludes
        ));
        assert!(!should_exclude(Path::new("/tmp/rebuild"), &excludes));
        assert!(!should_exclude(
            Path::new("/tmp/project/rebuilder"),
            &excludes
        ));
        assert!(!should_exclude(
            Path::new("/tmp/project/prebuild/src"),
            &excludes
        ));
    }

    #[test]
    fn exclude_multi_segment_pattern() {
        let excludes = vec!["Library/Caches".to_string(), ".cargo/registry".to_string()];
        assert!(should_exclude(
            Path::new("/Users/me/Library/Caches"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/Users/me/Library/Caches/com.apple.foo"),
            &excludes
        ));
        assert!(!should_exclude(
            Path::new("/Users/me/Library/Preferences"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/Users/me/.cargo/registry/crates"),
            &excludes
        ));
        assert!(!should_exclude(
            Path::new("/Users/me/.cargo/bin/tool"),
            &excludes
        ));
    }

    #[test]
    fn exclude_multi_segment_pattern_matches_relative_roots() {
        let excludes = vec!["Library/Caches".to_string()];
        assert!(should_exclude(Path::new("Library/Caches"), &excludes));
        assert!(should_exclude(
            Path::new("project/Library/Caches/com.apple.foo"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/Library/Caches/"),
            &["/Library/Caches/".to_string()]
        ));
        assert!(!should_exclude(Path::new("Library/Caches-old"), &excludes));
        assert!(!should_exclude(
            Path::new("SomeLibrary/Caches/file"),
            &excludes
        ));
    }

    #[test]
    fn exclude_common_defaults() {
        let excludes = vec![
            "node_modules".to_string(),
            ".git".to_string(),
            "target".to_string(),
            "DerivedData".to_string(),
            ".DS_Store".to_string(),
        ];
        assert!(should_exclude(
            Path::new("/home/user/project/node_modules/lodash"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/home/user/project/.git/objects"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/home/user/rust/target/release"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/home/user/ios/DerivedData/Build"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/home/user/folder/.DS_Store"),
            &excludes
        ));
        assert!(!should_exclude(
            Path::new("/home/user/project/src/main.rs"),
            &excludes
        ));
        assert!(!should_exclude(
            Path::new("/home/user/targets/readme.md"),
            &excludes
        ));
    }

    #[test]
    fn refresh_roots_removes_stale_deleted_entries() {
        let temp = unique_temp_dir("macevery-stale-test");
        let root = temp.join("root");
        let file = root.join("gone.txt");
        fs::create_dir_all(&root).unwrap();
        fs::write(&file, "hello").unwrap();

        let db = Database::open(temp.join("index.sqlite")).unwrap();
        let file_path = file.to_string_lossy().to_string();
        index_paths(
            &db,
            &IndexRequest {
                roots: vec![root.clone()],
                excludes: Vec::new(),
                rebuild: true,
            },
        )
        .unwrap();
        assert!(db
            .all_records()
            .unwrap()
            .iter()
            .any(|record| record.path == file_path));

        fs::remove_file(&file).unwrap();
        let summary = refresh_roots(&db, &[root], &[]).unwrap();
        assert!(summary.deleted > 0);
        assert!(!db
            .all_records()
            .unwrap()
            .iter()
            .any(|record| record.path == file_path));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn refresh_path_replacing_directory_with_file_removes_old_children() {
        let temp = unique_temp_dir("macevery-replace-dir-test");
        let root = temp.join("root");
        let replaced = root.join("replaced");
        let child = replaced.join("child.txt");
        fs::create_dir_all(&replaced).unwrap();
        fs::write(&child, "hello").unwrap();

        let db = Database::open(temp.join("index.sqlite")).unwrap();
        let replaced_path = replaced.to_string_lossy().to_string();
        let child_path = child.to_string_lossy().to_string();
        index_paths(
            &db,
            &IndexRequest {
                roots: vec![root.clone()],
                excludes: Vec::new(),
                rebuild: true,
            },
        )
        .unwrap();
        assert!(db
            .all_records()
            .unwrap()
            .iter()
            .any(|record| record.path == child_path));

        fs::remove_dir_all(&replaced).unwrap();
        fs::write(&replaced, "now a file").unwrap();
        refresh_path(&db, &replaced, &[]).unwrap();

        let records = db.all_records().unwrap();
        assert!(records
            .iter()
            .any(|record| record.path == replaced_path && record.kind == FileKind::File));
        assert!(!records.iter().any(|record| record.path == child_path));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn leaf_event_removes_stale_subtree_when_ancestor_is_now_a_file() {
        let temp = unique_temp_dir("macevery-replaced-ancestor");
        let root = temp.join("root");
        let parent = root.join("parent");
        let child = parent.join("child-dir");
        let grandchild = child.join("gone.txt");
        fs::create_dir_all(&child).unwrap();
        fs::write(&grandchild, "old").unwrap();
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        index_paths(
            &db,
            &IndexRequest {
                roots: vec![root],
                excludes: vec![],
                rebuild: true,
            },
        )
        .unwrap();
        fs::remove_dir_all(&parent).unwrap();
        fs::write(&parent, "now a file").unwrap();
        refresh_path(&db, &child, &[]).unwrap();
        assert!(db
            .kind_for_path(&child.to_string_lossy())
            .unwrap()
            .is_none());
        assert!(db
            .kind_for_path(&grandchild.to_string_lossy())
            .unwrap()
            .is_none());
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn excluded_refresh_does_not_open_a_transaction_or_change_records() {
        let temp = unique_temp_dir("macevery-excluded-refresh");
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        let excluded = temp.join("project/.git/objects");
        db.begin().unwrap();
        let summary = refresh_path(&db, &excluded, &[".git".to_string()]).unwrap();
        assert_eq!(summary.indexed, 0);
        assert_eq!(summary.deleted, 0);
        // A nested BEGIN or COMMIT in refresh_path would fail this contract.
        db.rollback().unwrap();
        assert!(db.all_records().unwrap().is_empty());
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn metadata_error_keeps_indexed_directory_and_children() {
        use crate::model::FileRecord;
        use std::os::unix::fs::symlink;
        let temp = unique_temp_dir("macevery-metadata-error");
        fs::create_dir_all(&temp).unwrap();
        let loop_path = temp.join("loop");
        symlink("loop", &loop_path).unwrap();
        let path = loop_path.join("indexed-dir");
        let child = path.join("keep.txt");
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        for (path, kind) in [(&path, FileKind::Directory), (&child, FileKind::File)] {
            db.upsert_file(&FileRecord::new(
                path.to_string_lossy().into_owned(),
                kind,
                1,
            ))
            .unwrap();
        }
        // ELOOP is deterministic even when tests run with elevated privileges.
        assert!(refresh_path(&db, &path, &[]).is_err());
        assert_eq!(db.all_records().unwrap().len(), 2);
        fs::remove_file(loop_path).unwrap();
        fs::create_dir_all(&path).unwrap();
        fs::write(&child, "restored").unwrap();
        assert!(refresh_path(&db, &path, &[]).unwrap().warnings.is_empty());
        assert_eq!(db.all_records().unwrap().len(), 2);
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn missing_parent_row_still_cleans_deleted_descendants_only_in_that_namespace() {
        use crate::model::FileRecord;
        let temp = unique_temp_dir("macevery-missing-parent");
        let gone = temp.join("root/gone");
        let orphan = gone.join("old-child.txt");
        let neighbor = temp.join("root/gone-neighbor/keep.txt");
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        for path in [&orphan, &neighbor] {
            db.upsert_file(&FileRecord::new(
                path.to_string_lossy().into_owned(),
                FileKind::File,
                1,
            ))
            .unwrap();
        }
        let neighbor_before = db
            .all_records()
            .unwrap()
            .into_iter()
            .find(|record| record.path == neighbor.to_string_lossy())
            .unwrap();
        refresh_path(&db, &gone, &[]).unwrap();
        assert_eq!(db.all_records().unwrap(), [neighbor_before]);
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn generic_writer_preserves_generation_contract_but_complete_refresh_is_content_noop() {
        use super::{finish_write, scan_path, ExcludeMatcher, IndexSummary};
        let temp = unique_temp_dir("macevery-scan-writer");
        let root = temp.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("one.txt"), "one").unwrap();
        fs::write(root.join("two"), "longer").unwrap();
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        let matcher = ExcludeMatcher::new(&[]);
        let mut summary = IndexSummary::default();
        let generation = super::now_index_generation();
        db.begin().unwrap();
        let mut writer = db.prepare_file_upsert().unwrap();
        scan_path(&mut writer, &root, &matcher, generation, &mut summary).unwrap();
        let first_stamp = db.content_stamp().unwrap();
        scan_path(&mut writer, &root, &matcher, generation, &mut summary).unwrap();
        assert_eq!(
            db.content_stamp().unwrap(),
            first_stamp,
            "identical generation/fields really skip files writes"
        );
        assert_eq!(
            (summary.indexed, summary.rows_written, summary.unchanged),
            (6, 3, 3)
        );
        drop(writer);
        finish_write(&db, Ok(())).unwrap();
        let before = db.all_records().unwrap();
        let summary = refresh_path(&db, &root, &[]).unwrap();
        assert_eq!(
            (summary.indexed, summary.rows_written, summary.unchanged),
            (3, 0, 3)
        );
        assert_eq!(db.content_stamp().unwrap().revision, first_stamp.revision);
        let after = db.all_records().unwrap();
        assert_eq!(
            before, after,
            "unchanged scanner rows retain every persisted value"
        );
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn exact_refresh_updates_metadata_and_deletes_only_unseen_scoped_rows() {
        let temp = unique_temp_dir("macevery-exact-refresh");
        let root = temp.join("root");
        fs::create_dir_all(&root).unwrap();
        let keep = root.join("keep");
        let changed = root.join("changed");
        let stale = root.join("stale");
        for path in [&keep, &changed, &stale] {
            fs::write(path, "before").unwrap();
        }
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        refresh_roots(&db, std::slice::from_ref(&root), &[]).unwrap();
        let before = db.all_records().unwrap();
        let kept = before
            .iter()
            .find(|r| r.path == keep.to_string_lossy())
            .unwrap()
            .clone();
        let stamp = db.content_stamp().unwrap();
        fs::write(&changed, "now a different size").unwrap();
        fs::remove_file(&stale).unwrap();
        let new = root.join("new");
        fs::write(&new, "new").unwrap();
        let summary = refresh_roots(&db, &[root.clone(), root.clone()], &[]).unwrap();
        assert!(summary.warnings.is_empty());
        assert!(!summary.legacy_fallback);
        assert_eq!(summary.deleted, 1);
        let after = db.all_records().unwrap();
        assert_eq!(
            after.iter().find(|r| r.path == keep.to_string_lossy()),
            Some(&kept)
        );
        assert!(!after.iter().any(|r| r.path == stale.to_string_lossy()));
        assert_eq!(
            after
                .iter()
                .filter(|r| r.path == new.to_string_lossy())
                .count(),
            1
        );
        assert!(
            after
                .iter()
                .find(|r| r.path == changed.to_string_lossy())
                .unwrap()
                .indexed_at
                > kept.indexed_at
        );
        // Directory metadata may change with entries; count exactly the rows
        // whose persisted records changed, plus one deletion, without guessing it.
        let changed_rows = after
            .iter()
            .filter(|r| before.iter().find(|old| old.id == r.id) != Some(*r))
            .count();
        assert_eq!(summary.rows_written as usize, changed_rows);
        assert_eq!(
            db.content_stamp().unwrap().revision,
            stamp.revision + changed_rows as i64 + 1
        );
        db.begin_read().unwrap();
        let crate::db::FileChangeRead::Available { changes, .. } =
            db.file_changes_since(&stamp, 4096, 4096).unwrap()
        else {
            panic!("small material refresh must retain incremental journal coverage");
        };
        db.commit().unwrap();
        for change in changes {
            assert_eq!(
                change.record.as_ref(),
                after.iter().find(|row| row.id == change.id)
            );
        }
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn exact_seen_budget_fallback_rolls_back_partial_fast_writes_before_legacy_retry() {
        let temp = unique_temp_dir("macevery-seen-budget");
        let root = temp.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("first"), "one").unwrap();
        fs::write(root.join("second"), "two").unwrap();
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        let before = db.content_stamp().unwrap();
        // Zero pages exhausts after the first real INSERT, exercising rollback
        // rather than an admission check before any DML.
        let summary =
            super::refresh_roots_with_budget(&db, std::slice::from_ref(&root), &[], Some(0))
                .unwrap();
        assert!(summary.legacy_fallback);
        assert!(summary.warnings.is_empty());
        assert_eq!(
            (summary.indexed, summary.rows_written, summary.unchanged),
            (3, 3, 0)
        );
        assert_eq!(db.content_stamp().unwrap().revision, before.revision + 3);
        assert_eq!(db.all_records().unwrap().len(), 3);
        let before = db.all_records().unwrap();
        let stamp = db.content_stamp().unwrap();
        let summary = super::refresh_path_with_budget(&db, &root, &[], Some(0)).unwrap();
        assert!(summary.legacy_fallback);
        assert_eq!(
            (summary.indexed, summary.rows_written, summary.unchanged),
            (3, 3, 0)
        );
        assert_eq!(db.content_stamp().unwrap().revision, stamp.revision + 3);
        let after = db.all_records().unwrap();
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(old.id, new.id);
            assert!(new.indexed_at > old.indexed_at);
        }
        db.begin().unwrap();
        db.rollback().unwrap();
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn incomplete_exact_scan_falls_back_and_preserves_generation_cleanup_debt() {
        let temp = unique_temp_dir("macevery-incomplete-exact");
        let root = temp.join("root");
        let missing = temp.join("not-yet-mounted");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("keep"), "one").unwrap();
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        refresh_roots(&db, std::slice::from_ref(&root), &[]).unwrap();
        let old = db.all_records().unwrap();
        let stamp = db.content_stamp().unwrap();
        let summary = refresh_roots(&db, &[root.clone(), missing.clone()], &[]).unwrap();
        assert!(summary.legacy_fallback);
        assert!(!summary.warnings.is_empty());
        assert_eq!(summary.retry_paths, vec![missing]);
        assert_eq!(summary.deferred_cleanups.len(), 2);
        assert_eq!(summary.indexed, 2);
        assert_eq!(summary.rows_written, 2);
        assert_eq!(db.content_stamp().unwrap().revision, stamp.revision + 2);
        for row in db.all_records().unwrap() {
            assert!(row.indexed_at > old.iter().find(|r| r.id == row.id).unwrap().indexed_at);
        }
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn scan_write_error_rolls_back_files_and_journal_and_releases_transaction() {
        use super::finish_write;
        use crate::error::MacEveryError;
        use crate::model::FileRecord;
        let temp = unique_temp_dir("macevery-scan-rollback");
        let db = Database::open(temp.join("index.sqlite")).unwrap();
        let before = db.content_stamp().unwrap();
        db.begin().unwrap();
        db.upsert_file(&FileRecord::new(
            "/rollback/file".into(),
            FileKind::File,
            10,
        ))
        .unwrap();
        assert!(finish_write(
            &db,
            Err(MacEveryError::Cli("injected scan write failure".into()))
        )
        .is_err());
        assert_eq!(db.content_stamp().unwrap(), before);
        assert!(db.all_records().unwrap().is_empty());
        db.begin().unwrap();
        db.rollback().unwrap();
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn exclude_matcher_and_refresh_path_handle_nfc_and_nfd_paths() {
        let excludes = vec!["Café/cache".to_string(), "か\u{3099}っこう".to_string()];
        assert!(should_exclude(
            Path::new("/Users/me/Cafe\u{0301}/cache/item.tmp"),
            &excludes
        ));
        assert!(should_exclude(
            Path::new("/Users/me/がっこう/note.txt"),
            &excludes
        ));
        assert!(!should_exclude(
            Path::new("/Users/me/Cafe\u{0301}/keep.txt"),
            &excludes
        ));

        let temp = unique_temp_dir("macevery-scanner-unicode");
        let root = temp.join("root");
        fs::create_dir_all(&root).unwrap();
        let nfc_file = root.join("Café.txt");
        fs::write(&nfc_file, "hello").unwrap();

        let db = Database::open(temp.join("index.sqlite")).unwrap();
        // Seed a stale NFD alias for the same canonical path.
        let nfd_alias = crate::model::FileRecord::new(
            root.join("Cafe\u{0301}.txt").to_string_lossy().into_owned(),
            FileKind::File,
            1,
        );
        db.upsert_file(&nfd_alias).unwrap();

        // Refreshing the NFC path cleans up the NFD alias row even for single-file refreshes.
        let _ = refresh_path(&db, &nfc_file, &[]).unwrap();
        let records = db.all_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].basename, "Café.txt");
        drop(db);
        fs::remove_dir_all(temp).unwrap();
    }
}
