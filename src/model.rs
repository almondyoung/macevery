use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    App,
    Other,
}

impl FileKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "dir",
            Self::Symlink => "symlink",
            Self::App => "app",
            Self::Other => "other",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        // Stored rows normally use these exact canonical values. Keep the
        // existing Unicode/alias parser for every other spelling.
        match value {
            "file" => return Some(Self::File),
            "dir" => return Some(Self::Directory),
            "symlink" => return Some(Self::Symlink),
            "app" => return Some(Self::App),
            "other" => return Some(Self::Other),
            _ => {}
        }
        match value.to_lowercase().as_str() {
            "file" => Some(Self::File),
            "dir" | "dirs" | "directory" | "directories" | "folder" | "folders" => {
                Some(Self::Directory)
            }
            "symlink" | "link" => Some(Self::Symlink),
            "app" => Some(Self::App),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

#[cfg(test)]
mod file_kind_tests {
    use super::FileKind;

    fn previous_parse(value: &str) -> Option<FileKind> {
        match value.to_lowercase().as_str() {
            "file" => Some(FileKind::File),
            "dir" | "dirs" | "directory" | "directories" | "folder" | "folders" => {
                Some(FileKind::Directory)
            }
            "symlink" | "link" => Some(FileKind::Symlink),
            "app" => Some(FileKind::App),
            "other" => Some(FileKind::Other),
            _ => None,
        }
    }

    #[test]
    fn canonical_fast_path_preserves_all_alias_case_variants() {
        for alias in [
            "file",
            "dir",
            "dirs",
            "directory",
            "directories",
            "folder",
            "folders",
            "symlink",
            "link",
            "app",
            "other",
        ] {
            for mask in 0..(1usize << alias.len()) {
                let variant = alias
                    .bytes()
                    .enumerate()
                    .map(|(index, byte)| {
                        if mask & (1 << index) != 0 {
                            byte.to_ascii_uppercase() as char
                        } else {
                            byte as char
                        }
                    })
                    .collect::<String>();
                assert_eq!(
                    FileKind::parse(&variant),
                    previous_parse(&variant),
                    "{variant:?}"
                );
            }
        }
        for kind in [
            FileKind::File,
            FileKind::Directory,
            FileKind::Symlink,
            FileKind::App,
            FileKind::Other,
        ] {
            assert_eq!(FileKind::parse(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn noncanonical_unicode_unknown_and_nul_keep_previous_parse_semantics() {
        for value in [
            "linK",
            "LINK",
            "sYmLiNK",
            "fİle",
            "FİLE",
            "目录",
            "ΟΣ",
            "ſymlink",
            "",
            " file",
            "file ",
            "file\0",
            "\0file",
            "unknown",
        ] {
            assert_eq!(FileKind::parse(value), previous_parse(value), "{value:?}");
        }
        assert_eq!(FileKind::parse("linK"), Some(FileKind::Symlink));
        let unknown = "未知İΣ".repeat(2048);
        assert_eq!(FileKind::parse(&unknown), previous_parse(&unknown));
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRecord {
    pub id: i64,
    pub path: String,
    pub path_lower: String,
    pub basename: String,
    pub basename_lower: String,
    pub ext_lower: Option<String>,
    pub kind: FileKind,
    pub size: Option<i64>,
    pub mtime: Option<i64>,
    pub ctime: Option<i64>,
    pub dev: Option<i64>,
    pub inode: Option<i64>,
    pub indexed_at: i64,
}

impl FileRecord {
    pub fn new(path: String, kind: FileKind, indexed_at: i64) -> Self {
        let path_ref = Path::new(&path);
        let path_lower = crate::unicode::fold_for_search(&path).into_owned();
        let basename = path_ref
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.clone());
        let basename_lower = crate::unicode::fold_for_search(&basename).into_owned();
        let ext_lower = path_ref
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| crate::unicode::fold_for_search(value).into_owned())
            .filter(|value| !value.is_empty());

        Self {
            id: 0,
            path,
            path_lower,
            basename,
            basename_lower,
            ext_lower,
            kind,
            size: None,
            mtime: None,
            ctime: None,
            dev: None,
            inode: None,
            indexed_at,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchResult {
    pub record: FileRecord,
    pub score: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SearchOptions {
    pub query: String,
    pub limit: usize,
    pub ext: Option<String>,
    pub ext_filters: Vec<String>,
    pub excluded_ext_filters: Vec<String>,
    pub kind: Option<FileKind>,
    pub kind_filters: Vec<FileKind>,
    pub excluded_kind_filters: Vec<FileKind>,
    pub path_filters: Vec<PathFilter>,
    pub excluded_path_filters: Vec<PathFilter>,
    pub modified_after: Option<i64>,
    pub modified_before: Option<i64>,
    pub path_only: bool,
    pub fuzzy: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathFilterMode {
    Contains,
    Component,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathFilter {
    pub value: String,
    pub mode: PathFilterMode,
}

impl SearchOptions {
    pub fn normalized(&self) -> Self {
        self.normalized_at(now_epoch())
    }

    pub fn normalized_at(&self, now: i64) -> Self {
        let mut out = self.clone();
        for ext in out
            .ext_filters
            .iter_mut()
            .chain(&mut out.excluded_ext_filters)
        {
            *ext = crate::unicode::fold_for_search(ext).into_owned();
        }
        for filter in out
            .path_filters
            .iter_mut()
            .chain(&mut out.excluded_path_filters)
        {
            filter.value = crate::unicode::fold_for_search(&filter.value).into_owned();
        }
        if let Some(ext) = &self.ext {
            push_unique(&mut out.ext_filters, normalize_ext(ext));
        }
        if let Some(kind) = &self.kind {
            push_unique(&mut out.kind_filters, kind.clone());
        }

        let mut terms = tokenize_query(&self.query);
        terms.retain(|token| !out.apply_filter(token, now));
        out.query = terms.join(" ");
        out
    }

    /// Keep unknown filters and malformed values as ordinary search terms.
    fn apply_filter(&mut self, token: &str, now: i64) -> bool {
        let stripped = token.strip_prefix(['!', '-']);
        let excluded = stripped.is_some();
        let Some((key, raw)) = stripped.unwrap_or(token).split_once(':') else {
            return false;
        };
        let value = raw.trim();
        if value.is_empty() {
            return false;
        }
        let parts = value
            .split(['|', ','])
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mode = match key.to_lowercase().as_str() {
            "ext" | "extension" => {
                let dest = if excluded {
                    &mut self.excluded_ext_filters
                } else {
                    &mut self.ext_filters
                };
                return add_filters(dest, parts.map(normalize_ext).filter(|s| !s.is_empty()));
            }
            "kind" | "type" => {
                let dest = if excluded {
                    &mut self.excluded_kind_filters
                } else {
                    &mut self.kind_filters
                };
                return add_filters(dest, parts.filter_map(FileKind::parse));
            }
            "mtime" | "modified" => {
                let Some(time) = parse_relative_time(value, now) else {
                    return false;
                };
                if excluded {
                    self.modified_before = Some(time);
                } else {
                    self.modified_after = Some(time);
                }
                return true;
            }
            "path" | "in" => PathFilterMode::Contains,
            "part" | "segment" | "component" | "parent" => PathFilterMode::Component,
            _ => return false,
        };
        let dest = if excluded {
            &mut self.excluded_path_filters
        } else {
            &mut self.path_filters
        };
        push_unique(
            dest,
            PathFilter {
                value: crate::unicode::fold_for_search(value).into_owned(),
                mode,
            },
        );
        true
    }

    pub fn fuzzy_enabled(&self) -> bool {
        self.fuzzy
            || tokenize_query(&self.query)
                .into_iter()
                .next()
                .map(|token| token.starts_with('~') && token.len() > 1)
                .unwrap_or(false)
    }

    pub fn terms(&self) -> Vec<String> {
        tokenize_query(&self.query)
            .into_iter()
            .map(|value| value.strip_prefix('~').unwrap_or(&value).to_string())
            .filter(|value| !value.is_empty())
            .collect()
    }
}

fn add_filters<T: Eq>(dest: &mut Vec<T>, values: impl Iterator<Item = T>) -> bool {
    let mut valid = false;
    for value in values {
        valid = true;
        push_unique(dest, value);
    }
    valid
}

#[cfg(test)]
mod inline_tests {
    use super::*;

    #[test]
    fn normalization_keeps_literals_and_consumes_duplicate_and_negated_filters() {
        let opts = SearchOptions {
            query: r#"needle ext:.RS,pdf ext:rs !ext:TXT -kind:directory kind:file|bad "part:My Dir" !path:CACHE mtime:2h -modified:1h kind:bad ext:... mtime:never unknown:x"#.into(),
            ext_filters: vec!["RS".into()],
            ..Default::default()
        };
        let normalized = opts.normalized_at(10_000);
        assert_eq!(
            normalized.query,
            "needle kind:bad ext:... mtime:never unknown:x"
        );
        assert_eq!(normalized.ext_filters, ["rs", "pdf"]);
        assert_eq!(normalized.excluded_ext_filters, ["txt"]);
        assert_eq!(normalized.kind_filters, [FileKind::File]);
        assert_eq!(normalized.excluded_kind_filters, [FileKind::Directory]);
        assert_eq!(
            normalized.path_filters,
            [PathFilter {
                value: "my dir".into(),
                mode: PathFilterMode::Component
            }]
        );
        assert_eq!(
            normalized.excluded_path_filters,
            [PathFilter {
                value: "cache".into(),
                mode: PathFilterMode::Contains
            }]
        );
        assert_eq!(normalized.modified_after, Some(2800));
        assert_eq!(normalized.modified_before, Some(6400));
        assert_eq!(opts.ext_filters, ["RS"]);
    }
}

fn tokenize_query(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in query.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }

        match ch {
            '\\' => escaped = true,
            '\'' | '"' if quote == Some(ch) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(ch),
            ch if ch.is_whitespace() && quote.is_none() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            ch => current.push(ch),
        }
    }

    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

pub(crate) fn normalize_ext(value: &str) -> String {
    crate::unicode::fold_for_search(value.trim().trim_start_matches('.')).into_owned()
}

fn push_unique<T: Eq>(values: &mut Vec<T>, value: T) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn parse_relative_time(value: &str, now: i64) -> Option<i64> {
    let value = value.trim().to_lowercase();
    let digits = value
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>();
    if digits.is_empty() {
        return None;
    }

    let count = digits.parse::<i64>().ok()?;
    let unit = value[digits.len()..].trim();
    let seconds = match unit {
        "h" | "hour" | "hours" => 60 * 60,
        "" | "d" | "day" | "days" => 24 * 60 * 60,
        "w" | "week" | "weeks" => 7 * 24 * 60 * 60,
        "mo" | "month" | "months" => 30 * 24 * 60 * 60,
        "y" | "year" | "years" => 365 * 24 * 60 * 60,
        _ => return None,
    };
    Some(now.saturating_sub(count.saturating_mul(seconds)))
}

pub(crate) fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default)]
pub struct IndexStats {
    pub files: i64,
    pub dirs: i64,
    pub symlinks: i64,
    pub apps: i64,
    pub others: i64,
    pub db_path: String,
    pub last_indexed_at: Option<i64>,
    pub roots: Vec<String>,
    pub excludes: Vec<String>,
}

/// The startup decision and configuration, read from one database snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BootstrapStatus {
    pub db_path: String,
    pub has_records: bool,
    pub roots: Vec<String>,
    pub excludes: Vec<String>,
    pub last_indexed_at: Option<i64>,
}
