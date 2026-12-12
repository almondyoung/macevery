use macevery::db::Database;
use std::fs;
use std::process::Command;

#[test]
fn explicit_rules_replace_defaults_including_the_empty_set() {
    let dir = std::env::temp_dir().join(format!("macevery-settings-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let db_path = dir.join("index.sqlite");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_macevery"))
            .env("MACEVERY_DB", &db_path)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let root = dir.join("input");
    for folder in ["build", "other"] {
        fs::create_dir_all(root.join(folder)).unwrap();
        fs::write(root.join(folder).join("wanted.txt"), []).unwrap();
    }
    let root = root.to_str().unwrap();
    let initial = run(&["bootstrap", "--json", "--with-defaults"]);
    assert!(initial.contains("\"default_excludes\":["));
    assert!(initial.contains("\"build\""));
    assert!(initial.contains(
        "\"protected_excludes\":[\".codex\",\".gemini\",\".cursor\",\".local/share/macevery\""
    ));
    assert!(initial.contains("\"excludes\":[]"));

    let stored = || {
        let db = Database::open_read_only(db_path.clone()).unwrap();
        (
            db.roots_and_excludes().unwrap().1,
            db.stats().unwrap().files,
        )
    };
    run(&["index", "--rebuild", "--exclude", "other", root]);
    let (rules, files) = stored();
    assert!(rules.iter().any(|rule| rule == "build"));
    assert!(rules.iter().any(|rule| rule == "other"));
    assert_eq!(files, 0);
    run(&[
        "index",
        "--rebuild",
        "--exclude=other",
        "--replace-excludes",
        root,
    ]);
    assert_eq!(stored(), (vec!["other".into()], 1));
    assert!(run(&["search", "wanted", "--json"]).contains("/build/wanted.txt"));
    run(&["index", "--rebuild", "--replace-excludes", root]);
    assert_eq!(stored(), (vec![], 2));
    assert!(run(&["bootstrap", "--json"]).contains("\"excludes\":[]"));
    let status = run(&["status", "--json"]);
    assert!(status.contains("\"excludes\":[]") && !status.contains("protected_excludes"));
    for command in ["status", "bootstrap"] {
        let detail = run(&[command, "--json", "--with-defaults"]);
        assert!(detail.contains("\"excludes\":[]"));
        assert_eq!(detail.matches("\".codex\"").count(), 1);
        assert!(detail.contains("index.sqlite-wal"));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn relative_scan_skips_only_its_own_control_files() {
    let dir = std::env::temp_dir().join(format!("macevery-relative-{}", std::process::id()));
    fs::create_dir_all(dir.join("Documents")).unwrap();
    fs::create_dir(dir.join("input")).unwrap();
    fs::write(dir.join("input/index.sqlite"), "unrelated").unwrap();
    let db_path = dir.join("Documents/index.sqlite");
    for db_setting in [db_path.clone(), "Documents/index.sqlite".into()] {
        let out = Command::new(env!("CARGO_BIN_EXE_macevery"))
            .current_dir(&dir)
            .env("MACEVERY_DB", db_setting)
            .args(["index", "--rebuild", "--replace-excludes", "."])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let db = Database::open_read_only(db_path.clone()).unwrap();
        assert_eq!(db.stats().unwrap().files, 1);
        assert!(db
            .all_records()
            .unwrap()
            .iter()
            .any(|r| r.path == "./input/index.sqlite"));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn nested_custom_database_keeps_sibling_documents_searchable() {
    let dir = std::env::temp_dir().join(format!("macevery-nested-{}", std::process::id()));
    let documents = dir.join("Documents");
    fs::create_dir_all(&documents).unwrap();
    fs::write(documents.join("wanted.txt"), b"keep").unwrap();
    let path = documents.join("index.sqlite");
    let result = Command::new(env!("CARGO_BIN_EXE_macevery"))
        .env("MACEVERY_DB", &path)
        .args(["index", "--rebuild", "--replace-excludes"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let db = Database::open_read_only(path).unwrap();
    assert_eq!(db.stats().unwrap().files, 1);
    assert!(db
        .all_records()
        .unwrap()
        .iter()
        .any(|r| r.basename == "wanted.txt"));
    drop(db);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn clean_refuses_an_open_database_and_leaves_the_writer_usable() {
    let dir = std::env::temp_dir().join(format!("macevery-maintenance-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("owned.sqlite");
    let db = Database::open(path.clone()).unwrap();
    let clean = || {
        Command::new(env!("CARGO_BIN_EXE_macevery"))
            .env("MACEVERY_DB", &path)
            .arg("clean")
            .output()
            .unwrap()
    };
    db.begin().unwrap();
    db.set_meta("probe", "pending").unwrap();
    assert!(!clean().status.success());
    db.commit().unwrap();
    assert!(!clean().status.success());
    assert_eq!(
        Database::open_read_only(path.clone())
            .unwrap()
            .get_meta("probe")
            .unwrap()
            .as_deref(),
        Some("pending")
    );
    drop(db);
    assert!(clean().status.success());
    assert!(!path.exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn clean_rejects_unknown_arguments() {
    // No files exist at this path, even if an old CLI ignores the option.
    let dir = std::env::temp_dir().join(format!("macevery-unknown-{}", std::process::id()));
    assert!(!dir.exists());
    for options in [vec!["--unknown"], vec!["--unknown", "--help"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_macevery"))
            .env("MACEVERY_DB", dir.join("absent.sqlite"))
            .arg("clean")
            .args(options)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8(out.stderr).unwrap().contains("clean"));
    }
}
