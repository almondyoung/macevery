use crate::model::SearchResult;
use std::fmt::{self, Display, Write};

// Copy unescaped runs directly, preserving the original C0/C1 escape spelling.
pub(crate) fn json_escape(value: &str) -> impl Display + '_ {
    fmt::from_fn(move |out| {
        let mut start = 0;
        for (i, ch) in value.char_indices() {
            if ch != '"' && ch != '\\' && !ch.is_control() {
                continue;
            }
            out.write_str(&value[start..i])?;
            match ch {
                '"' => out.write_str("\\\"")?,
                '\\' => out.write_str("\\\\")?,
                '\n' => out.write_str("\\n")?,
                '\r' => out.write_str("\\r")?,
                '\t' => out.write_str("\\t")?,
                _ => write!(out, "\\u{:04x}", ch as u32)?,
            }
            start = i + ch.len_utf8();
        }
        out.write_str(&value[start..])
    })
}

pub(crate) fn json_number<T: Display>(value: Option<T>) -> impl Display {
    fmt::from_fn(move |out| match &value {
        Some(n) => n.fmt(out),
        None => out.write_str("null"),
    })
}

// Alternate formatting keeps the CLI's one-row-per-line layout.
fn array<T>(
    values: &[T],
    item: fn(&mut fmt::Formatter<'_>, &T) -> fmt::Result,
) -> impl Display + '_ {
    fmt::from_fn(move |out| {
        out.write_str("[")?;
        for (i, value) in values.iter().enumerate() {
            if i != 0 {
                out.write_str(",")?;
            }
            if out.alternate() {
                out.write_str("\n  ")?;
            }
            item(out, value)?;
        }
        out.write_str(if out.alternate() { "\n]" } else { "]" })
    })
}

pub(crate) fn json_string_array(values: &[String]) -> impl Display + '_ {
    array(values, |out, value| {
        write!(out, "\"{}\"", json_escape(value))
    })
}

pub(crate) fn search_json(results: &[SearchResult]) -> impl Display + '_ {
    array(results, |out, result| {
        let file = &result.record;
        write!(
            out,
            r#"{{"path":"{}","basename":"{}","kind":"{}","size":{},"mtime":{},"score":{}}}"#,
            json_escape(&file.path),
            json_escape(&file.basename),
            file.kind.as_str(),
            json_number(file.size),
            json_number(file.mtime),
            result.score
        )
    })
}

pub(crate) fn search_results_json(results: &[SearchResult]) -> String {
    // Budget unescaped names plus the fixed keys and typical numeric fields.
    let bytes = results
        .iter()
        .map(|r| r.record.path.len() + r.record.basename.len() + 112)
        .sum::<usize>();
    let mut body = String::with_capacity(bytes + 3);
    writeln!(body, "{}", search_json(results)).unwrap();
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FileKind, FileRecord};

    #[test]
    fn optional_numbers_preserve_bench_precision_and_null() {
        assert_eq!(
            json_number(Some(u64::MAX)).to_string(),
            "18446744073709551615"
        );
        assert_eq!(format!("{:.3}", json_number(Some(1.2359))), "1.236");
        assert_eq!(format!("{:.3}", json_number(Some(5.0))), "5.000");
        assert_eq!(format!("{:.3}", json_number(None::<f64>)), "null");
    }

    #[test]
    fn search_layouts_match_original_bytes() {
        let mut a = FileRecord::new("/资料/one\"\\\n".into(), FileKind::Symlink, 0);
        a.size = Some(i64::MAX);
        let mut b = FileRecord::new("/two".into(), FileKind::Directory, 0);
        b.mtime = Some(i64::MIN);
        let results = [
            SearchResult {
                record: a,
                score: -3,
            },
            SearchResult {
                record: b,
                score: 0,
            },
        ];
        let first = r#"{"path":"/资料/one\"\\\n","basename":"one\"\\\n","kind":"symlink","size":9223372036854775807,"mtime":null,"score":-3}"#;
        let second = r#"{"path":"/two","basename":"two","kind":"dir","size":null,"mtime":-9223372036854775808,"score":0}"#;
        for (len, http, cli) in [
            (0, "[]\n".into(), "[\n]\n".into()),
            (1, format!("[{first}]\n"), format!("[\n  {first}\n]\n")),
            (
                2,
                format!("[{first},{second}]\n"),
                format!("[\n  {first},\n  {second}\n]\n"),
            ),
        ] {
            assert_eq!(search_results_json(&results[..len]), http);
            assert_eq!(format!("{:#}\n", search_json(&results[..len])), cli);
        }
    }

    #[test]
    fn preserves_unicode_and_original_control_escapes() {
        let values = [
            "\"\\\n\r\t\0\u{8}\u{c}\u{1f}\u{7f}\u{85}\u{9f}".into(),
            "Café/Cafe\u{301}/🌳".into(),
        ];
        assert_eq!(
            json_string_array(&values).to_string(),
            r#"["\"\\\n\r\t\u0000\u0008\u000c\u001f\u007f\u0085\u009f","Café/Café/🌳"]"#
        );
        assert_eq!(json_string_array(&[]).to_string(), "[]");
    }
}
