//! Exercise the same Top 300 via the public APIs and the real CLI, without
//! starting a service. search_records scores the entire committed row set.
use macevery::compact_index::{ApplyOutcome, CompactIndex};
use macevery::db::{Database, FileChangeRead};
use macevery::model::{FileKind, FileRecord, SearchOptions, SearchResult};
use macevery::search::{search, search_records};
use macevery::sqlite::{Connection, Step};
use std::fs;
use std::process::Command;

fn seed(db: &Database) {
    db.begin().unwrap();
    let mut insert = db.prepare_file_upsert().unwrap();
    let deep = "directory/".repeat(18);
    for id in 1..=20_000 {
        let path = match id {
            // Equal score, mtime and length, opposite insertion and path order.
            1..=300 => format!("/x/Code-{:03}.rs", 301 - id),
            301 => "/x/xcode.rs".into(),
            302 => "/x/code/y.rs".into(),
            // These 300 prefix matches must all lose to the short substring.
            303..=602 => format!("/{deep}long-{id}.bin"),
            603 => "/x/xlong".into(),
            604..=923 => {
                let name = if id % 2 == 0 { "Café" } else { "Cafe\u{301}" };
                format!("/资料/{name}-报告-{id}.txt")
            }
            924 => "/x/needle/Kiosk.txt".into(),
            925 => "/x/needle/Kiosk.txt".into(),
            926..=1223 => format!("/x/needle/item-{id}.txt"),
            1224 => "/x/xxneedle.txt".into(),
            1225 => "/x/rare-\"a\\b\n.txt".into(),
            1226 => "/x/*aab".into(),
            _ => format!("/x/cache-{id:05}.pdf"),
        };
        let mut row = FileRecord::new(path, FileKind::File, 1);
        // The stored search name need not be a suffix of the lowered path.
        if id == 1225 {
            row.basename_lower = "independent-alias".into();
        }
        row.size = (id % 3 != 0).then_some(id);
        row.mtime = Some(if id == 20_000 { 99 } else { 42 });
        insert.upsert(&row).unwrap();
    }
    drop(insert);
    db.commit().unwrap();
}

// Decode JSON with SQLite so escaping, nulls and order are checked independently
// of the product serializer, without adding a JSON crate to the test suite.
fn check_cli(db: &Database, conn: &Connection, query: &str, expected: &[SearchResult]) {
    let output = Command::new(env!("CARGO_BIN_EXE_macevery"))
        .env("MACEVERY_DB", db.path())
        .args(["search", query, "--limit", "300", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{query}: {output:?}");
    let json = String::from_utf8(output.stdout).unwrap();
    assert!(json.trim().starts_with('['));
    let mut rows = conn
        .prepare(
            "SELECT key, json_extract(value, '$.path'), json_extract(value, '$.basename'),
             json_extract(value, '$.kind'), json_extract(value, '$.size'),
             json_extract(value, '$.mtime'), json_extract(value, '$.score'),
             json_type(value, '$.size'), json_type(value, '$.mtime'), json_type(value, '$.score')
             FROM json_each(?1) ORDER BY key;",
        )
        .unwrap();
    rows.bind_text(1, Some(&json)).unwrap();
    for (rank, hit) in expected.iter().enumerate() {
        let r = &hit.record;
        assert!(matches!(rows.step().unwrap(), Step::Row), "{query} #{rank}");
        assert_eq!(rows.column_i64(0), Some(rank as i64));
        assert_eq!(rows.column_str(1), Some(r.path.as_str()), "{query} #{rank}");
        assert_eq!(rows.column_str(2), Some(r.basename.as_str()));
        assert_eq!(rows.column_str(3), Some(r.kind.as_str()));
        assert_eq!(rows.column_i64(4), r.size);
        assert_eq!(rows.column_i64(5), r.mtime);
        assert_eq!(rows.column_i64(6), Some(hit.score));
        for (i, field) in [(7, r.size), (8, r.mtime), (9, Some(hit.score))] {
            assert_eq!(
                rows.column_str(i),
                Some(if field.is_some() { "integer" } else { "null" })
            );
        }
    }
    assert!(matches!(rows.step().unwrap(), Step::Done), "{query}");
}

#[test]
fn top_300_stays_complete_across_updates() {
    let dir = std::env::temp_dir().join(format!("macevery-top300-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let db = Database::open(dir.join("search.sqlite")).unwrap();
    let conn = Connection::open_existing(db.path()).unwrap();
    seed(&db);
    let mut index = CompactIndex::load(&db).unwrap();
    let mut stamp = db.content_stamp().unwrap();
    const FILTERED: &str = "CODE ext:rs kind:file !part:code-002.rs";
    let mut stage = |sql: &str, first: i64, last: i64, extra: &[&str]| {
        if !sql.is_empty() {
            conn.execute_batch(sql).unwrap();
            db.begin_read().unwrap();
            let delta = db.file_changes_since(&stamp, 4096, 4096).unwrap();
            db.commit().unwrap();
            let FileChangeRead::Available { target, changes } = delta else {
                panic!("{sql}: {delta:?}")
            };
            assert_eq!(changes.len(), 1);
            assert_eq!(
                index.apply_changes(&changes).unwrap(),
                ApplyOutcome::Applied
            );
            stamp = target;
        }
        let records = db.all_records().unwrap();
        let fresh = CompactIndex::load(&db).unwrap();
        for query in ["code", FILTERED].into_iter().chain(extra.iter().copied()) {
            let opts = SearchOptions {
                query: query.into(),
                limit: 300,
                ..Default::default()
            };
            let expected = search_records(&records, &opts);
            let full = |winner| {
                assert_eq!(expected.len(), 300, "{sql}: {query}");
                assert_eq!(expected[0].record.id, winner, "{sql}: {query}");
            };
            match query {
                "code" => {
                    full(first);
                    assert_eq!(expected[299].record.id, last, "{sql}");
                }
                FILTERED => {
                    assert!(!expected.is_empty());
                    assert!(expected.iter().all(|hit| hit.record.id != 299));
                }
                "cache" => full(20_000),
                "long" => full(603),
                "needle" => full(1224),
                "Café" | "Cafe\u{301}" => full(if sql.is_empty() { 604 } else { 300 }),
                "Kiosk" => assert_eq!(expected.len(), 2),
                "no-such-item" | "*ode-001*" => assert!(expected.is_empty()),
                "rare" | "independent-alias" | "part:*?b" => assert_eq!(expected.len(), 1),
                _ => assert!(!expected.is_empty(), "{sql}: {query}"),
            }
            for (backend, actual) in [
                ("incremental", index.search(&opts)),
                ("fresh", fresh.search(&opts)),
                ("sqlite", search(&db, &opts).unwrap()),
            ] {
                assert_eq!(actual.len(), expected.len(), "{sql}: {backend} {query}");
                for (i, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                    assert_eq!(actual, expected, "{sql}: {backend} {query} #{i}");
                }
            }
            check_cli(&db, &conn, query, &expected);
        }
    };
    stage(
        "",
        300,
        1,
        &[
            "c",
            "co",
            "cache",
            "long",
            "needle",
            "path:needle",
            "no-such-item",
            "rare",
            "independent-alias",
            "part:*?b",
            "Kiosk",
            "Café",
            "Cafe\u{301}",
            "资料/Cafe\u{301}",
            "报告",
            "café 报告",
            "报告 ext:txt part:资料",
            "co*?.rs",
            "~cde",
            "code 00",
        ],
    );
    stage(
        "UPDATE files SET mtime=100, size=NULL WHERE id=1",
        1,
        2,
        &[],
    );
    stage(
        "UPDATE files SET path='/x/Café.rs', path_lower='/x/café.rs',
           basename='Café.rs', basename_lower='café.rs' WHERE id=300",
        1,
        301,
        &["Cafe\u{301}", "*ode-001*"],
    );
    stage("DELETE FROM files WHERE id=1", 299, 302, &["~cde"]);
    stage(
        "INSERT INTO files(id,path,path_lower,basename,basename_lower,ext_lower,kind,indexed_at)
           VALUES(1,'/x/Code-new.rs','/x/code-new.rs','Code-new.rs','code-new.rs','rs','file',2)",
        299,
        301,
        &["code-new"],
    );
    stage(
        "INSERT INTO files(path,path_lower,basename,basename_lower,ext_lower,kind,mtime,indexed_at)
           VALUES('/x/Code-y.rs','/x/code-y.rs','Code-y.rs','code-y.rs','rs','file',120,3)",
        20001,
        1,
        &[],
    );
    stage(
        "INSERT INTO files(path,path_lower,basename,basename_lower,ext_lower,kind,mtime,indexed_at)
           VALUES('/x/Code-z.rs','/x/code-z.rs','Code-z.rs','code-z.rs','rs','file',150,4)",
        20002,
        2,
        &["code-z", "cache"],
    );
    drop(index);
    drop(conn);
    drop(db);
    fs::remove_dir_all(dir).unwrap();
}
