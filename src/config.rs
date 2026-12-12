use std::env;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "macevery";

// Keep the initial scan and the FSEvents worker on the same effective policy.
// The user's editable rules are stored separately and may be empty.
const INTERNAL_EXCLUDES: [&str; 4] = [".codex", ".gemini", ".cursor", ".local/share/macevery"];

// A custom MACEVERY_DB can live alongside user files, even several
// directories below the root. Only the app's own directory is reserved.
pub(crate) fn private_db_dir(db_path: &Path) -> Option<&Path> {
    db_path
        .parent()
        .filter(|dir| dir.ends_with(".local/share/macevery"))
}

pub(crate) fn db_control_paths(db_path: &Path) -> Vec<String> {
    let absolute = std::path::absolute(db_path).ok();
    let db_path = absolute.as_deref().unwrap_or(db_path);
    let mut paths = ["", "-wal", "-shm", "-journal"]
        .map(|suffix| format!("{}{suffix}", db_path.to_string_lossy()))
        .to_vec();
    for file in [
        "macevery-serve-memory.jsonl",
        "macevery-watch-trigger.jsonl",
        "macevery-watch-startup.json",
    ] {
        let path = db_path.with_file_name(file);
        paths.push(path.to_string_lossy().into_owned());
        paths.push(path.with_extension("lock").to_string_lossy().into_owned());
        if file.ends_with(".jsonl") {
            paths.push(
                path.with_extension("jsonl.1")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    paths
}

pub(crate) fn runtime_excludes(mut excludes: Vec<String>, db_path: &Path) -> Vec<String> {
    let controls = match private_db_dir(db_path) {
        Some(dir) => vec![dir.to_string_lossy().into_owned()],
        None => db_control_paths(db_path),
    };
    for path in INTERNAL_EXCLUDES
        .map(String::from)
        .into_iter()
        .chain(controls)
    {
        if !excludes.contains(&path) {
            excludes.push(path);
        }
    }
    excludes
}

pub fn default_db_path() -> PathBuf {
    if let Ok(path) = env::var("MACEVERY_DB") {
        return expand_tilde(&path);
    }

    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".local")
        .join("share")
        .join(APP_NAME)
        .join("index.sqlite")
}

pub fn default_excludes() -> Vec<String> {
    let mut excludes: Vec<String> = [
        "node_modules",
        ".git",
        "target",
        "dist",
        "build",
        ".build",
        ".Trash",
    ]
    .into_iter()
    .chain(INTERNAL_EXCLUDES)
    .chain([
        "Library/Caches",
        "Library/Developer",
        "Library/Application Support",
        "Library/Containers",
        "Library/Group Containers",
        "Library/Mail",
        "Library/Messages",
        "Library/Logs",
        "Library/Saved Application State",
        ".cache",
        ".npm",
        ".cargo/registry",
        "DerivedData",
        ".DS_Store",
    ])
    .map(String::from)
    .collect();

    if let Ok(home) = std::env::var("HOME") {
        excludes.push(format!("{home}/Library/Safari"));
        excludes.push(format!("{home}/Library/Cookies"));
        excludes.push(format!("{home}/Library/Metadata"));
        excludes.push(format!("{home}/Library/Accounts"));
    }
    excludes
}

pub fn default_gui_roots() -> Vec<PathBuf> {
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    vec![PathBuf::from(home), PathBuf::from("/Applications")]
}

pub fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        return PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string()));
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".to_string())).join(rest);
    }
    PathBuf::from(value)
}
