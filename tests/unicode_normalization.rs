use macevery::compact_index::CompactIndex;
use macevery::db::Database;
use macevery::model::{FileKind, FileRecord, PathFilter, PathFilterMode, SearchOptions};
use macevery::scanner::{index_paths, refresh_path, IndexRequest};
use macevery::search::{search as db_search, search_records};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Fixture {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "macevery-unicode-it-{label}-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db_path(&self) -> PathBuf {
        self.0.join("index.sqlite")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_all_backends_match(
    db: &Database,
    compact: &CompactIndex,
    opts: &SearchOptions,
) -> Vec<FileRecord> {
    let sqlite_hits = db_search(db, opts).unwrap();
    let compact_hits = compact.search(opts);
    let all = db.all_records().unwrap();
    let direct_hits = search_records(&all, opts);

    assert_eq!(
        sqlite_hits, compact_hits,
        "SQLite and CompactIndex diverged for query {:?}",
        opts.query
    );
    assert_eq!(
        sqlite_hits, direct_hits,
        "SQLite and search_records diverged for query {:?}",
        opts.query
    );
    sqlite_hits.into_iter().map(|hit| hit.record).collect()
}

#[test]
fn nfc_and_nfd_queries_filters_match_across_sqlite_compact_and_records() {
    let fixture = Fixture::new("backends");
    let db = Database::open(fixture.db_path()).unwrap();

    // Mix NFD-stored paths (typical macOS HFS+/APFS style) and NFC-stored paths.
    let nfd_cafe = "/Volumes/Data/Cafe\u{0301}/Re\u{0301}sume\u{0301}.p\u{0301}df";
    let nfd_german = "/Volumes/Data/U\u{0308}bersicht/u\u{0308}ber-plan.txt";
    let nfd_japanese = "/Volumes/Data/か\u{03099}っこう/ハ\u{0309a}ン.md";
    let nfd_korean = "/Volumes/Data/\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}/보고서.txt";
    let nfd_vietnamese = "/Volumes/Data/Vie\u{0323}\u{0302}t/Ba\u{0300}i.txt";
    let nfc_only = "/Volumes/Data/Prüfung/Notiz.txt";

    for (index, path) in [
        nfd_cafe,
        nfd_german,
        nfd_japanese,
        nfd_korean,
        nfd_vietnamese,
        nfc_only,
    ]
    .iter()
    .enumerate()
    {
        let mut rec = FileRecord::new((*path).to_string(), FileKind::File, 100 + index as i64);
        rec.size = Some(42);
        rec.mtime = Some(1_700_000_000 + index as i64);
        db.upsert_file(&rec).unwrap();
    }

    let compact = CompactIndex::load(&db).unwrap();

    // 1. NFC & uppercase NFC queries find NFD files and preserve exact raw NFD paths.
    for query in ["résumé", "RÉSUMÉ", "café", "rés*"] {
        let hits = assert_all_backends_match(
            &db,
            &compact,
            &SearchOptions {
                query: query.to_string(),
                limit: 20,
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 1, "query={query}");
        assert_eq!(hits[0].path, nfd_cafe);
        assert_eq!(hits[0].basename, "Re\u{0301}sume\u{0301}.p\u{0301}df");
    }

    // 2. German umlaut across NFD/NFC & case
    for query in ["über", "ÜBER", "u\u{0308}bersicht"] {
        let hits = assert_all_backends_match(
            &db,
            &compact,
            &SearchOptions {
                query: query.to_string(),
                limit: 20,
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 1, "query={query}");
        assert_eq!(hits[0].path, nfd_german);
    }

    // 3. Japanese dakuten / handakuten
    for query in ["がっこう", "パン", "か\u{3099}っこう"] {
        let hits = assert_all_backends_match(
            &db,
            &compact,
            &SearchOptions {
                query: query.to_string(),
                limit: 20,
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 1, "query={query}");
        assert_eq!(hits[0].path, nfd_japanese);
    }

    // 4. Korean Hangul precomposed query finds Jamo-decomposed path
    let hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: "한글".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, nfd_korean);

    // 5. Vietnamese combined diacritics
    for query in ["việt bài", "VIỆT"] {
        let hits = assert_all_backends_match(
            &db,
            &compact,
            &SearchOptions {
                query: query.to_string(),
                limit: 20,
                ..Default::default()
            },
        );
        assert_eq!(hits.len(), 1, "query={query}");
        assert_eq!(hits[0].path, nfd_vietnamese);
    }

    // 6. NFD query finds NFC-stored file
    let hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: "Pru\u{0308}fung".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, nfc_only);

    // 7. Inline filters: path:, in:, part:, ext:, !path:, !ext:
    let hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: "in:café ext:ṔDF".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, nfd_cafe);

    let hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: "part:がっこう".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, nfd_japanese);

    let hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: ".txt !path:café !path:ü !path:việt !ext:ṕdf".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, nfd_korean);

    // 8. Explicit SearchOptions filters + fuzzy search
    let hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: "rsm".to_string(),
            fuzzy: true,
            ext_filters: vec!["P\u{0301}DF".to_string()],
            path_filters: vec![PathFilter {
                value: "CAFÉ".to_string(),
                mode: PathFilterMode::Component,
            }],
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, nfd_cafe);
}

#[test]
fn real_filesystem_scan_excludes_and_refresh_handle_nfd_and_nfc() {
    let fixture = Fixture::new("fs-scan");
    let root = fixture.0.join("root");
    let nfd_dir = root.join("Cafe\u{0301}");
    let nfd_excluded = root.join("か\u{03099}っこう-cache");
    fs::create_dir_all(&nfd_dir).unwrap();
    fs::create_dir_all(&nfd_excluded).unwrap();

    let nfd_file = nfd_dir.join("Re\u{0301}sume\u{0301}.txt");
    let excluded_file = nfd_excluded.join("skip.tmp");
    fs::write(&nfd_file, "v1").unwrap();
    fs::write(&excluded_file, "skip").unwrap();

    let db = Database::open(fixture.db_path()).unwrap();
    // NFC exclude pattern ignores NFD directory on disk.
    let excludes = vec!["がっこう-cache".to_string()];
    index_paths(
        &db,
        &IndexRequest {
            roots: vec![root.clone()],
            excludes: excludes.clone(),
            rebuild: false,
        },
    )
    .unwrap();

    let compact = CompactIndex::load(&db).unwrap();
    let hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: "résumé".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert_eq!(hits.len(), 1);
    // Raw path matches real file on disk and can be opened cleanly.
    assert_eq!(fs::read_to_string(&hits[0].path).unwrap(), "v1");

    let excluded_hits = assert_all_backends_match(
        &db,
        &compact,
        &SearchOptions {
            query: "skip.tmp".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert!(excluded_hits.is_empty());

    // Delete file and refresh using NFC spelling of parent directory.
    fs::remove_file(&nfd_file).unwrap();
    refresh_path(&db, &root.join("Café"), &excludes).unwrap();
    let compact_after = CompactIndex::load(&db).unwrap();
    let after_hits = assert_all_backends_match(
        &db,
        &compact_after,
        &SearchOptions {
            query: "résumé".to_string(),
            limit: 20,
            ..Default::default()
        },
    );
    assert!(after_hits.is_empty());
}
